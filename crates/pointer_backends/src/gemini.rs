//! Direct Google Gemini API backend.
//!
//! Turns thinking down as far as the model allows (`thinkingLevel` since Gemini 3, `thinkingBudget`
//! before that), asks for JSON when the prompt format is `structured_json`, and can use a
//! `cachedContent` resource for a large shared context.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Result;
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{Http, Reply, api_key, join_url, require_chat_format};

/// Room for the little thinking that a Gemini 3 model may still do. It counts as output.
const THINKING_TOKENS: u32 = 1_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GeminiConfig {
    pub name: String,
    #[serde(default = "default_gemini_base")]
    pub base_url: String,
    #[serde(default = "default_gemini_model")]
    pub model: String,
    #[serde(default = "default_gemini_key_env")]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_format")]
    pub prompt_format: PromptFormat,
    /// For Gemini 2.5: `0` turns thinking off for the quickest answer.
    #[serde(default)]
    pub thinking_budget: u32,
    /// For Gemini 3 and later: `"minimal"` (the default here) to `"high"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// Optional Gemini Context Cache resource name (`cachedContents/...`).
    #[serde(default)]
    pub cached_content: Option<String>,
    /// For Gemini 2.5. Later models ignore it, so it isn't sent to them.
    #[serde(default)]
    pub temperature: f32,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_gemini_base() -> String {
    "https://generativelanguage.googleapis.com/v1beta".to_owned()
}

fn default_gemini_model() -> String {
    "gemini-3.5-flash-lite".to_owned()
}

fn default_gemini_key_env() -> Option<String> {
    Some("GEMINI_API_KEY".to_owned())
}

fn default_format() -> PromptFormat {
    PromptFormat::EditSpan
}

fn default_timeout_ms() -> u64 {
    12_000
}

pub struct GeminiBackend {
    config: GeminiConfig,
    http: Http,
    /// The model turned down thinking so little, so it decides that itself.
    must_think: AtomicBool,
}

impl GeminiBackend {
    pub fn new(config: GeminiConfig) -> Self {
        let http = Http::new(config.timeout_ms);
        Self { config, http, must_think: AtomicBool::new(false) }
    }

    fn body(&self, prompt: &CompiledPrompt) -> Value {
        let mut generation = if takes_thinking_budget(&self.config.model) {
            json!({
                "temperature": self.config.temperature,
                "maxOutputTokens": prompt.max_tokens + self.config.thinking_budget,
                "thinkingConfig": { "thinkingBudget": self.config.thinking_budget }
            })
        } else {
            json!({
                "maxOutputTokens": prompt.max_tokens + THINKING_TOKENS,
                "thinkingConfig": {
                    "thinkingLevel": self.config.thinking_level.as_deref().unwrap_or("minimal")
                }
            })
        };
        if self.must_think.load(Ordering::Relaxed) {
            generation["maxOutputTokens"] = json!(prompt.max_tokens + 4 * THINKING_TOKENS);
            generation.as_object_mut().map(|generation| generation.remove("thinkingConfig"));
        }
        if prompt.format == PromptFormat::StructuredJson {
            generation["responseMimeType"] = json!("application/json");
        }
        if !prompt.stop.is_empty() {
            generation["stopSequences"] = json!(prompt.stop);
        }
        let mut body = json!({
            "contents": [{ "role": "user", "parts": [{ "text": prompt.prompt }] }],
            "generationConfig": generation,
        });
        if !prompt.system.is_empty() {
            body["systemInstruction"] = json!({ "parts": [{ "text": prompt.system }] });
        }
        if let Some(cache) = &self.config.cached_content {
            body["cachedContent"] = json!(cache);
        }
        body
    }

    fn send(&self, prompt: &CompiledPrompt, cancel: Option<&AtomicBool>) -> Result<BackendCompletion> {
        let answer = self.ask(prompt, cancel);
        // The Pro models don't let it be turned off.
        let is_refused = |error: &anyhow::Error| {
            let error = format!("{error:#}").to_lowercase();
            error.contains("answered 400") && error.contains("thinking")
        };
        if answer.as_ref().is_err_and(is_refused) && !self.must_think.swap(true, Ordering::Relaxed) {
            return self.ask(prompt, cancel);
        }
        answer
    }

    fn ask(&self, prompt: &CompiledPrompt, cancel: Option<&AtomicBool>) -> Result<BackendCompletion> {
        require_chat_format(&self.config.name, prompt)?;
        let started = Instant::now();
        // In a header, because an address ends up in logs and error messages.
        let key = api_key(&self.config.base_url, self.config.api_key.as_deref(), self.config.api_key_env.as_deref())?;
        let headers: Vec<(&str, &str)> = key.iter().map(|key| ("x-goog-api-key", key.as_str())).collect();
        let path = format!("models/{}:streamGenerateContent?alt=sse", self.config.model);
        let url = join_url(&self.config.base_url, &path);
        let reply = self.http.text(&url, &headers, &self.body(prompt), prompt.max_tokens, cancel, |message, reply: &mut Reply| {
            let candidate = &message["candidates"][0];
            for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
                if part["thought"] != true {
                    reply.push(&part["text"]);
                }
            }
            reply.truncated |= candidate["finishReason"] == "MAX_TOKENS";
            true
        })?;
        Ok(reply.into_completion(&self.config.name, started))
    }
}

