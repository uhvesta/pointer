//! Which models can be used right now. Each provider is asked what it has, so a model can be picked
//! as soon as it is there, and without a config that names it. Its backend is called after the
//! provider and the model, such as `copilot/gpt-6-luna`.

use anyhow::{Result, ensure};
use pointer_core::PromptFormat;
use serde::Serialize;
use serde_json::Value;

use crate::config::{BackendSpec, PointerConfig, retirement_notice};
use crate::copilot_sdk;
use crate::http::{Http, api_key, is_local, join_url};

/// A person waits for this list.
const TIMEOUT_MS: u64 = 10_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OfferedModel {
    /// The name to switch to it by.
    pub backend: String,
    pub label: String,
    /// What to know before choosing it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Whether the goal can be talked through with it.
    pub can_chat: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Provider {
    /// What its backends' names start with.
    pub prefix: String,
    pub label: String,
    pub models: Vec<OfferedModel>,
    /// Why there are none, as it came.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// A model as its provider describes it.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    model: String,
    label: Option<String>,
    note: Option<String>,
}

impl BackendSpec {
    /// The model that it asks, and where. `None` for one that has no choice of models.
    fn model(&self) -> Option<(&str, &str)> {
        match self {
            Self::OpenAiCompat(c) => Some((&c.model, &c.base_url)),
            Self::Ollama(c) => Some((&c.model, &c.base_url)),
            Self::Gemini(c) => Some((&c.model, &c.base_url)),
            Self::Anthropic(c) => Some((&c.model, &c.base_url)),
            Self::CopilotSdk(c) => Some((&c.model, "copilot")),
            _ => None,
        }
    }

    /// What the names of this provider's models start with, and what people call it.
    fn provider(&self) -> (String, String) {
        let (prefix, label) = match self {
            Self::CopilotSdk(_) => ("copilot", "GitHub Copilot"),
            Self::Anthropic(c) if c.base_url.contains("://api.anthropic.com") => ("anthropic", "Anthropic"),
            Self::Gemini(c) if c.base_url.contains("://generativelanguage.googleapis.com") => ("google", "Google"),
            Self::OpenAiCompat(c) if is_openai(&c.base_url) => ("openai", "OpenAI"),
            Self::Ollama(c) if is_local(&c.base_url) => ("ollama", "Ollama on this computer"),
            other => (other.name(), other.name()),
        };
        (prefix.to_owned(), label.to_owned())
    }

    /// The same provider with another model.
    fn with_model(&self, name: &str, model: &str) -> Self {
        let mut spec = self.clone();
        let (name, model) = (name.to_owned(), model.to_owned());
        match &mut spec {
            Self::OpenAiCompat(c) => {
                if is_openai(&c.base_url) {
                    c.reasoning_effort = quickest_openai_effort(&model).map(str::to_owned);
                }
                c.prompt_format = if is_zeta(&model) { PromptFormat::Zeta2_1 } else { PromptFormat::EditSpan };
                (c.name, c.model) = (name, model);
            }
            Self::Ollama(c) => {
                c.prompt_format = match () {
                    () if is_zeta(&model) => PromptFormat::Zeta2_1,
                    () if fills_in_the_middle(&model) => PromptFormat::Fim,
                    () => PromptFormat::EditSpan,
                };
                (c.name, c.model) = (name, model);
            }
            Self::Gemini(c) => {
                c.cached_content = None;
                (c.name, c.model) = (name, model);
            }
            Self::Anthropic(c) => (c.name, c.model) = (name, model),
            Self::CopilotSdk(c) => (c.name, c.model) = (name, model),
            _ => {}
        }
        spec
    }

    fn list_models(&self) -> Result<Vec<Found>> {
        let http = Http::new(TIMEOUT_MS);
        let mut found = match self {
            Self::CopilotSdk(c) => read_copilot(&copilot_sdk::list_models(c)?),
            Self::Ollama(c) => read_ollama(&http.get(&join_url(&c.base_url, "api/tags"), &[])?),
            Self::OpenAiCompat(c) => {
                let key = api_key(&c.base_url, c.api_key.as_deref(), c.api_key_env.as_deref())?;
                let auth = key.map(|key| format!("Bearer {key}"));
                let headers: Vec<(&str, &str)> = auth.iter().map(|value| ("Authorization", value.as_str())).collect();
                read_openai(&http.get(&join_url(&c.base_url, "models"), &headers)?, is_openai(&c.base_url))
            }
            Self::Gemini(c) => {
                let key = api_key(&c.base_url, c.api_key.as_deref(), c.api_key_env.as_deref())?;
                let headers: Vec<(&str, &str)> = key.iter().map(|key| ("x-goog-api-key", key.as_str())).collect();
                read_gemini(&http.get(&join_url(&c.base_url, "models?pageSize=1000"), &headers)?)
            }
            Self::Anthropic(c) => {
                let key = api_key(&c.base_url, c.api_key.as_deref(), c.api_key_env.as_deref())?;
                let mut headers = vec![("anthropic-version", "2023-06-01")];
                headers.extend(key.iter().map(|key| ("x-api-key", key.as_str())));
                read_anthropic(&http.get(&join_url(&c.base_url, "models?limit=1000"), &headers)?)
            }
            _ => Vec::new(),
        };
        for model in &mut found {
            model.note = model.note.take().or_else(|| retirement_notice(&model.model).map(str::to_owned));
        }
        found.retain(|found| found.note.as_ref().is_none_or(|note| !note.starts_with("retired")));
        Ok(found)
    }

    /// Without a key or a running server it is not in use, and that is no problem to tell about.
    fn is_worth_a_word(&self, problem: &str) -> bool {
        match self {
            Self::CopilotSdk(_) => true,
            _ => !problem.contains("is not set") && self.model().is_some_and(|(_, url)| !is_local(url)),
        }
    }
}

impl PointerConfig {
    /// One backend for each provider: the user's own first, since it may have its own address or key.
    fn providers(&self) -> Vec<BackendSpec> {
        let mut providers: Vec<BackendSpec> = Vec::new();
        for spec in self.backends.iter().chain(&Self::default().backends) {
            let Some((_, place)) = spec.model() else { continue };
            let is_new = |other: &BackendSpec| {
                other.model().is_none_or(|(_, there)| there != place) && other.provider().0 != spec.provider().0
            };
            if providers.iter().all(is_new) {
                providers.push(spec.clone());
            }
        }
        providers
    }

    /// The backend called `name`: one from the config, or any model of a provider.
    pub fn spec(&self, name: &str) -> Option<BackendSpec> {
        if let Some(spec) = self.backends.iter().find(|spec| spec.name() == name) {
            return Some(spec.clone());
        }
        let (prefix, model) = name.split_once('/').filter(|(_, model)| !model.is_empty())?;
        let provider = self.providers().into_iter().find(|spec| spec.provider().0 == prefix)?;
        Some(provider.with_model(name, model))
    }

    /// Ask every provider at the same time what it has.
    pub fn offered_models(&self) -> Vec<Provider> {
        let providers = self.providers();
        std::thread::scope(|scope| {
            let asked: Vec<_> = providers.iter().map(|spec| scope.spawn(|| self.offer_of(spec))).collect();
            asked.into_iter().filter_map(|offer| offer.join().ok().flatten()).collect()
        })
    }

    fn offer_of(&self, provider: &BackendSpec) -> Option<Provider> {
        let (prefix, label) = provider.provider();
        let found = provider.list_models().and_then(|found| {
            ensure!(!found.is_empty(), "it has no model that Pointer can use");
            Ok(found)
        });
        let (found, problem) = match found {
            Ok(found) => (found, None),
            Err(error) => (Vec::new(), Some(format!("{error:#}"))),
        };
        if problem.as_ref().is_some_and(|problem| !provider.is_worth_a_word(problem)) {
            return None;
        }
        let place = provider.model().map(|(_, place)| place);
        let models = found.into_iter().map(|found| {
            let has_it = |spec: &&BackendSpec| {
                spec.model().is_some_and(|(model, there)| model == found.model && Some(there) == place)
            };
            let own = self.backends.iter().find(has_it).map(|spec| spec.name().to_owned());
            let backend = own.unwrap_or_else(|| format!("{prefix}/{}", found.model));
            let can_chat = self.can_chat(&backend);
            OfferedModel { label: found.label.unwrap_or(found.model), note: found.note, can_chat, backend }
        });
        Some(Provider { models: models.collect(), prefix, label, problem })
    }
}

fn is_openai(base_url: &str) -> bool {
    base_url.contains("://api.openai.com")
}

fn is_zeta(model: &str) -> bool {
    model.to_lowercase().contains("zeta-2")
}

/// Models that Ollama gives the text on both sides of the cursor.
fn fills_in_the_middle(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    ["qwen2.5-coder", "deepseek-coder-v2", "codestral", "codegemma", "starcoder2"].iter().any(|name| id.starts_with(name))
}

/// The least that a model takes. One that refuses it is asked again without, see `openai_compat`.
fn quickest_openai_effort(model: &str) -> Option<&'static str> {
    match model {
        _ if model.contains("chat") => None,
        _ if model.starts_with('o') => Some("low"),
        _ if model == "gpt-5" || model.starts_with("gpt-5-") => Some("minimal"),
        _ => Some("none"),
    }
}

