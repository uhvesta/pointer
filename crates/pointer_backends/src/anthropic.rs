//! Direct Anthropic Claude Messages API backend with ephemeral prompt caching.
//!
//! Splits the prompt into a cache-controlled system block + stable cross-file prefix block
//! (`cache_control: { "type": "ephemeral" }`) and a volatile active-cursor block so
//! consecutive keystrokes hit Anthropic's KV prompt cache.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    #[serde(default)]
    pub temperature: f32,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_anthropic_base() -> String {
    "https://api.anthropic.com/v1".to_owned()
}

fn default_anthropic_model() -> String {
    "claude-sonnet-4-20250514".to_owned()
}

fn default_anthropic_key_env() -> Option<String> {
    Some("ANTHROPIC_API_KEY".to_owned())
}

fn default_format() -> PromptFormat {
    PromptFormat::StructuredJson
}

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    12_000
}

pub struct AnthropicBackend {
    config: AnthropicConfig,
    agent: ureq::Agent,
}

impl AnthropicBackend {
    pub fn new(config: AnthropicConfig) -> Self {
        let timeout = Duration::from_millis(config.timeout_ms.max(500));
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .build()
            .into();
        Self { config, agent }
    }

    fn resolve_api_key(&self) -> Option<String> {
        if let Some(key) = &self.config.api_key
            && !key.is_empty()
        {
            return Some(key.clone());
        }
        self.config
            .api_key_env
            .as_deref()
            .and_then(|var| std::env::var(var).ok())
            .filter(|v| !v.is_empty())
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
        let started = Instant::now();
        let url = format!("{}/messages", self.config.base_url.trim_end_matches('/'));

        // Split user prompt at `### Session Signals` so cross-file context, file prefix, and file suffix are all cached.
        let split_at = prompt
            .prompt
            .find("\n### Session Signals\n")
            .or_else(|| prompt.prompt.find("\n### Active File:"));
        let user_blocks = if self.config.prompt_caching
            && let Some(split_idx) = split_at
        {
            let stable = &prompt.prompt[..split_idx];
            let volatile = &prompt.prompt[split_idx..];
            json!([
                {
                    "type": "text",
                    "text": stable,
                    "cache_control": { "type": "ephemeral" }
                },
                {
                    "type": "text",
                    "text": volatile
                }
            ])
        } else {
            json!([{ "type": "text", "text": prompt.prompt }])
        };

        let mut body = json!({
            "model": self.config.model,
            "max_tokens": prompt.max_tokens,
            "temperature": self.config.temperature,
            "messages": [
                { "role": "user", "content": user_blocks }
            ]
        });

        if !prompt.system.is_empty() {
            let mut sys_block = json!({ "type": "text", "text": prompt.system });
            if self.config.prompt_caching {
                sys_block["cache_control"] = json!({ "type": "ephemeral" });
            }
            body["system"] = json!([sys_block]);
        }

        if !prompt.stop.is_empty() {
            body["stop_sequences"] = json!(prompt.stop);
        }

        let mut req = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("anthropic-version", "2023-06-01");
        if let Some(key) = self.resolve_api_key() {
            req = req.header("x-api-key", &key);
        }

        let mut resp = req
            .send_json(&body)
            .with_context(|| format!("Anthropic request to {url} failed"))?;
        let payload: Value = resp
            .body_mut()
            .read_json()
            .context("failed to decode Anthropic JSON response")?;

        let text = payload["content"][0]["text"]
            .as_str()
            .ok_or_else(|| anyhow!("missing completion text in Anthropic response: {payload}"))?
            .to_owned();

        Ok(BackendCompletion {
            text,
            backend_name: self.config.name.clone(),
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}
