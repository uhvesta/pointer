//! OpenAI-compatible HTTP backend.
//!
//! Works with OpenAI, OpenRouter, Fireworks, vLLM, llama.cpp server, LM Studio, DeepSeek, Groq,
//! and Together. Chat formats go to `/chat/completions`. `fim` and `zeta2_1` are raw prompts, so
//! they go to `/completions`, where no chat template is wrapped around them.
//!
//! Can send `prediction: { type: "content", content }` (Predicted Outputs), which lets a server
//! check the likely reply in one pass instead of writing it token by token.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Result;
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{Http, Reply, api_key, join_url};

/// Room for hidden reasoning, which counts towards the output limit.
const REASONING_TOKENS: u32 = 2_000;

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
    /// Stream the reply, so that a cancelled request stops at once and stops being billed.
    #[serde(default = "default_true")]
    pub streaming: bool,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub temperature: f32,
    /// Reasoning effort for models that reason. `"none"` is the fastest that current ones take.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Optional deterministic prefix cache routing key for OpenAI / Fireworks / vLLM.
    #[serde(default)]
    pub prompt_cache_key: Option<String>,
    /// How this model wants a fill-in-the-middle prompt laid out, with `{prefix}` and `{suffix}`
    /// in it. Leave it out for servers that take a `suffix` field, such as DeepSeek's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fim_template: Option<String>,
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
    http: Http,
    /// The model turned the effort down, so it is no longer sent.
    refuses_effort: AtomicBool,
}

impl OpenAiCompatBackend {
    pub fn new(config: OpenAiCompatConfig) -> Self {
        let http = Http::new(config.timeout_ms);
        Self { config, http, refuses_effort: AtomicBool::new(false) }
    }

    /// The path to post to, and the body.
    fn request(&self, prompt: &CompiledPrompt) -> (&'static str, Value) {
        match prompt.format {
            PromptFormat::Fim | PromptFormat::Zeta2_1 => ("completions", self.completion_body(prompt)),
            _ => ("chat/completions", self.chat_body(prompt)),
        }
    }

    fn completion_body(&self, prompt: &CompiledPrompt) -> Value {
        let mut body = json!({
            "model": self.config.model,
            "prompt": prompt.prompt,
            "temperature": self.config.temperature,
            "max_tokens": prompt.max_tokens,
            "stream": self.config.streaming,
        });
        if let Some(suffix) = &prompt.suffix {
            match &self.config.fim_template {
                Some(template) => body["prompt"] = json!(fill(template, &prompt.prompt, suffix)),
                None => body["suffix"] = json!(suffix),
            }
        }
        if !prompt.stop.is_empty() {
            body["stop"] = json!(prompt.stop);
        }
        if let Some(cache_key) = &self.config.prompt_cache_key {
            body["prompt_cache_key"] = json!(cache_key);
        }
        body
    }

    fn chat_body(&self, prompt: &CompiledPrompt) -> Value {
        let config = &self.config;
        let mut messages = Vec::new();
        if !prompt.system.is_empty() {
            messages.push(json!({ "role": "system", "content": prompt.system }));
        }
        messages.push(json!({ "role": "user", "content": prompt.prompt }));
        let mut body = json!({
            "model": config.model,
            "messages": messages,
            "stream": config.streaming,
        });
        if let Some(cache_key) = &config.prompt_cache_key {
            body["prompt_cache_key"] = json!(cache_key);
        }

        let at_openai = config.base_url.contains("://api.openai.com");
        let reasons = is_openai_reasoning_model(&config.model);
        let effort = config.reasoning_effort.as_ref().filter(|_| !self.refuses_effort.load(Ordering::Relaxed));
        // OpenAI answers 400 to an effort for a model that doesn't reason.
        if let Some(effort) = effort.filter(|_| reasons || !at_openai) {
            body["reasoning_effort"] = json!(effort);
        }
        if reasons {
            // These reject `max_tokens`, `temperature`, `stop` and `prediction`.
            let spare = if effort.is_some_and(|effort| effort == "none") { 0 } else { REASONING_TOKENS };
            body["max_completion_tokens"] = json!(prompt.max_tokens + spare);
            return body;
        }
        body["temperature"] = json!(config.temperature);
        body["max_tokens"] = json!(prompt.max_tokens);
        if !prompt.stop.is_empty() {
            body["stop"] = json!(prompt.stop);
        }
        if let Some(draft) = prompt.speculative_draft.as_ref().filter(|_| config.speculative_edits) {
            body["prediction"] = json!({ "type": "content", "content": draft });
        }
        body
    }

