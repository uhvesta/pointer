//! OpenAI-compatible HTTP backend.
//!
//! Works with OpenAI, OpenRouter, Fireworks, vLLM, llama.cpp server, LM Studio,
//! DeepSeek, Groq, and Together. Supports Cursor-style **Speculative Edits** via
//! the `prediction: { type: "content", content: ... }` API field when enabled.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenAiCompatConfig {
    pub name: String,
    /// Base URL, e.g. `"https://api.openai.com/v1"` or `"http://127.0.0.1:8080/v1"`.
    pub base_url: String,
    pub model: String,
    /// Environment variable holding the API key (optional for local servers like llama.cpp/vLLM).
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Direct API key (discouraged in committed configs; prefer `api_key_env`).
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_prompt_format")]
    pub prompt_format: PromptFormat,
    /// Send `prediction: { type: "content", content }` for Speculative Edits / Predicted Outputs.
    #[serde(default = "default_true")]
    pub speculative_edits: bool,
    /// Use Server-Sent Events streaming so cancelled requests abort immediately mid-stream.
    #[serde(default)]
    pub streaming: bool,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub temperature: f32,
    /// Optional reasoning effort (`"none"`, `"minimal"`, `"low"`) for GPT-5 / o-series models.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Optional deterministic prefix cache routing key for OpenAI / Fireworks / vLLM.
    #[serde(default)]
    pub prompt_cache_key: Option<String>,
}

fn default_prompt_format() -> PromptFormat {
    PromptFormat::StructuredJson
}

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    12_000
}

pub struct OpenAiCompatBackend {
    config: OpenAiCompatConfig,
    agent: ureq::Agent,
}

impl OpenAiCompatBackend {
    pub fn new(config: OpenAiCompatConfig) -> Self {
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

    fn build_request_body(&self, prompt: &CompiledPrompt, stream: bool) -> Value {
        let mut messages = Vec::new();
        if !prompt.system.is_empty() {
            messages.push(json!({ "role": "system", "content": prompt.system }));
        }
        messages.push(json!({ "role": "user", "content": prompt.prompt }));

        let mut body = json!({
            "model": self.config.model,
            "messages": messages,
            "temperature": self.config.temperature,
            "max_tokens": prompt.max_tokens,
        });
        if stream {
            body["stream"] = json!(true);
        }
        if !prompt.stop.is_empty() {
            body["stop"] = json!(prompt.stop);
        }
        if let Some(effort) = &self.config.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        if let Some(cache_key) = &self.config.prompt_cache_key {
            body["prompt_cache_key"] = json!(cache_key);
        }

        // Speculative Edits / Predicted Outputs (OpenAI, Fireworks, vLLM, llama.cpp).
        if self.config.speculative_edits
            && let Some(draft) = &prompt.speculative_draft
        {
            body["prediction"] = json!({
                "type": "content",
                "content": draft,
            });
        }
        body
    }
}

impl PredictionBackend for OpenAiCompatBackend {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.config.prompt_format
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        let started = Instant::now();
        let url = format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'));
        let body = self.build_request_body(prompt, false);

        let mut req = self.agent.post(&url).header("Content-Type", "application/json");
        if let Some(key) = self.resolve_api_key() {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }

        let mut resp = req
            .send_json(&body)
            .with_context(|| format!("OpenAI-compatible request to {url} failed"))?;
        let payload: Value = resp
            .body_mut()
            .read_json()
            .context("failed to decode OpenAI-compatible JSON response")?;

        let text = payload["choices"][0]["message"]["content"]
            .as_str()
            .or_else(|| payload["choices"][0]["text"].as_str())
            .ok_or_else(|| anyhow!("missing completion text in response: {payload}"))?
            .to_owned();

        Ok(BackendCompletion {
            text,
            backend_name: self.config.name.clone(),
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }

    fn complete_cancellable(
        &self,
        prompt: &CompiledPrompt,
        cancel: &AtomicBool,
    ) -> Result<BackendCompletion> {
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("prediction cancelled"));
        }
        if !self.config.streaming {
            return self.complete(prompt);
        }

        let started = Instant::now();
        let url = format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'));
        let body = self.build_request_body(prompt, true);

        let mut req = self.agent.post(&url).header("Content-Type", "application/json");
        if let Some(key) = self.resolve_api_key() {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }

        let resp = req
            .send_json(&body)
            .with_context(|| format!("OpenAI-compatible streaming request to {url} failed"))?;
        let reader = BufReader::new(resp.into_body().into_reader());
        let mut accum = String::new();

        for line in reader.lines() {
            if cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("prediction cancelled mid-stream"));
            }
            let line = line.context("error reading SSE stream line")?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(':') {
                continue;
            }
            let Some(data) = trimmed.strip_prefix("data:") else {
                continue;
            };
            let payload_str = data.trim();
            if payload_str == "[DONE]" {
                break;
            }
            let Ok(chunk) = serde_json::from_str::<Value>(payload_str) else {
                continue;
            };
            if let Some(delta) = chunk["choices"][0]["delta"]["content"]
                .as_str()
                .or_else(|| chunk["choices"][0]["text"].as_str())
            {
                accum.push_str(delta);
                if let Some(stop_pos) = prompt.stop.iter().filter(|s| !s.is_empty()).filter_map(|s| accum.find(s)).min() {
                    accum.truncate(stop_pos);
                    break;
                }
            }
        }

        Ok(BackendCompletion {
            text: accum,
            backend_name: self.config.name.clone(),
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}
