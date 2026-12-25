//! Native Ollama backend for local code models (Zeta, `qwen2.5-coder`, `deepseek-coder-v2`, etc.).
//!
//! `fim` and `zeta2_1` go to `/api/generate`, with Ollama's own `suffix` field for `fim` and
//! without a chat template for `zeta2_1`. The other formats go to `/api/chat`.

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::Result;
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::http::{Http, Reply, join_url};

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
    /// Context window in tokens. Ollama silently drops the start of a prompt that doesn't fit.
    #[serde(default = "default_num_ctx")]
    pub num_ctx: u32,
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

fn default_num_ctx() -> u32 {
    8_192
}

pub struct OllamaBackend {
    config: OllamaConfig,
    http: Http,
}

impl OllamaBackend {
    pub fn new(config: OllamaConfig) -> Self {
        let http = Http::new(config.timeout_ms);
        Self { config, http }
    }

    fn send(&self, prompt: &CompiledPrompt, cancel: Option<&AtomicBool>) -> Result<BackendCompletion> {
        let started = Instant::now();
        let mut body = json!({
            "model": self.config.model,
            "stream": true,
            "keep_alive": self.config.keep_alive,
            "options": {
                "temperature": 0.0,
                "num_predict": prompt.max_tokens,
                "num_ctx": self.config.num_ctx,
                "stop": prompt.stop,
            }
        });
        let path = match prompt.format {
            PromptFormat::Fim | PromptFormat::Zeta2_1 => {
                body["prompt"] = json!(prompt.prompt);
                match &prompt.suffix {
                    Some(suffix) => body["suffix"] = json!(suffix),
                    None => body["raw"] = json!(true),
                }
                "api/generate"
            }
            _ => {
                let mut messages = Vec::new();
                if !prompt.system.is_empty() {
                    messages.push(json!({ "role": "system", "content": prompt.system }));
                }
                messages.push(json!({ "role": "user", "content": prompt.prompt }));
                body["messages"] = json!(messages);
                "api/chat"
            }
        };
        let url = join_url(&self.config.base_url, path);
        let reply = self.http.text(&url, &[], &body, prompt.max_tokens, cancel, |message, reply: &mut Reply| {
            reply.push(&message["response"]);
            reply.push(&message["message"]["content"]);
            reply.truncated |= message["done_reason"] == "length";
            !reply.hit_stop(&prompt.stop)
        })?;
        Ok(reply.into_completion(&self.config.name, started))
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
        self.send(prompt, None)
    }

    fn complete_cancellable(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
        self.send(prompt, Some(cancel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::testing::serve;

    fn backend(base_url: &str) -> OllamaBackend {
        OllamaBackend::new(serde_json::from_value(json!({ "name": "o", "base_url": base_url, "model": "m" })).unwrap())
    }

    #[test]
    fn zeta_prompts_go_in_raw_and_replies_stream_back() {
        let reply = "{\"response\":\"ab\",\"done\":false}\n{\"response\":\"c\",\"done\":true,\"done_reason\":\"length\"}\n";
        let (url, sent) = serve(vec![(200, reply.into())]);
        let done = backend(&url).complete(&CompiledPrompt::new(PromptFormat::Zeta2_1, "p", 9)).unwrap();
        assert_eq!((done.text.as_str(), done.truncated), ("abc", true));
        let sent = sent.recv().unwrap();
        assert_eq!((sent.path.as_str(), &sent.body["raw"]), ("/api/generate", &json!(true)));
        assert_eq!(sent.body["options"]["num_ctx"], 8192);
    }

    #[test]
    fn chat_formats_use_the_chat_endpoint() {
        let (url, sent) = serve(vec![(200, "{\"message\":{\"content\":\"hi\"},\"done\":true}\n".into())]);
        assert_eq!(backend(&url).complete(&CompiledPrompt::new(PromptFormat::EditSpan, "p", 9)).unwrap().text, "hi");
        let sent = sent.recv().unwrap();
        assert_eq!((sent.path.as_str(), &sent.body["messages"][0]["role"]), ("/api/chat", &json!("user")));
    }
}
