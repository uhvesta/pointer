//! Top-level `PointerEngine` orchestrating workspace state, incremental edit history,
//! on-disk workspace indexing, passive viewport memory, speculative caching & prefetching,
//! partial acceptance, backend dispatch, trajectory recording, and online calibration.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::calibration::OnlineCalibrator;
use crate::context::{ContextConfig, PredictionContext, WorkspaceContext};
use crate::history::{EditHistory, EditHistoryConfig};
use crate::prompt::{compile_prompt, parse_completion};
use crate::speculative::{PartialAcceptGranularity, SpeculativeCache, split_partial_accept};
use crate::types::{
    BackendCompletion, CompiledPrompt, Diagnostic, DocumentUri, FeedbackOutcome, Position,
    Prediction, PredictionAction, PromptFormat, TextEdit, TriggerKind,
};

/// Pluggable backend interface implemented by any LLM provider (OpenAI-compatible, Ollama,
/// GitHub Copilot SDK, Anthropic Claude, Google Gemini, arbitrary external command, etc.).
pub trait PredictionBackend: Send + Sync {
    /// Human-readable backend identifier (e.g. `"copilot-sdk"`, `"gemini-2.5-flash"`, `"ollama:qwen2.5-coder:7b"`).
    fn name(&self) -> &str;

    /// Preferred prompt format for this backend.
    fn prompt_format(&self) -> PromptFormat;

    /// Execute a completion request against the backend.
    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion>;
}

/// Engine-level configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineConfig {
    pub context: ContextConfig,
    pub history_max_hunks: usize,
    pub enable_speculative_cache: bool,
    pub enable_calibration_gate: bool,
    pub enable_prefetch: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            context: ContextConfig::default(),
            history_max_hunks: 6,
            enable_speculative_cache: true,
            enable_calibration_gate: true,
            enable_prefetch: true,
        }
    }
}

/// Runtime-tunable hyperparameters exposed to editors & `pointer/configure`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TuningPatch {
    pub confidence_threshold: Option<f32>,
    pub learning_rate: Option<f32>,
    pub editable_lines_above: Option<usize>,
    pub editable_lines_below: Option<usize>,
    pub history_hunks: Option<usize>,
    pub scope_aware_window: Option<bool>,
    pub enable_speculative_cache: Option<bool>,
    pub enable_calibration_gate: Option<bool>,
    pub enable_prefetch: Option<bool>,
}

/// A captured interaction record for SFT / DPO / DAPO model fine-tuning (`pointer_tune`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrajectoryRecord {
    pub prediction_id: String,
    pub uri: DocumentUri,
    pub language_id: String,
    pub backend: String,
    pub prompt_format: PromptFormat,
    pub system_prompt: String,
    pub user_prompt: String,
    pub editable_before: String,
    pub raw_completion: String,
    pub action: PredictionAction,
    pub outcome: FeedbackOutcome,
    pub latency_ms: u64,
    pub confidence: f32,
}

/// Diagnostic snapshot of engine state for UI status bars / `:PointerStatus`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineStatus {
    pub active_backend: String,
    pub open_documents: usize,
    pub indexed_files: usize,
    pub history_hunks: usize,
    pub accepted_count: u64,
    pub rejected_count: u64,
    pub accept_rate: f32,
    pub confidence_threshold: f32,
    pub learning_rate: f32,
    pub captured_trajectories: usize,
}

struct PendingTrajectory {
    uri: DocumentUri,
    language_id: String,
    backend: String,
    prompt_format: PromptFormat,
    system_prompt: String,
    user_prompt: String,
    editable_before: String,
    raw_completion: String,
    action: PredictionAction,
    latency_ms: u64,
    confidence: f32,
}

/// The main Pointer Next Edit Prediction engine.
pub struct PointerEngine {
    config: EngineConfig,
    workspace: WorkspaceContext,
    history: EditHistory,
    cache: SpeculativeCache,
    calibrator: OnlineCalibrator,
    backend: Arc<dyn PredictionBackend>,
    next_prediction_id: u64,
    request_epoch: u64,
    pending_trajectory: Option<(String, PendingTrajectory)>,
    trajectories: Vec<TrajectoryRecord>,
}

impl PointerEngine {
    pub fn new(backend: Arc<dyn PredictionBackend>, config: EngineConfig) -> Self {
        let history = EditHistory::new(EditHistoryConfig {
            max_history: config.history_max_hunks,
            ..EditHistoryConfig::default()
        });
        Self {
            config,
            workspace: WorkspaceContext::default(),
            history,
            cache: SpeculativeCache::default(),
            calibrator: OnlineCalibrator::default(),
            backend,
            next_prediction_id: 1,
            request_epoch: 0,
            pending_trajectory: None,
            trajectories: Vec::new(),
        }
    }

    pub fn index_workspace(&mut self, root: &Path) {
        self.workspace.index_workspace(root);
    }

