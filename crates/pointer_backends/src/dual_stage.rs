//! Dual-Stage Decoupled Location + Edit Backend (arXiv:2508.10074 & arXiv:2508.02473).
//!
//! Allows pairing a fast/cheap **localizer** (e.g. local Qwen3-4B / Gemini Flash) with a
//! high-accuracy **edit generator** (e.g. Copilot SDK / Claude Sonnet / fine-tuned LoRA):
//! 1. Localizer inspects the prompt and decides `keep` vs `jump` vs `edit_here`.
//! 2. If `keep` or `jump`, returns immediately at low latency without invoking the heavy editor!
//! 3. If `edit_here`, delegates to the high-precision edit generator.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::Result;
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde_json::Value;

use crate::resilient::ask;

const LOCALIZER_SYSTEM: &str = concat!(
    "You are a fast Next Edit Localizer. Decide if the developer's next action is:\n",
    "- {\"action\":\"keep\"} (no clear edit needed)\n",
    "- {\"action\":\"jump\",\"uri\":\"...\",\"line\":0,\"column\":0,\"reason\":\"...\"}\n",
    "- {\"action\":\"edit_here\"} (edit inside the current editable region)\n",
    "Respond with JSON only."
);

pub struct DualStageBackend {
    name: String,
    localizer: Arc<dyn PredictionBackend>,
    editor: Arc<dyn PredictionBackend>,
}

impl DualStageBackend {
    pub fn new(
        name: impl Into<String>,
        localizer: Arc<dyn PredictionBackend>,
        editor: Arc<dyn PredictionBackend>,
    ) -> Self {
        Self {
            name: name.into(),
            localizer,
            editor,
        }
    }
}

impl PredictionBackend for DualStageBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.editor.prompt_format()
    }

    fn formats(&self) -> Vec<PromptFormat> {
        let mut formats = self.editor.formats();
        formats.push(PromptFormat::StructuredJson);
        formats
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        self.complete_cancellable(prompt, &AtomicBool::new(false))
    }

    fn complete_cancellable(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
        let started = Instant::now();

        // Stage 1: Fast localizer decides whether to abstain (`keep`), jump, or edit here.
        let question = CompiledPrompt {
            system: LOCALIZER_SYSTEM.to_owned(),
            ..CompiledPrompt::new(
                PromptFormat::StructuredJson,
                prompt.in_format(PromptFormat::StructuredJson).prompt.as_str(),
                96,
            )
        };
        if let Ok(answer) = self.localizer.complete_cancellable(&question, cancel)
            && let Ok(value) = serde_json::from_str::<Value>(answer.text.trim())
            && matches!(value["action"].as_str(), Some("keep" | "jump"))
        {
            return Ok(BackendCompletion {
                format: Some(PromptFormat::StructuredJson),
                ..BackendCompletion::new(
                    answer.text,
                    format!("{}[{}]", self.name, self.localizer.name()),
                    started.elapsed().as_millis() as u64,
                )
            });
        }

        // Stage 2: High-precision edit generator.
        let mut edit = ask(&self.editor, prompt, cancel)?;
        edit.backend_name = format!("{}[{}]", self.name, self.editor.name());
        edit.latency_ms = started.elapsed().as_millis() as u64;
        Ok(edit)
    }
}