/// Whether a model by this name writes text. The rest draw, listen, speak or sort.
fn writes_text(id: &str) -> bool {
    const OTHERS: [&str; 17] = [
        "embed", "whisper", "tts", "audio", "realtime", "transcribe", "image", "imagen", "dall-e", "sora", "veo",
        "moderation", "rerank", "-live", "robotics", "computer-use", "deep-research",
    ];
    let id = id.to_lowercase();
    !OTHERS.iter().any(|other| id.contains(other))
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

fn items(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

fn read_copilot(models: &Value) -> Vec<Found> {
    let found = items(models).filter(|model| model["policy"]["state"] != "disabled").filter_map(|model| {
        let note = model["billing"]["multiplier"].as_f64().map(|times| format!("costs {times}x the base rate"));
        Some(Found { model: text(&model["id"])?, label: text(&model["name"]), note })
    });
    found.filter(|found| writes_text(&found.model)).collect()
}

fn read_ollama(answer: &Value) -> Vec<Found> {
    let writes = |model: &&Value| {
        let can = &model["capabilities"];
        let is_bert = model["details"]["family"].as_str().is_some_and(|family| family.contains("bert"));
        !is_bert && (!can.is_array() || items(can).any(|it| it == "completion"))
    };
    let found = items(&answer["models"]).filter(writes).filter_map(|model| {
        Some(Found { model: text(&model["name"])?, label: None, note: None })
    });
    found.filter(|found| writes_text(&found.model)).collect()
}

fn read_openai(answer: &Value, is_openai: bool) -> Vec<Found> {
    let ids: Vec<&str> = items(&answer["data"]).filter_map(|model| model["id"].as_str()).collect();
    // OpenAI lists everything that it has ever made, and some of it only answers in another API.
    let chats = |id: &str| {
        let is_known = id.starts_with("gpt-") || id.starts_with("chatgpt-") || id.starts_with(['o']);
        is_known && !["-pro", "codex", "search", "instruct"].iter().any(|other| id.contains(other))
    };
    // `gpt-6-luna-2026-09-01` is `gpt-6-luna` as it was that day.
    let is_snapshot = |id: &str| {
        let Some((at, _)) = id.match_indices("-20").next() else { return false };
        id.len() == at + 11 && ids.contains(&&id[..at])
    };
    let mut found: Vec<Found> = items(&answer["data"])
        .filter_map(|model| Some((model["id"].as_str()?, text(&model["name"]))))
        .filter(|(id, _)| writes_text(id) && (!is_openai || (chats(id) && !is_snapshot(id))))
        .map(|(id, label)| Found { model: id.to_owned(), label, note: None })
        .collect();
    if is_openai {
        found.sort_by(|a, b| b.model.cmp(&a.model));
    }
    found
}

fn read_gemini(answer: &Value) -> Vec<Found> {
    let writes = |model: &&Value| items(&model["supportedGenerationMethods"]).any(|it| it == "generateContent");
    let found = items(&answer["models"]).filter(writes).filter_map(|model| {
        let id = model["name"].as_str()?;
        Some(Found { model: id.strip_prefix("models/").unwrap_or(id).to_owned(), label: text(&model["displayName"]), note: None })
    });
    found.filter(|found| writes_text(&found.model)).collect()
}

fn read_anthropic(answer: &Value) -> Vec<Found> {
    let found = items(&answer["data"]).filter_map(|model| {
        Some(Found { model: text(&model["id"])?, label: text(&model["display_name"]), note: None })
    });
    found.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BackendRegistry;
    use crate::http::testing::serve;
    use serde_json::json;

    fn names(found: &[Found]) -> Vec<&str> {
        found.iter().map(|found| found.model.as_str()).collect()
    }

    #[test]
    fn only_models_that_can_write_code_here_are_offered() {
        let copilot = json!([
            { "id": "claude-haiku-5.5", "name": "Claude Haiku 5.5", "billing": { "multiplier": 0.33 } },
            { "id": "off", "name": "Off", "policy": { "state": "disabled" } },
            { "id": "auto", "name": "Auto", "policy": { "state": "unconfigured" } },
            { "id": "text-embedding-3-small", "name": "Embedding" },
        ]);
        let found = read_copilot(&copilot);
        assert_eq!(names(&found), ["claude-haiku-5.5", "auto"]);
        assert_eq!(found[0].label.as_deref(), Some("Claude Haiku 5.5"));
        assert_eq!(found[0].note.as_deref(), Some("costs 0.33x the base rate"));

        let ids = |ids: &[&str]| json!({ "data": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>() });
        let openai = ids(&[
            "gpt-6-luna", "gpt-6-luna-2026-09-01", "gpt-5-2025-08-07", "gpt-6-pro", "gpt-6-codex", "gpt-image-2",
            "gpt-4o-audio-preview", "o4-mini", "omni-moderation-latest", "text-embedding-3-large", "davinci-002",
        ]);
        assert_eq!(names(&read_openai(&openai, true)), ["o4-mini", "gpt-6-luna", "gpt-5-2025-08-07"]);
        let router = ids(&["qwen/qwen3-coder", "openai/gpt-6-codex", "baai/bge-embed"]);
        assert_eq!(names(&read_openai(&router, false)), ["qwen/qwen3-coder", "openai/gpt-6-codex"]);

        let google = json!({ "models": [
            { "name": "models/gemini-3.5-pro", "displayName": "Gemini 3.5 Pro", "supportedGenerationMethods": ["generateContent"] },
            { "name": "models/gemini-3.5-flash-image", "supportedGenerationMethods": ["generateContent"] },
            { "name": "models/aqa", "supportedGenerationMethods": ["generateAnswer"] },
        ] });
        assert_eq!(names(&read_gemini(&google)), ["gemini-3.5-pro"]);

        let ollama = json!({ "models": [
            { "name": "qwen2.5-coder:7b", "details": { "family": "qwen2" } },
            { "name": "bge-m3:latest", "details": { "family": "bert" } },
            { "name": "sorter", "capabilities": ["embedding"] },
        ] });
        assert_eq!(names(&read_ollama(&ollama)), ["qwen2.5-coder:7b"]);
    }

    #[test]
    fn any_model_of_a_provider_can_be_named() {
        let mut registry = BackendRegistry::from_config(&PointerConfig::default()).unwrap();
        for name in ["copilot/mai-code-2-flash", "openai/gpt-6", "anthropic/claude-opus-5-6", "ollama/library/qwen3:8b"] {
            assert_eq!(registry.switch(name).unwrap().prompt_format(), PromptFormat::EditSpan, "{name}");
            assert_eq!(registry.active_name(), name);
        }
        assert!(registry.switch("nobody/gpt-6").is_err() && registry.switch("copilot/").is_err());

        let config = PointerConfig::default();
        let spec = |name: &str| config.spec(name).unwrap();
        let effort = |name: &str| match spec(name) {
            BackendSpec::OpenAiCompat(c) => c.reasoning_effort,
            other => panic!("{other:?}"),
        };
        assert_eq!(effort("openai/gpt-6-luna").as_deref(), Some("none"));
        assert_eq!(effort("openai/gpt-5-mini").as_deref(), Some("minimal"));
        assert_eq!(effort("openai/o4-mini").as_deref(), Some("low"));
        assert!(matches!(spec("ollama/codestral"), BackendSpec::Ollama(c) if c.prompt_format == PromptFormat::Fim));
        assert!(config.can_chat("copilot/gpt-6-luna") && !config.can_chat("zeta/zed-industries/zeta-2.1"));
    }

    #[test]
    fn a_config_can_name_one_and_still_offers_the_others() {
        let config = r#"{ "active_backend": "quick", "backends": [
            { "type": "copilot_sdk", "name": "mine", "model": "a", "bridge_script": "/my/bridge.mjs", "prompt_format": "edit_span" },
            { "type": "fallback", "name": "quick", "backends": ["mine", "copilot/b", "openai/gpt-6"] }] }"#;
        let config: PointerConfig = serde_json::from_str(config).unwrap();
        let registry = BackendRegistry::from_config(&config).unwrap();
        assert!(registry.list().contains(&"copilot/b".to_owned()));
        // Their own way to get to a provider counts for all of its models.
        let Some(BackendSpec::CopilotSdk(copilot)) = config.spec("copilot/b") else { panic!() };
        assert_eq!((copilot.model.as_str(), copilot.bridge_script.as_str()), ("b", "/my/bridge.mjs"));
    }

    #[test]
    fn each_provider_is_asked_with_its_own_key() {
        let list = r#"{"data":[{"id":"small"},{"id":"large","name":"Large"}]}"#;
        let (url, sent) = serve(vec![(200, list.into())]);
        let (broken, _sent) = serve(vec![(401, "no".into())]);
        let broken = broken.replace("127.0.0.1", "0.0.0.0");
        let config = json!({ "active_backend": "mine", "backends": [
            { "type": "open_ai_compat", "name": "mine", "base_url": url, "model": "small", "api_key": "k" },
            { "type": "anthropic", "name": "broken", "base_url": broken, "model": "m", "api_key": "k" },
        ] });
        let config: PointerConfig = serde_json::from_value(config).unwrap();
        let providers: Vec<Provider> = config.backends.iter().filter_map(|spec| config.offer_of(spec)).collect();
        // One that isn't running on this computer is no problem to tell about.
        assert_eq!(providers.len(), 1, "{providers:?}");
        let offered = |backend: &str, label: &str| OfferedModel {
            backend: backend.into(),
            label: label.into(),
            note: None,
            can_chat: true,
        };
        assert_eq!(providers[0].models, [offered("mine", "small"), offered("mine/large", "Large")]);
        let sent = sent.recv().unwrap();
        assert!(sent.path == "/models" && sent.headers.contains("authorization: bearer k"), "{}", sent.headers);
    }
}