    pub fn set_backend(&mut self, backend: Arc<dyn PredictionBackend>) {
        self.backend = backend;
        self.cache.clear();
        self.cache.clear_prefetched();
    }

    pub fn backend(&self) -> &Arc<dyn PredictionBackend> {
        &self.backend
    }

    /// Apply live hyperparameter tuning without restarting the engine.
    pub fn apply_tuning(&mut self, patch: TuningPatch) {
        if let Some(t) = patch.confidence_threshold {
            self.calibrator.threshold = t.clamp(0.0, 1.0);
        }
        if let Some(lr) = patch.learning_rate {
            self.calibrator.learning_rate = lr.clamp(0.001, 1.0);
        }
        if let Some(v) = patch.editable_lines_above {
            self.config.context.editable_lines_above = v.clamp(2, 80);
        }
        if let Some(v) = patch.editable_lines_below {
            self.config.context.editable_lines_below = v.clamp(2, 80);
        }
        if let Some(v) = patch.history_hunks {
            self.config.context.history_hunks = v.clamp(1, 20);
        }
        if let Some(v) = patch.scope_aware_window {
            self.config.context.scope_aware_window = v;
        }
        if let Some(v) = patch.enable_speculative_cache {
            self.config.enable_speculative_cache = v;
        }
        if let Some(v) = patch.enable_calibration_gate {
            self.config.enable_calibration_gate = v;
        }
        if let Some(v) = patch.enable_prefetch {
            self.config.enable_prefetch = v;
        }
    }

    pub fn save_calibrator(&self, path: &Path) -> Result<()> {
        self.calibrator.save_to_path(path)
    }

    pub fn load_calibrator(&mut self, path: &Path) -> Result<()> {
        self.calibrator = OnlineCalibrator::load_from_path(path)?;
        Ok(())
    }

    pub fn reset_calibrator(&mut self) {
        self.calibrator.reset();
    }

    pub fn request_epoch(&self) -> u64 {
        self.request_epoch
    }

    pub fn did_open(&mut self, uri: DocumentUri, language_id: String, text: &str, version: u64) {
        self.request_epoch += 1;
        self.workspace.open_document(uri, language_id, text, version);
    }

    pub fn did_change(&mut self, uri: &str, text: &str, version: u64) {
        self.request_epoch += 1;
        self.workspace.update_document(uri, text, version, &mut self.history);
    }

    pub fn did_close(&mut self, uri: &str) {
        self.workspace.close_document(uri);
    }

    pub fn did_move_cursor(&mut self, uri: &str, cursor: Position) {
        self.workspace.update_cursor(uri, cursor);
    }

    pub fn did_view(&mut self, uri: &str, start_line: usize, end_line: usize) {
        self.workspace.record_viewport(uri, start_line, end_line);
    }

    pub fn did_update_diagnostics(&mut self, uri: &str, diagnostics: Vec<Diagnostic>) {
        self.workspace.update_diagnostics(uri, diagnostics);
    }

    pub fn build_context(&self, uri: &str, cursor: Position, trigger: TriggerKind) -> Option<PredictionContext> {
        self.workspace
            .build_context(uri, cursor, trigger, &self.history, &self.config.context)
    }

    /// Accept the next word or next line of the currently active inline prediction.
    /// Returns `(edit_to_apply, optional_remaining_prediction)` so editors can update
    /// both buffer and ghost text atomically.
    pub fn partial_accept(
        &mut self,
        prediction_id: &str,
        granularity: PartialAcceptGranularity,
    ) -> Option<(TextEdit, Option<Prediction>)> {
        let active = self.cache.active()?.clone();
        if active.id != prediction_id {
            return None;
        }
        let PredictionAction::Edit { uri, edits, next_jump } = active.action else {
            return None;
        };
        let first = edits.first()?;
        let (accepted, remaining) = split_partial_accept(first, granularity)?;

        self.calibrator.record_feedback(prediction_id, FeedbackOutcome::PartialAccepted);

        let next_pred = match remaining {
            Some(rem_edit) => {
                let mut updated_edits = vec![rem_edit];
                updated_edits.extend(edits.into_iter().skip(1));
                let pred = Prediction {
                    id: active.id,
                    action: PredictionAction::Edit {
                        uri,
                        edits: updated_edits,
                        next_jump,
                    },
                    confidence: active.confidence,
                    backend: active.backend,
                    document_version: active.document_version,
                    latency_ms: 0,
                    from_cache: true,
                };
                self.cache.store(pred.clone());
                Some(pred)
            }
            None => {
                self.cache.clear();
                self.cache.set_pending_jump(next_jump);
                None
            }
        };

        Some((accepted, next_pred))
    }