fn takes_thinking_budget(model: &str) -> bool {
    ["gemini-1", "gemini-2"].iter().any(|old| model.starts_with(old))
}

impl PredictionBackend for GeminiBackend {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.config.prompt_format
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        self.send(prompt, None)
    }

    fn complete_cancellable(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
        self.send(prompt, Some(cancel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::testing::{serve, sse};

    fn backend(base_url: &str, model: &str) -> GeminiBackend {
        let config = json!({ "name": "g", "base_url": base_url, "model": model, "api_key": "k" });
        GeminiBackend::new(serde_json::from_value(config).unwrap())
    }

    #[test]
    fn joins_the_parts_and_keeps_the_key_out_of_the_address() {
        let (url, sent) = serve(vec![(
            200,
            sse(&[
                json!({ "candidates": [{ "content": { "parts": [{ "text": "why", "thought": true }, { "text": "a" }] } }] }),
                json!({ "candidates": [{ "content": { "parts": [{ "text": "b" }] }, "finishReason": "MAX_TOKENS" }] }),
            ]),
        )]);
        let prompt = CompiledPrompt::new(PromptFormat::EditSpan, "p", 9);
        let done = backend(&url, "gemini-3.5-flash-lite").complete(&prompt).unwrap();
        assert_eq!((done.text.as_str(), done.truncated), ("ab", true));
        let sent = sent.recv().unwrap();
        assert_eq!(sent.path, "/models/gemini-3.5-flash-lite:streamGenerateContent?alt=sse");
        assert!(sent.headers.contains("x-goog-api-key: k"));
    }

    #[test]
    fn a_model_that_has_to_think_is_asked_again() {
        let refusal = r#"{"error":{"message":"Budget 0 is invalid. This model only works in thinking mode."}}"#;
        let answer = sse(&[json!({ "candidates": [{ "content": { "parts": [{ "text": "a" }] } }] })]);
        let (url, sent) = serve(vec![(400, refusal.into()), (200, answer)]);
        let done = backend(&url, "gemini-2.5-pro").complete(&CompiledPrompt::new(PromptFormat::EditSpan, "p", 9)).unwrap();
        assert_eq!(done.text, "a");
        let configs: Vec<bool> = sent.iter().map(|sent| sent.body["generationConfig"]["thinkingConfig"].is_null()).collect();
        assert_eq!(configs, [false, true]);
    }

    #[test]
    fn thinking_is_turned_down_the_way_each_model_wants() {
        let config = |model: &str| {
            backend("http://h", model).body(&CompiledPrompt::new(PromptFormat::EditSpan, "p", 9))["generationConfig"].clone()
        };
        assert_eq!(config("gemini-2.5-flash")["thinkingConfig"], json!({ "thinkingBudget": 0 }));
        assert_eq!(config("gemini-3.5-flash-lite")["thinkingConfig"], json!({ "thinkingLevel": "minimal" }));
        assert!(config("gemini-3.5-flash-lite")["temperature"].is_null());
    }
}
