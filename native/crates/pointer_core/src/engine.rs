//! Top-level `PointerEngine` orchestrating workspace state, incremental edit history,
//! cross-file intent inference, speculative caching, backend dispatch, and online calibration.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::calibration::OnlineCalibrator;
use crate::context::{ContextConfig, PredictionContext, WorkspaceContext};
use crate::history::{EditHistory, EditHistoryConfig};
use crate::prompt::{compile_prompt, parse_completion};
use crate::speculative::SpeculativeCache;
use crate::types::{
    BackendCompletion, CompiledPrompt, Diagnostic, DocumentUri, FeedbackOutcome, Position,
    Prediction, PredictionAction, PromptFormat, TriggerKind,
};

/// Pluggable backend interface implemented by any LLM provider (OpenAI-compatible, Ollama,
/// GitHub Copilot SDK, arbitrary external command, local llama.cpp/vLLM, etc.).
pub trait PredictionBackend: Send + Sync {
    /// Human-readable backend identifier (e.g. `"ollama:qwen2.5-coder:7b"`, `"copilot-sdk"`).
    fn name(&self) -> &str;

    /// Preferred prompt format for this backend.
    fn prompt_format(&self) -> PromptFormat;

    /// Execute a completion request against the backend.
    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion>;
}

/// Engine-level configuration.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub context: ContextConfig,
    pub history: EditHistoryConfig,
    pub enable_speculative_cache: bool,
    pub enable_calibration_gate: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            context: ContextConfig::default(),
            history: EditHistoryConfig::default(),
            enable_speculative_cache: true,
            enable_calibration_gate: true,
        }
    }
}

/// Diagnostic snapshot of engine state for UI status bars / `:PointerStatus`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineStatus {
    pub active_backend: String,
    pub open_documents: usize,
    pub history_hunks: usize,
    pub accepted_count: u64,
    pub rejected_count: u64,
    pub accept_rate: f32,
    pub confidence_threshold: f32,
}

/// The main Pointer Next Edit Prediction engine.
///
/// Designed to be embedded directly inside RSCode's `Workbench` OR hosted inside `pointerd`
/// for Neovim and other editors.
pub struct PointerEngine {
    config: EngineConfig,
    workspace: WorkspaceContext,
    history: EditHistory,
    cache: SpeculativeCache,
    calibrator: OnlineCalibrator,
    backend: Arc<dyn PredictionBackend>,
    next_prediction_id: u64,
}

impl PointerEngine {
    pub fn new(backend: Arc<dyn PredictionBackend>, config: EngineConfig) -> Self {
        let history = EditHistory::new(config.history.clone());
        Self {
            config,
            workspace: WorkspaceContext::default(),
            history,
            cache: SpeculativeCache::default(),
            calibrator: OnlineCalibrator::default(),
            backend,
            next_prediction_id: 1,
        }
    }

    pub fn set_backend(&mut self, backend: Arc<dyn PredictionBackend>) {
        self.backend = backend;
        self.cache.clear();
    }

    pub fn backend(&self) -> &Arc<dyn PredictionBackend> {
        &self.backend
    }

    pub fn did_open(&mut self, uri: DocumentUri, language_id: String, text: &str, version: u64) {
        self.workspace.open_document(uri, language_id, text, version);
    }

    pub fn did_change(&mut self, uri: &str, text: &str, version: u64) {
        self.workspace.update_document(uri, text, version, &mut self.history);
    }

    pub fn did_close(&mut self, uri: &str) {
        self.workspace.close_document(uri);
    }

    pub fn did_move_cursor(&mut self, uri: &str, cursor: Position) {
        self.workspace.update_cursor(uri, cursor);
    }

    pub fn did_update_diagnostics(&mut self, uri: &str, diagnostics: Vec<Diagnostic>) {
        self.workspace.update_diagnostics(uri, diagnostics);
    }

    pub fn build_context(&self, uri: &str, cursor: Position, trigger: TriggerKind) -> Option<PredictionContext> {
        self.workspace
            .build_context(uri, cursor, trigger, &self.history, &self.config.context)
    }