    /// Record user feedback on a prediction, emit a `TrajectoryRecord` for fine-tuning,
    /// and advance Tab-Tab-Tab chain state if accepted.
    pub fn record_feedback(&mut self, prediction_id: &str, outcome: FeedbackOutcome) {
        self.calibrator.record_feedback(prediction_id, outcome);

        if let Some((pid, pending)) = self.pending_trajectory.take() {
            if pid == prediction_id {
                self.trajectories.push(TrajectoryRecord {
                    prediction_id: pid,
                    uri: pending.uri,
                    language_id: pending.language_id,
                    backend: pending.backend,
                    prompt_format: pending.prompt_format,
                    system_prompt: pending.system_prompt,
                    user_prompt: pending.user_prompt,
                    editable_before: pending.editable_before,
                    raw_completion: pending.raw_completion,
                    action: pending.action,
                    outcome,
                    latency_ms: pending.latency_ms,
                    confidence: pending.confidence,
                });
                if self.trajectories.len() > 2_000 {
                    self.trajectories.remove(0);
                }
            }
        }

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

    /// Speculatively prefetch the edit for the active prediction's `next_jump` target
    /// so that pressing `Tab` to jump immediately displays the target edit at 0 ms!
    pub fn prefetch_next_jump(&mut self) -> Result<bool> {
        if !self.config.enable_prefetch {
            return Ok(false);
        }
        let target = self.cache.active().and_then(|p| match &p.action {
            PredictionAction::Edit { next_jump, .. } => next_jump.clone(),
            PredictionAction::Jump { target } => Some(target.clone()),
            PredictionAction::Keep => None,
        });
        let Some(target) = target else {
            return Ok(false);
        };
        let Some(ctx) = self.build_context(&target.uri, target.position, TriggerKind::Automatic) else {
            return Ok(false);
        };
        let format = self.backend.prompt_format();
        let prompt = compile_prompt(&ctx, format);
        let completion = self.backend.complete(&prompt)?;
        let action = parse_completion(&ctx, format, &completion.text);
        if matches!(action, PredictionAction::Keep) {
            return Ok(false);
        }
        let id = self.alloc_id();
        let confidence = self.calibrator.score_and_track(&id, &ctx, &action);
        let pred = Prediction {
            id,
            action,
            confidence,
            backend: completion.backend_name,
            document_version: ctx.document_version,
            latency_ms: 0,
            from_cache: true,
        };
        self.cache.store_prefetched(target.uri, target.position.line, pred);
        Ok(true)
    }

    /// Predict the next edit or cursor jump at `(uri, cursor)`.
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

        // 2. Zero-latency prefetched edit hit (after jumping to a predicted target).
        if self.config.enable_prefetch
            && !matches!(trigger, TriggerKind::Explicit)
            && let Some(prefetched) = self.cache.take_prefetched(uri, cursor.line)
        {
            self.cache.store(prefetched.clone());
            return Ok(prefetched);
        }

        // 3. Zero-latency speculative prefix reuse when the user keeps typing matching chars.
        if self.config.enable_speculative_cache
            && !matches!(trigger, TriggerKind::Explicit)
            && let Some(doc) = self.workspace.document(uri)
            && let Some(hit) = self.cache.try_speculative_hit(&doc.uri, &doc.lines, cursor, doc.version)
        {
            return Ok(hit);
        }

        // 4. Full prediction pipeline.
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

        let latency_ms = completion.latency_ms.max(elapsed_ms);
        let prediction = Prediction {
            id: id.clone(),
            action: gated_action.clone(),
            confidence,
            backend: completion.backend_name.clone(),
            document_version: ctx.document_version,
            latency_ms,
            from_cache: false,
        };

        if !matches!(prediction.action, PredictionAction::Keep) {
            self.pending_trajectory = Some((
                id,
                PendingTrajectory {
                    uri: ctx.uri,
                    language_id: ctx.language_id,
                    backend: completion.backend_name,
                    prompt_format: format,
                    system_prompt: prompt.system,
                    user_prompt: prompt.prompt,
                    editable_before: ctx.editable_lines.join("\n"),
                    raw_completion: completion.text,
                    action: gated_action,
                    latency_ms,
                    confidence,
                },
            ));
            self.cache.store(prediction.clone());
        } else {
            self.cache.clear();
        }
        Ok(prediction)
    }

    /// Return captured trajectories for fine-tuning export.
    pub fn trajectories(&self) -> &[TrajectoryRecord] {
        &self.trajectories
    }

    pub fn status(&self) -> EngineStatus {
        EngineStatus {
            active_backend: self.backend.name().to_owned(),
            open_documents: self.workspace.document_count(),
            indexed_files: self.workspace.indexed_file_count(),
            history_hunks: self.history.recent_hunks(self.config.history_max_hunks).len(),
            accepted_count: self.calibrator.accepted_count,
            rejected_count: self.calibrator.rejected_count,
            accept_rate: self.calibrator.accept_rate(),
            confidence_threshold: self.calibrator.threshold,
            learning_rate: self.calibrator.learning_rate,
            captured_trajectories: self.trajectories.len(),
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
