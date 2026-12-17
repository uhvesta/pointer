//! Deterministic Mock Backend for tests and offline verification.

use std::collections::VecDeque;
use std::sync::Mutex;

use anyhow::Result;
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};

pub struct MockBackend {
    name: String,
    format: PromptFormat,
    responses: Mutex<VecDeque<String>>,
    default_response: String,
}

impl MockBackend {
    pub fn new(name: impl Into<String>, format: PromptFormat, default_response: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            format,
            responses: Mutex::new(VecDeque::new()),
            default_response: default_response.into(),
        }
    }

    pub fn enqueue(&self, response: impl Into<String>) {
        if let Ok(mut q) = self.responses.lock() {
            q.push_back(response.into());
        }
    }
}

impl PredictionBackend for MockBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.format
    }

    fn complete(&self, _prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        let text = self
            .responses
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front())
            .unwrap_or_else(|| self.default_response.clone());
        Ok(BackendCompletion {
            text,
            backend_name: self.name.clone(),
            latency_ms: 1,
        })
    }
}
