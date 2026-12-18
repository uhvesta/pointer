//! Dual-Stage Decoupled Location + Edit Backend (arXiv:2508.10074 & arXiv:2508.02473).
//!
//! Allows pairing a fast/cheap **localizer** (e.g. local Qwen3-4B / Gemini Flash) with a
//! high-accuracy **edit generator** (e.g. Copilot SDK / Claude Sonnet / fine-tuned LoRA):
//! 1. Localizer inspects the prompt and decides `keep` vs `jump` vs `edit_here`.
//! 2. If `keep` or `jump`, returns immediately at low latency without invoking the heavy editor!
//! 3. If `edit_here`, delegates to the high-precision edit generator.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde_json::Value;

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

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        let started = Instant::now();

        // Stage 1: Fast localizer decides whether to abstain (`keep`), jump, or edit here.
        let loc_prompt = CompiledPrompt {
            format: PromptFormat::StructuredJson,
            system: concat!(
                "You are a fast Next Edit Localizer. Decide if the developer's next action is:\n",
                "- {\"action\":\"keep\"} (no clear edit needed)\n",
                "- {\"action\":\"jump\",\"uri\":\"...\",\"line\":0,\"column\":0,\"reason\":\"...\"}\n",
                "- {\"action\":\"edit_here\"} (edit inside the current editable region)\n",
                "Respond with JSON only."
            )
            .to_owned(),
            prompt: prompt.prompt.clone(),
            suffix: None,
            speculative_draft: None,
            stop: Vec::new(),
            max_tokens: 96,
        };

        if let Ok(loc_res) = self.localizer.complete(&loc_prompt) {
            if let Ok(val) = serde_json::from_str::<Value>(loc_res.text.trim()) {
                match val["action"].as_str() {
                    Some("keep") | Some("jump") => {
                        return Ok(BackendCompletion {
                            text: loc_res.text,
                            backend_name: format!("{}[{}]", self.name, self.localizer.name()),
                            latency_ms: started.elapsed().as_millis() as u64,
                        });
                    }
                    _ => {}
                }
            }
        }

        // Stage 2: High-precision edit generator.
        let mut edit_res = self.editor.complete(prompt)?;
        edit_res.backend_name = format!("{}[{}]", self.name, self.editor.name());
        edit_res.latency_ms = started.elapsed().as_millis() as u64;
        Ok(edit_res)
    }
}
