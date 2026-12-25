//! Direct Anthropic Claude Messages API backend with ephemeral prompt caching.
//!
//! Splits the prompt into a cache-controlled system block + stable cross-file prefix block
//! (`cache_control: { "type": "ephemeral" }`) and a volatile active-cursor block so
//! consecutive keystrokes hit Anthropic's KV prompt cache.

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::Result;
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{Http, Reply, api_key, join_url, require_chat_format};

/// Room for thinking that a model does even at low effort. It counts towards the output limit.
const THINKING_TOKENS: u32 = 2_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnthropicConfig {
    pub name: String,
    #[serde(default = "default_anthropic_base")]
    pub base_url: String,
    #[serde(default = "default_anthropic_model")]
    pub model: String,
    #[serde(default = "default_anthropic_key_env")]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_format")]
    pub prompt_format: PromptFormat,
    #[serde(default = "default_true")]
    pub prompt_caching: bool,
    /// No longer sent, because the API rejects it. Kept so that older configs still load.
    #[serde(default)]
    pub temperature: f32,
    /// `"low"` to `"max"`. By default the lowest that the model takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_anthropic_base() -> String {
    "https://api.anthropic.com/v1".to_owned()
}

fn default_anthropic_model() -> String {
    "claude-haiku-5-5".to_owned()
}

fn default_anthropic_key_env() -> Option<String> {
    Some("ANTHROPIC_API_KEY".to_owned())
}

fn default_format() -> PromptFormat {
    PromptFormat::EditSpan
}

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    12_000
}

pub struct AnthropicBackend {
    config: AnthropicConfig,
    http: Http,
}

impl AnthropicBackend {
    pub fn new(config: AnthropicConfig) -> Self {
        let http = Http::new(config.timeout_ms);
        Self { config, http }
    }

    fn body(&self, prompt: &CompiledPrompt) -> Value {
        // Split before `### Session Signals`, so that related code and the rest of the file are
        // read from the cache while the user types.
        let split_at = prompt
            .prompt
            .find("\n### Session Signals\n")
            .or_else(|| prompt.prompt.find("\n### Active File:"))
            .filter(|&at| at > 0 && self.config.prompt_caching);
        let content = match split_at {
            Some(at) => json!([
                { "type": "text", "text": &prompt.prompt[..at], "cache_control": { "type": "ephemeral" } },
                { "type": "text", "text": &prompt.prompt[at..] }
            ]),
            None => json!([{ "type": "text", "text": prompt.prompt }]),
        };
        let quickest = quickest_settings(&self.config.model);
        let mut body = json!({
            "model": self.config.model,
            "max_tokens": prompt.max_tokens + quickest.spare_tokens,
            "messages": [{ "role": "user", "content": content }],
            "stream": true,
        });
        if let Some(thinking) = quickest.thinking.filter(|_| self.config.effort.is_none()) {
            body["thinking"] = json!({ "type": thinking });
        }
        if let Some(effort) = self.config.effort.as_deref().or(quickest.effort) {
            body["output_config"] = json!({ "effort": effort });
        }
        if !prompt.system.is_empty() {
            let mut system = json!({ "type": "text", "text": prompt.system });
            if self.config.prompt_caching {
                system["cache_control"] = json!({ "type": "ephemeral" });
            }
            body["system"] = json!([system]);
        }
        if !prompt.stop.is_empty() {
            body["stop_sequences"] = json!(prompt.stop);
        }
        body
    }

    fn send(&self, prompt: &CompiledPrompt, cancel: Option<&AtomicBool>) -> Result<BackendCompletion> {
        require_chat_format(&self.config.name, prompt)?;
        let started = Instant::now();
        let key = api_key(&self.config.base_url, self.config.api_key.as_deref(), self.config.api_key_env.as_deref())?;
        let mut headers = vec![("anthropic-version", "2023-06-01")];
        headers.extend(key.iter().map(|key| ("x-api-key", key.as_str())));
        let url = join_url(&self.config.base_url, "messages");
        let reply = self.http.text(&url, &headers, &self.body(prompt), prompt.max_tokens, cancel, |event, reply: &mut Reply| {
            // Only text counts: thinking arrives as deltas of another type.
            if event["delta"]["type"] == "text_delta" {
                reply.push(&event["delta"]["text"]);
            }
            reply.truncated |= event["delta"]["stop_reason"] == "max_tokens";
            event["type"] != "message_stop"
        })?;
        Ok(reply.into_completion(&self.config.name, started))
    }
}