    fn send(&self, prompt: &CompiledPrompt, cancel: Option<&AtomicBool>) -> Result<BackendCompletion> {
        let answer = self.ask(prompt, cancel);
        // Models differ in the least effort that they take, and one that isn't listed anywhere says so.
        let is_refused = |error: &anyhow::Error| {
            let error = format!("{error:#}");
            error.contains("answered 400") && error.contains("reasoning_effort")
        };
        if answer.as_ref().is_err_and(is_refused) && !self.refuses_effort.swap(true, Ordering::Relaxed) {
            return self.ask(prompt, cancel);
        }
        answer
    }

    fn ask(&self, prompt: &CompiledPrompt, cancel: Option<&AtomicBool>) -> Result<BackendCompletion> {
        let started = Instant::now();
        let (path, body) = self.request(prompt);
        let auth = api_key(&self.config.base_url, self.config.api_key.as_deref(), self.config.api_key_env.as_deref())?
            .map(|key| format!("Bearer {key}"));
        let headers: Vec<(&str, &str)> = auth.iter().map(|value| ("Authorization", value.as_str())).collect();
        let url = join_url(&self.config.base_url, path);
        let reply = self.http.text(&url, &headers, &body, prompt.max_tokens, cancel, |message, reply: &mut Reply| {
            let choice = &message["choices"][0];
            for text in [&choice["delta"]["content"], &choice["message"]["content"], &choice["text"]] {
                reply.push(text);
            }
            reply.truncated |= choice["finish_reason"] == "length";
            !reply.hit_stop(&prompt.stop)
        })?;
        Ok(reply.into_completion(&self.config.name, started))
    }
}

fn fill(template: &str, prefix: &str, suffix: &str) -> String {
    // Only the template's own `{suffix}` counts, not one that the code happens to contain.
    template
        .split("{prefix}")
        .map(|part| part.split("{suffix}").collect::<Vec<_>>().join(suffix))
        .collect::<Vec<_>>()
        .join(prefix)
}

