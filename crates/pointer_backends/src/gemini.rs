//! Direct Google Gemini API backend (Gemini 2.5 Flash / Pro / Neon).
//!
//! Leverages Gemini-native low-latency features:
//! - `thinkingConfig.thinkingBudget` (default `0` for sub-200ms inline edits, tunable for complex refactors)
//! - `responseMimeType: "application/json"` when using `PromptFormat::StructuredJson`
//! - Optional `cachedContent` resource name for large repository context caching

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    /// `0` disables thinking for minimum TTFT; increase (e.g. `256`-`1024`) for deep cross-file refactors.
    #[serde(default)]
    pub thinking_budget: u32,
    /// Optional Gemini Context Cache resource name (`cachedContents/...`).
    #[serde(default)]
    pub cached_content: Option<String>,
    #[serde(default)]
    pub temperature: f32,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_gemini_base() -> String {
    "https://generativelanguage.googleapis.com/v1beta".to_owned()
}

fn default_gemini_model() -> String {
    "gemini-2.5-flash".to_owned()
}

fn default_gemini_key_env() -> Option<String> {
    Some("GEMINI_API_KEY".to_owned())
}

fn default_format() -> PromptFormat {
    PromptFormat::StructuredJson
}

fn default_timeout_ms() -> u64 {
    12_000
}

pub struct GeminiBackend {
    config: GeminiConfig,
    agent: ureq::Agent,
}

impl GeminiBackend {
    pub fn new(config: GeminiConfig) -> Self {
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

impl PredictionBackend for GeminiBackend {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.config.prompt_format
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        let started = Instant::now();
        let base = self.config.base_url.trim_end_matches('/');
        let mut url = format!("{base}/models/{}:generateContent", self.config.model);
        if let Some(key) = self.resolve_api_key() {
            url.push_str(&format!("?key={key}"));
        }

        let mut gen_cfg = json!({
            "temperature": self.config.temperature,
            "maxOutputTokens": prompt.max_tokens,
            "thinkingConfig": {
                "thinkingBudget": self.config.thinking_budget
            }
        });
        if prompt.format == PromptFormat::StructuredJson {
            gen_cfg["responseMimeType"] = json!("application/json");
        }
        if !prompt.stop.is_empty() {
            gen_cfg["stopSequences"] = json!(prompt.stop);
        }

        let mut body = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{ "text": prompt.prompt }]
                }
            ],
            "generationConfig": gen_cfg,
        });
        if !prompt.system.is_empty() {
            body["systemInstruction"] = json!({
                "parts": [{ "text": prompt.system }]
            });
        }
        if let Some(cache) = &self.config.cached_content {
            body["cachedContent"] = json!(cache);
        }

        let mut resp = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json")
            .send_json(&body)
            .with_context(|| format!("Gemini API request to {} failed", self.config.model))?;
        let payload: Value = resp
            .body_mut()
            .read_json()
            .context("failed to decode Gemini JSON response")?;

        let text = payload["candidates"][0]["content"]["parts"][0]["text"]
            .as_str()
            .ok_or_else(|| anyhow!("missing completion text in Gemini response: {payload}"))?
            .to_owned();

        Ok(BackendCompletion {
            text,
            backend_name: self.config.name.clone(),
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}