struct Quickest {
    thinking: Option<&'static str>,
    effort: Option<&'static str>,
    spare_tokens: u32,
}

/// The settings that make each model answer soonest. They differ in whether thinking can be turned
/// off, how, and whether they take an effort at all.
/// See <https://platform.claude.com/docs/en/build-with-claude/adaptive-thinking>.
fn quickest_settings(model: &str) -> Quickest {
    let id = model.rsplit('/').next().unwrap_or(model);
    let is = |name: &str| id == name || id.strip_prefix(name).is_some_and(|rest| rest.starts_with("-20"));
    let off = |thinking| Quickest { thinking: Some(thinking), effort: Some("low"), spare_tokens: 0 };
    if is("claude-haiku-5-5") || is("claude-sonnet-5") || is("claude-opus-5") {
        off("disabled")
    } else if is("claude-sonnet-5-5") {
        off("between_tools")
    } else if ["claude-opus-4-6", "claude-opus-4-7", "claude-opus-4-8", "claude-sonnet-4-6"].iter().any(|m| is(m)) {
        // Not thinking is their default.
        Quickest { thinking: None, effort: Some("low"), spare_tokens: 0 }
    } else if id.starts_with("claude-3") || ["-4", "-4-0", "-4-1", "-4-5"].iter().any(|v| {
        ["claude-haiku", "claude-sonnet", "claude-opus"].iter().any(|family| is(&format!("{family}{v}")))
    }) {
        Quickest { thinking: None, effort: None, spare_tokens: 0 }
    } else {
        // Newer models always think, so give them room for it.
        Quickest { thinking: None, effort: Some("low"), spare_tokens: THINKING_TOKENS }
    }
}

impl PredictionBackend for AnthropicBackend {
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

    fn backend(base_url: &str, model: &str) -> AnthropicBackend {
        let config = json!({ "name": "a", "base_url": base_url, "model": model, "api_key": "k", "temperature": 0.0 });
        AnthropicBackend::new(serde_json::from_value(config).unwrap())
    }

    #[test]
    fn reads_text_and_skips_thinking() {
        let (url, sent) = serve(vec![(
            200,
            sse(&[
                json!({ "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "hmm" } }),
                json!({ "type": "content_block_delta", "delta": { "type": "text_delta", "text": "let " } }),
                json!({ "type": "content_block_delta", "delta": { "type": "text_delta", "text": "x" } }),
                json!({ "type": "message_delta", "delta": { "stop_reason": "max_tokens" } }),
                json!({ "type": "message_stop" }),
            ]),
        )]);
        let prompt = CompiledPrompt::new(PromptFormat::EditSpan, "file\n### Session Signals\nedits", 9);
        let done = backend(&url, "claude-haiku-5-5").complete(&prompt).unwrap();
        assert_eq!((done.text.as_str(), done.truncated), ("let x", true));
        let sent = sent.recv().unwrap();
        assert_eq!(sent.path, "/messages");
        assert!(sent.headers.contains("x-api-key: k"));
        let content = &sent.body["messages"][0]["content"];
        assert_eq!((&content[0]["text"], &content[0]["cache_control"]["type"]), (&json!("file"), &json!("ephemeral")));
    }

    #[test]
    fn each_model_gets_the_settings_it_accepts() {
        let body = |model: &str| backend("http://h", model).body(&CompiledPrompt::new(PromptFormat::EditSpan, "p", 100));
        let haiku = body("claude-haiku-5-5");
        assert_eq!((&haiku["thinking"]["type"], &haiku["output_config"]["effort"]), (&json!("disabled"), &json!("low")));
        assert_eq!(haiku["max_tokens"], 100);
        assert!(haiku["temperature"].is_null());
        let sonnet = body("claude-sonnet-5-6");
        assert!(sonnet["thinking"].is_null());
        assert_eq!(sonnet["max_tokens"], 100 + THINKING_TOKENS);
        let old = body("claude-haiku-4-5-20251001");
        assert!(old["thinking"].is_null() && old["output_config"].is_null());
    }
}