/// OpenAI's o-series, and GPT-5 and later, wherever they are served from.
fn is_openai_reasoning_model(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    let number = |rest: &str| rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>();
    match (id.strip_prefix("gpt-"), id.strip_prefix('o')) {
        (Some(rest), _) => number(rest).is_ok_and(|major| major >= 5),
        (_, Some(rest)) => number(rest).is_ok(),
        _ => false,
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

    fn backend(base_url: &str, extra: Value) -> OpenAiCompatBackend {
        let mut config = json!({ "name": "b", "base_url": base_url, "model": "m" });
        for (key, value) in extra.as_object().unwrap() {
            config[key.as_str()] = value.clone();
        }
        OpenAiCompatBackend::new(serde_json::from_value(config).unwrap())
    }

    fn prompt(format: PromptFormat) -> CompiledPrompt {
        CompiledPrompt {
            system: "sys".into(),
            suffix: (format == PromptFormat::Fim).then(|| "AFTER".into()),
            speculative_draft: Some("draft".into()),
            stop: vec!["<end>".into()],
            ..CompiledPrompt::new(format, "BEFORE", 64)
        }
    }

    #[test]
    fn reads_a_streamed_chat_reply_up_to_the_stop() {
        let (url, sent) = serve(vec![(
            200,
            sse(&[
                json!({ "choices": [{ "delta": { "role": "assistant" } }] }),
                json!({ "choices": [{ "delta": { "content": "let x" } }] }),
                json!({ "choices": [{ "delta": { "content": " = 1;<e" } }] }),
                json!({ "choices": [{ "delta": { "content": "nd>junk" } }] }),
            ]),
        )]);
        let done = backend(&url, json!({ "temperature": 0.0 })).complete(&prompt(PromptFormat::EditSpan)).unwrap();
        assert_eq!((done.text.as_str(), done.truncated), ("let x = 1;", false));
        let sent = sent.recv().unwrap();
        assert_eq!(sent.path, "/chat/completions");
        assert_eq!(sent.body["prediction"]["content"], "draft");
        assert_eq!(sent.body["max_tokens"], 64);
    }

    #[test]
    fn says_when_the_model_ran_out_of_tokens() {
        let whole = json!({ "choices": [{ "message": { "content": "half" }, "finish_reason": "length" }] });
        let (url, _sent) = serve(vec![(200, serde_json::to_string_pretty(&whole).unwrap())]);
        let done = backend(&url, json!({ "streaming": false })).complete(&prompt(PromptFormat::EditSpan)).unwrap();
        assert_eq!((done.text.as_str(), done.truncated), ("half", true));
    }

    #[test]
    fn raw_prompts_skip_the_chat_template() {
        let reply = || (200, sse(&[json!({ "choices": [{ "text": "x" }] })]));
        let (url, sent) = serve(vec![reply(), reply(), reply()]);
        backend(&url, json!({})).complete(&prompt(PromptFormat::Zeta2_1)).unwrap();
        let zeta = sent.recv().unwrap();
        assert_eq!((zeta.path.as_str(), &zeta.body["prompt"]), ("/completions", &json!("BEFORE")));

        backend(&url, json!({})).complete(&prompt(PromptFormat::Fim)).unwrap();
        assert_eq!(sent.recv().unwrap().body["suffix"], "AFTER");

        let template = json!({ "fim_template": "<P>{prefix}<S>{suffix}<M>" });
        backend(&url, template).complete(&prompt(PromptFormat::Fim)).unwrap();
        let filled = sent.recv().unwrap().body;
        assert_eq!(filled["prompt"], "<P>BEFORE<S>AFTER<M>");
        assert!(filled["suffix"].is_null());
    }

    #[test]
    fn reasoning_models_get_only_what_they_accept() {
        let config = json!({ "model": "openai/gpt-6-luna", "reasoning_effort": "none" });
        let (_, body) = backend("http://h", config).request(&prompt(PromptFormat::EditSpan));
        assert_eq!((&body["max_completion_tokens"], &body["reasoning_effort"]), (&json!(64), &json!("none")));
        for refused in ["max_tokens", "temperature", "stop", "prediction"] {
            assert!(body[refused].is_null(), "{refused}");
        }
        let old = json!({ "model": "gpt-4.1-mini", "reasoning_effort": "minimal" });
        let (_, body) = backend("https://api.openai.com/v1", old).request(&prompt(PromptFormat::EditSpan));
        assert!(body["reasoning_effort"].is_null());
        assert!(!is_openai_reasoning_model("gpt-4o") && !is_openai_reasoning_model("olmo"));
        assert!(is_openai_reasoning_model("o4-mini") && is_openai_reasoning_model("gpt-5"));
    }

    #[test]
    fn an_effort_that_the_model_refuses_is_left_out() {
        let refusal = r#"{"error":{"message":"Unsupported value: 'reasoning_effort' does not support 'none'"}}"#;
        let answer = || (200, sse(&[json!({ "choices": [{ "delta": { "content": "x" } }] })]));
        let (url, sent) = serve(vec![(400, refusal.into()), answer(), answer()]);
        let backend = backend(&url, json!({ "model": "gpt-7", "reasoning_effort": "none" }));
        for _ in 0..2 {
            assert_eq!(backend.complete(&prompt(PromptFormat::EditSpan)).unwrap().text, "x");
        }
        let efforts: Vec<Value> = sent.iter().map(|sent| sent.body["reasoning_effort"].clone()).collect();
        assert_eq!(efforts, [json!("none"), Value::Null, Value::Null]);
    }

    #[test]
    fn an_error_carries_what_the_server_said() {
        let (url, _sent) = serve(vec![(404, r#"{"error":{"message":"model m was retired"}}"#.into())]);
        let error = backend(&url, json!({ "api_key": "secret" })).complete(&prompt(PromptFormat::EditSpan)).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("404") && message.contains("model m was retired"), "{message}");
        assert!(!message.contains("secret"));
    }

    #[test]
    fn a_cancelled_prediction_stops_reading() {
        let (url, _sent) = serve(vec![(200, sse(&[json!({ "choices": [{ "delta": { "content": "x" } }] })]))]);
        let cancelled = AtomicBool::new(true);
        let result = backend(&url, json!({})).complete_cancellable(&prompt(PromptFormat::EditSpan), &cancelled);
        assert!(result.unwrap_err().to_string().contains("cancelled"));
    }
}