    /// Record user feedback on a prediction and advance Tab-Tab-Tab chain state if accepted.
    pub fn record_feedback(&mut self, prediction_id: &str, outcome: FeedbackOutcome) {
        self.calibrator.record_feedback(prediction_id, outcome);
        match outcome {
            FeedbackOutcome::Accepted => {
                let next_jump = self.cache.active().and_then(|p| match &p.action {
                    PredictionAction::Edit { next_jump, .. } if p.id == prediction_id => next_jump.clone(),
                    _ => None,
                });
                self.cache.clear();
                self.cache.set_pending_jump(next_jump);
            }
            FeedbackOutcome::Rejected | FeedbackOutcome::Ignored => {
                self.cache.clear();
                self.cache.set_pending_jump(None);
            }
            FeedbackOutcome::PartialAccepted => {}
        }
    }

    /// Predict the next edit or cursor jump at `(uri, cursor)`.
    ///
    /// 1. Checks Tab-Tab-Tab pending jump when triggered immediately after an accept.
    /// 2. Checks the zero-latency speculative prefix cache (forward stability).
    /// 3. Builds cross-file `PredictionContext`, compiles prompt for the active backend,
    ///    invokes the backend, extracts minimal diffs, and applies the online confidence gate.
    pub fn predict(&mut self, uri: &str, cursor: Position, trigger: TriggerKind) -> Result<Prediction> {
        let doc_version = self.workspace.document(uri).map_or(0, |d| d.version);

        // 1. Tab-Tab-Tab chained jump immediately after accepting an edit.
        if matches!(trigger, TriggerKind::AfterAccept)
            && let Some(target) = self.cache.take_pending_jump()
        {
            let id = self.alloc_id();
            let pred = Prediction {
                id,
                action: PredictionAction::Jump { target },
                confidence: 0.9,
                backend: self.backend.name().to_owned(),
                document_version: doc_version,
                latency_ms: 0,
                from_cache: true,
            };
            self.cache.store(pred.clone());
            return Ok(pred);
        }

        // 2. Zero-latency speculative prefix reuse when the user keeps typing matching chars.
        if self.config.enable_speculative_cache
            && !matches!(trigger, TriggerKind::Explicit)
            && let Some(doc) = self.workspace.document(uri)
            && let Some(hit) = self.cache.try_speculative_hit(&doc.uri, &doc.lines, cursor, doc.version)
        {
            return Ok(hit);
        }

        // 3. Full prediction pipeline.
        let Some(ctx) = self.build_context(uri, cursor, trigger) else {
            return Ok(self.keep_prediction(doc_version, 0));
        };

        let format = self.backend.prompt_format();
        let prompt = compile_prompt(&ctx, format);
        let started = Instant::now();
        let completion = self.backend.complete(&prompt)?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let action = parse_completion(&ctx, format, &completion.text);
        let id = self.alloc_id();
        let confidence = self.calibrator.score_and_track(&id, &ctx, &action);

        let gated_action = if self.config.enable_calibration_gate && !self.calibrator.should_show(confidence, trigger) {
            PredictionAction::Keep
        } else {
            action
        };

        let prediction = Prediction {
            id,
            action: gated_action,
            confidence,
            backend: completion.backend_name,
            document_version: ctx.document_version,
            latency_ms: completion.latency_ms.max(elapsed_ms),
            from_cache: false,
        };

        if !matches!(prediction.action, PredictionAction::Keep) {
            self.cache.store(prediction.clone());
        } else {
            self.cache.clear();
        }
        Ok(prediction)
    }

    pub fn status(&self) -> EngineStatus {
        EngineStatus {
            active_backend: self.backend.name().to_owned(),
            open_documents: self.workspace.document_count(),
            history_hunks: self.history.recent_hunks(self.config.history.max_history).len(),
            accepted_count: self.calibrator.accepted_count,
            rejected_count: self.calibrator.rejected_count,
            accept_rate: self.calibrator.accept_rate(),
            confidence_threshold: self.calibrator.threshold,
        }
    }

    pub fn history(&self) -> &EditHistory {
        &self.history
    }

    fn alloc_id(&mut self) -> String {
        let id = format!("ptr-{}", self.next_prediction_id);
        self.next_prediction_id += 1;
        id
    }

    fn keep_prediction(&mut self, version: u64, latency_ms: u64) -> Prediction {
        Prediction {
            id: self.alloc_id(),
            action: PredictionAction::Keep,
            confidence: 0.0,
            backend: self.backend.name().to_owned(),
            document_version: version,
            latency_ms,
            from_cache: false,
        }
    }
}
