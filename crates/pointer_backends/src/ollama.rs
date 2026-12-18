//! Native Ollama backend for local code models (`qwen2.5-coder`, `deepseek-coder-v2`,
//! `codestral`, `zeta`, etc.).
//!
//! Automatically routes:
//! - `PromptFormat::Fim` -> `/api/generate` with native `suffix` field
//! - `PromptFormat::EditRegion` / `PromptFormat::StructuredJson` -> `/api/chat`

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OllamaConfig {
    pub name: String,
    #[serde(default = "default_ollama_url")]
    pub base_url: String,
    pub model: String,
    #[serde(default = "default_ollama_format")]
    pub prompt_format: PromptFormat,
    /// Keep model hot in GPU memory between keystrokes (e.g. `"10m"`).
    #[serde(default = "default_keep_alive")]
    pub keep_alive: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_ollama_url() -> String {
    "http://127.0.0.1:11434".to_owned()
}

fn default_ollama_format() -> PromptFormat {
    PromptFormat::EditRegion
}

fn default_keep_alive() -> String {
    "10m".to_owned()
}

fn default_timeout_ms() -> u64 {
    15_000
}

pub struct OllamaBackend {
    config: OllamaConfig,
    agent: ureq::Agent,
}

impl OllamaBackend {
    pub fn new(config: OllamaConfig) -> Self {
        let timeout = Duration::from_millis(config.timeout_ms.max(500));
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .build()
            .into();
        Self { config, agent }
    }
}

impl PredictionBackend for OllamaBackend {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.config.prompt_format
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        let started = Instant::now();
        let base = self.config.base_url.trim_end_matches('/');

        let text = match prompt.format {
            PromptFormat::Fim => {
                let url = format!("{base}/api/generate");
                let mut body = json!({
                    "model": self.config.model,
                    "prompt": prompt.prompt,
                    "stream": false,
                    "keep_alive": self.config.keep_alive,
                    "options": {
                        "temperature": 0.0,
                        "num_predict": prompt.max_tokens,
                        "stop": prompt.stop,
                    }
                });
                if let Some(suffix) = &prompt.suffix {
                    body["suffix"] = json!(suffix);
                }
                let mut resp = self
                    .agent
                    .post(&url)
                    .send_json(&body)
                    .with_context(|| format!("Ollama FIM request to {url} failed"))?;
                let payload: Value = resp.body_mut().read_json()?;
                payload["response"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing `response` in Ollama payload: {payload}"))?
                    .to_owned()
            }
            PromptFormat::EditRegion | PromptFormat::StructuredJson => {
                let url = format!("{base}/api/chat");
                let mut messages = Vec::new();
                if !prompt.system.is_empty() {
                    messages.push(json!({ "role": "system", "content": prompt.system }));
                }
                messages.push(json!({ "role": "user", "content": prompt.prompt }));
                let body = json!({
                    "model": self.config.model,
                    "messages": messages,
                    "stream": false,
                    "keep_alive": self.config.keep_alive,
                    "options": {
                        "temperature": 0.0,
                        "num_predict": prompt.max_tokens,
                        "stop": prompt.stop,
                    }
                });
                let mut resp = self
                    .agent
                    .post(&url)
                    .send_json(&body)
                    .with_context(|| format!("Ollama chat request to {url} failed"))?;
                let payload: Value = resp.body_mut().read_json()?;
                payload["message"]["content"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing `message.content` in Ollama payload: {payload}"))?
                    .to_owned()
            }
        };

        Ok(BackendCompletion {
            text,
            backend_name: self.config.name.clone(),
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}
