//! Top-level `PointerEngine` orchestrating workspace state, incremental edit history,
//! on-disk workspace indexing, passive viewport memory, speculative caching & prefetching,
//! partial acceptance, backend dispatch, trajectory recording, and online calibration.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::calibration::OnlineCalibrator;
use crate::context::{ContextConfig, PredictionContext, WorkspaceContext};
use crate::history::{EditHistory, EditHistoryConfig};
use crate::prompt::{compile_prompt, parse_reply};
use crate::rebase::{Remaining, carry_over};
use crate::speculative::{Made, PartialAcceptGranularity, SpeculativeCache, split_partial_accept};
use crate::types::{
    BackendCompletion, CompiledPrompt, Diagnostic, DocumentUri, FeedbackOutcome, JumpTarget,
    Position, Prediction, PredictionAction, PromptFormat, TextEdit, TriggerKind,
};

/// Pluggable backend interface implemented by any LLM provider (OpenAI-compatible, Ollama,
/// GitHub Copilot SDK, Anthropic Claude, Google Gemini, arbitrary external command, etc.).
pub trait PredictionBackend: Send + Sync {
    /// Human-readable backend identifier (e.g. `"copilot-sdk"`, `"gemini-2.5-flash"`, `"ollama:qwen2.5-coder:7b"`).
    fn name(&self) -> &str;

    /// Preferred prompt format for this backend.
    fn prompt_format(&self) -> PromptFormat;

    /// Every format this backend may want a prompt in. More than one only for backends that pass
    /// the request on to others.
    fn formats(&self) -> Vec<PromptFormat> {
        vec![self.prompt_format()]
    }

    /// Execute a completion request against the backend.
    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion>;

    /// Execute a completion request cooperatively honoring `cancel` (streaming backends abort immediately).
    fn complete_cancellable(
        &self,
        prompt: &CompiledPrompt,
        cancel: &AtomicBool,
    ) -> Result<BackendCompletion> {
        if cancel.load(Ordering::SeqCst) {
            anyhow::bail!("prediction cancelled");
        }
        self.complete(prompt)
    }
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

/// Per-backend runtime telemetry snapshot.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BackendTelemetry {
    pub requests: u64,
    pub cache_hits: u64,
    pub total_latency_ms: u64,
    pub avg_latency_ms: u64,
}

/// Full engine telemetry snapshot returned by `pointer/telemetry` / `:PointerStats`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EngineTelemetry {
    pub active_backend: String,
    pub total_predictions: u64,
    pub speculative_cache_hits: u64,
    pub prefetch_hits: u64,
    pub cancelled_requests: u64,
    pub accepted_count: u64,
    pub rejected_count: u64,
    pub accept_rate: f32,
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub consecutive_rejections: u32,
    pub per_backend: BTreeMap<String, BackendTelemetry>,
    pub language_biases: BTreeMap<String, f32>,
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
    /// Shown predictions still waiting for the user's verdict, newest last.
    /// The line and text version where the user last dismissed a suggestion.
    dismissed_at: Option<(DocumentUri, u64, usize)>,
    pending_trajectories: VecDeque<(String, PendingTrajectory)>,
    trajectories: Vec<TrajectoryRecord>,
    total_predictions: u64,
    speculative_cache_hits: u64,
    prefetch_hits: u64,
    cancelled_requests: u64,
    recent_latencies: VecDeque<u64>,
    per_backend: BTreeMap<String, BackendTelemetry>,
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
            dismissed_at: None,
            pending_trajectories: VecDeque::new(),
            trajectories: Vec::new(),
            total_predictions: 0,
            speculative_cache_hits: 0,
            prefetch_hits: 0,
            cancelled_requests: 0,
            recent_latencies: VecDeque::with_capacity(128),
            per_backend: BTreeMap::new(),
        }
    }

    pub fn index_workspace(&mut self, root: &Path) {
        self.workspace.index_workspace(root);
    }

    pub fn did_save(&mut self, uri: &str) {
        self.workspace.did_save(uri);
    }

    pub fn set_git_diff_context(&mut self, diff: Option<String>) {
        self.workspace.set_git_diff_context(diff);
    }

    /// Note that `id` was never shown, so no feedback on it will come. It stays in the cache.
    pub fn withdraw(&mut self, id: &str) {
        self.cache.hide(id);
        self.pending_trajectories.retain(|(pending, _)| pending != id);
    }

    pub fn record_cancelled(&mut self) {
        self.cancelled_requests += 1;
    }

    pub fn set_backend(&mut self, backend: Arc<dyn PredictionBackend>) {
        self.backend = backend;
        self.cache.clear();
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

    pub fn did_yank(&mut self, uri: &str, text: &str) {
        self.workspace.record_yank(uri, text);
    }

    pub fn did_update_diagnostics(&mut self, uri: &str, diagnostics: Vec<Diagnostic>) {
        self.workspace.update_diagnostics(uri, diagnostics);
    }

    pub fn enable_prefetch(&self) -> bool {
        self.config.enable_prefetch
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
        let mut shown = self.cache.shown().filter(|p| p.id == prediction_id)?.clone();
        let PredictionAction::Edit { uri, edits, next_jump } = &mut shown.action else {
            return None;
        };
        let first = edits.first()?;
        let replaced = self.workspace.document(uri).map_or_else(String::new, |doc| doc.text_in(first.range));
        let (accepted, remaining) = split_partial_accept(first, granularity, &replaced)?;
        self.calibrator.record_feedback(prediction_id, FeedbackOutcome::PartialAccepted);

        let left = if let Some(rest) = remaining {
            edits[0] = rest;
            shown.latency_ms = 0;
            shown.from_cache = true;
            Some(shown)
        } else {
            let next_jump = next_jump.take();
            self.cache.set_pending_jump(next_jump);
            None
        };
        self.cache.set_shown(left.clone());
        Some((accepted, left))
    }

    /// Record user feedback on a prediction, emit a `TrajectoryRecord` for fine-tuning,
    /// and advance Tab-Tab-Tab chain state if accepted.
    pub fn record_feedback(&mut self, prediction_id: &str, outcome: FeedbackOutcome) {
        self.calibrator.record_feedback(prediction_id, outcome);

        let waiting = self.pending_trajectories.iter().position(|(id, _)| id == prediction_id);
        let asked_in = waiting.map(|i| self.pending_trajectories[i].1.uri.clone());
        if outcome != FeedbackOutcome::PartialAccepted
            && let Some((pid, pending)) = waiting.and_then(|i| self.pending_trajectories.remove(i))
        {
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

        match outcome {
            FeedbackOutcome::Accepted => {
                let next_jump = self.cache.shown().and_then(|p| match &p.action {
                    PredictionAction::Edit { next_jump, .. } if p.id == prediction_id => next_jump.clone(),
                    _ => None,
                });
                self.cache.hide(prediction_id);
                self.cache.forget(prediction_id);
                self.cache.set_pending_jump(next_jump);
            }
            FeedbackOutcome::Rejected => {
                self.dismissed_at = asked_in.and_then(|uri| self.place(&uri));
                self.cache.reject(prediction_id);
                self.cache.set_pending_jump(None);
            }
            // The user kept typing. The prediction may fit again after a backspace.
            FeedbackOutcome::Ignored => self.cache.hide(prediction_id),
            FeedbackOutcome::PartialAccepted => {}
        }
    }

    /// Where the cursor is in `uri`, and in which version of the text.
    fn place(&self, uri: &str) -> Option<(DocumentUri, u64, usize)> {
        let document = self.workspace.document(uri)?;
        Some((uri.to_owned(), document.version, document.cursor.line))
    }

    /// Prepare a background prefetch for the active prediction's `next_jump` target
    /// so the backend call can execute **without holding the engine mutex**.
    pub fn prepare_prefetch(&self) -> Option<(JumpTarget, PreparedPrediction)> {
        if !self.config.enable_prefetch {
            return None;
        }
        let target = self.cache.shown().and_then(|p| match &p.action {
            PredictionAction::Edit { next_jump, .. } => next_jump.clone(),
            PredictionAction::Jump { target } => Some(target.clone()),
            PredictionAction::Keep => None,
        })?;
        let ctx = self.build_context(&target.uri, target.position, TriggerKind::Automatic)?;
        let (format, prompt) = self.compile(&ctx);
        let prepared = PreparedPrediction {
            ctx,
            format,
            prompt,
            backend: Arc::clone(&self.backend),
        };
        Some((target, prepared))
    }

    /// Commit the result of a lock-free prefetch into the speculative prefetch cache.
    pub fn finalize_prefetch(
        &mut self,
        target: JumpTarget,
        prepared: PreparedPrediction,
        completion: BackendCompletion,
    ) -> bool {
        let action = prepared.parse(&completion);
        if matches!(action, PredictionAction::Keep) {
            return false;
        }
        let id = self.alloc_id();
        let confidence = self.calibrator.score_and_track(&id, &prepared.ctx, &action);
        let pred = Prediction {
            id,
            action,
            confidence,
            backend: completion.backend_name,
            document_version: prepared.ctx.document_version,
            latency_ms: 0,
            from_cache: true,
        };
        let PredictionContext { document, cursor, .. } = prepared.ctx;
        self.cache.store_prefetched(&target, Made { prediction: pred, document, cursor });
        true
    }

    /// Speculatively prefetch the edit for the active prediction's `next_jump` target
    /// so that pressing `Tab` to jump immediately displays the target edit at 0 ms!
    pub fn prefetch_next_jump(&mut self) -> Result<bool> {
        let Some((target, prepared)) = self.prepare_prefetch() else {
            return Ok(false);
        };
        let (completion, _) = prepared.execute()?;
        Ok(self.finalize_prefetch(target, prepared, completion))
    }

    /// Stage 1 (lock-held, <0.2ms): check pending Tab-Tab-Tab jump, prefetch cache,
    /// and zero-latency speculative forward-stability cache.
    pub fn try_fast_predict(&mut self, uri: &str, cursor: Position, trigger: TriggerKind) -> Option<Prediction> {
        self.total_predictions += 1;
        let doc_version = self.workspace.document(uri).map_or(0, |d| d.version);

        // After a dismissal, stay quiet on that line until something changes.
        if trigger == TriggerKind::Automatic
            && self.dismissed_at.as_ref() == Some(&(uri.to_owned(), doc_version, cursor.line))
        {
            return Some(self.keep_prediction(doc_version, 0));
        }

        // 1. Tab-Tab-Tab chained jump immediately after accepting an edit.
        if matches!(trigger, TriggerKind::AfterAccept)
            && let Some(target) = self.cache.take_pending_jump()
        {
            self.prefetch_hits += 1;
            let backend_name = self.backend.name().to_owned();
            let entry = self.per_backend.entry(backend_name.clone()).or_default();
            entry.cache_hits += 1;
            let id = self.alloc_id();
            let pred = Prediction {
                id,
                action: PredictionAction::Jump { target },
                confidence: 0.9,
                backend: backend_name,
                document_version: doc_version,
                latency_ms: 0,
                from_cache: true,
            };
            self.cache.set_shown(Some(pred.clone()));
            return Some(pred);
        }

        if matches!(trigger, TriggerKind::Explicit) {
            return None;
        }
        let document = self.workspace.document(uri);

        // 2. Zero-latency prefetched edit hit (after jumping to a predicted target).
        if self.config.enable_prefetch
            && let Some(prefetched) =
                self.cache.take_prefetched(uri, document.map(|d| d.lines.as_slice()), cursor, doc_version)
        {
            self.prefetch_hits += 1;
            self.per_backend.entry(prefetched.backend.clone()).or_default().cache_hits += 1;
            self.cache.set_shown(Some(prefetched.clone()));
            return Some(prefetched);
        }

        // 3. A remembered prediction that agrees with what the user has typed since.
        if self.config.enable_speculative_cache
            && let Some(doc) = document
            && let Some(hit) = self.cache.recall(uri, &doc.lines, cursor, doc_version)
        {
            self.speculative_cache_hits += 1;
            self.per_backend.entry(hit.backend.clone()).or_default().cache_hits += 1;
            self.cache.set_shown(Some(hit.clone()));
            return Some(hit);
        }

        None
    }

    fn compile(&self, ctx: &PredictionContext) -> (PromptFormat, CompiledPrompt) {
        let format = self.backend.prompt_format();
        let mut prompt = compile_prompt(ctx, format);
        for other in self.backend.formats() {
            if other != format && prompt.alternates.iter().all(|p| p.format != other) {
                prompt.alternates.push(compile_prompt(ctx, other));
            }
        }
        (format, prompt)
    }

    /// Stage 2 (lock-held, <0.5ms): snapshot context and compile prompt so the backend
    /// HTTP/SDK call can run completely **without holding any mutex**.
    pub fn prepare_prediction(&self, uri: &str, cursor: Position, trigger: TriggerKind) -> Option<PreparedPrediction> {
        let ctx = self.build_context(uri, cursor, trigger)?;
        let (format, prompt) = self.compile(&ctx);
        Some(PreparedPrediction {
            ctx,
            format,
            prompt,
            backend: Arc::clone(&self.backend),
        })
    }

    /// Stage 3 (lock-held, <0.2ms): parse completion, apply **post-hoc in-flight rebasing**
    /// if the user kept typing while the LLM request was in flight, calibrate confidence,
    /// record pending trajectory, and update the speculative cache.
    pub fn finalize_prediction(
        &mut self,
        prepared: PreparedPrediction,
        completion: BackendCompletion,
        elapsed_ms: u64,
    ) -> Prediction {
        let latency_ms = completion.latency_ms.max(elapsed_ms);
        if self.recent_latencies.len() >= 128 {
            self.recent_latencies.pop_front();
        }
        self.recent_latencies.push_back(latency_ms);
        {
            let bstat = self.per_backend.entry(completion.backend_name.clone()).or_default();
            bstat.requests += 1;
            bstat.total_latency_ms += latency_ms;
            bstat.avg_latency_ms = bstat.total_latency_ms / bstat.requests;
        }

        let mut action = prepared.parse(&completion);

        // Validate / clamp jump targets against known workspace files when workspace is populated.
        let has_multi_file_view =
            self.workspace.indexed_file_count() > 0 || self.workspace.document_count() > 1;
        action = match action {
            PredictionAction::Jump { mut target } => {
                if has_multi_file_view && target.uri != prepared.ctx.uri && !self.workspace.has_file(&target.uri) {
                    PredictionAction::Keep
                } else {
                    if let Some(lines) = self.workspace.file_line_count(&target.uri) {
                        target.position.line = target.position.line.min(lines.saturating_sub(1));
                    }
                    PredictionAction::Jump { target }
                }
            }
            PredictionAction::Edit { uri, edits, next_jump } => {
                let valid_jump = next_jump.and_then(|mut target| {
                    if has_multi_file_view && target.uri != prepared.ctx.uri && !self.workspace.has_file(&target.uri) {
                        None
                    } else {
                        if let Some(lines) = self.workspace.file_line_count(&target.uri) {
                            target.position.line = target.position.line.min(lines.saturating_sub(1));
                        }
                        Some(target)
                    }
                });
                PredictionAction::Edit { uri, edits, next_jump: valid_jump }
            }
            PredictionAction::Keep => PredictionAction::Keep,
        };

        let version = self.workspace.document(&prepared.ctx.uri).map_or(0, |d| d.version);
        let is_unwanted = prepared.ctx.trigger != TriggerKind::Explicit && self.cache.was_rejected(&action);
        if matches!(action, PredictionAction::Keep) || is_unwanted {
            return Prediction { backend: completion.backend_name, ..self.keep_prediction(version, latency_ms) };
        }

        let id = self.alloc_id();
        let confidence = self.calibrator.score_and_track_with_backend(
            &id,
            &prepared.ctx,
            &action,
            &completion.backend_name,
        );
        if self.config.enable_calibration_gate
            && !self.calibrator.should_show(confidence, prepared.ctx.trigger)
        {
            self.calibrator.record_held_back();
            return Prediction { backend: completion.backend_name, ..self.keep_prediction(version, latency_ms) };
        }

        let mut prediction = Prediction {
            id: id.clone(),
            action: action.clone(),
            confidence,
            backend: completion.backend_name.clone(),
            document_version: prepared.ctx.document_version,
            latency_ms,
            from_cache: false,
        };
        self.cache.remember(Made {
            prediction: prediction.clone(),
            document: Arc::clone(&prepared.ctx.document),
            cursor: prepared.ctx.cursor,
        });

        // The user may have kept typing while the model was working.
        if let Some(doc) = self.workspace.document(&prepared.ctx.uri)
            && doc.version != prepared.ctx.document_version
        {
            prediction.document_version = doc.version;
            if let PredictionAction::Edit { edits, next_jump, .. } = &mut prediction.action {
                match carry_over(&prepared.ctx.document, edits, &doc.lines, doc.cursor) {
                    Remaining::Edits(rest) => *edits = rest,
                    Remaining::Done if next_jump.is_some() => {
                        let target = next_jump.take().expect("checked above");
                        prediction.action = PredictionAction::Jump { target };
                    }
                    Remaining::Done | Remaining::Stale => {
                        return Prediction { backend: completion.backend_name, ..self.keep_prediction(version, latency_ms) };
                    }
                }
            }
        }

        let format = completion.format.unwrap_or(prepared.format);
        let prompt = prepared.prompt.in_format(format);
        self.pending_trajectories.push_back((
            id,
            PendingTrajectory {
                uri: prepared.ctx.uri,
                language_id: prepared.ctx.language_id,
                backend: completion.backend_name,
                prompt_format: format,
                system_prompt: prompt.system.clone(),
                user_prompt: prompt.prompt.clone(),
                editable_before: prepared.ctx.editable_lines.join("\n"),
                raw_completion: completion.text,
                action,
                latency_ms,
                confidence,
            },
        ));
        if self.pending_trajectories.len() > 16 {
            self.pending_trajectories.pop_front();
        }
        self.cache.set_shown(Some(prediction.clone()));
        prediction
    }

    /// Predict the next edit or cursor jump at `(uri, cursor)` synchronously.
    pub fn predict(&mut self, uri: &str, cursor: Position, trigger: TriggerKind) -> Result<Prediction> {
        if let Some(hit) = self.try_fast_predict(uri, cursor, trigger) {
            return Ok(hit);
        }
        let doc_version = self.workspace.document(uri).map_or(0, |d| d.version);
        let Some(prepared) = self.prepare_prediction(uri, cursor, trigger) else {
            return Ok(self.keep_prediction(doc_version, 0));
        };
        let (completion, elapsed_ms) = prepared.execute_cancellable(&AtomicBool::new(false))?;
        Ok(self.finalize_prediction(prepared, completion, elapsed_ms))
    }

    /// Return a `Keep` prediction for the given document version.
    pub fn keep_prediction(&mut self, version: u64, latency_ms: u64) -> Prediction {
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

    /// Return captured trajectories for fine-tuning export.
    pub fn trajectories(&self) -> &[TrajectoryRecord] {
        &self.trajectories
    }

    /// Return rich latency, cache-hit, cancellation, and per-backend telemetry.
    pub fn telemetry(&self) -> EngineTelemetry {
        let mut sorted: Vec<u64> = self.recent_latencies.iter().copied().collect();
        sorted.sort_unstable();
        let p50 = sorted.get(sorted.len() / 2).copied().unwrap_or(0);
        let p95 = sorted.get((sorted.len() * 95) / 100).copied().unwrap_or(p50);
        let language_biases: BTreeMap<String, f32> = self
            .calibrator
            .language_biases
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        EngineTelemetry {
            active_backend: self.backend.name().to_owned(),
            total_predictions: self.total_predictions,
            speculative_cache_hits: self.speculative_cache_hits,
            prefetch_hits: self.prefetch_hits,
            cancelled_requests: self.cancelled_requests,
            accepted_count: self.calibrator.accepted_count,
            rejected_count: self.calibrator.rejected_count,
            accept_rate: self.calibrator.accept_rate(),
            p50_latency_ms: p50,
            p95_latency_ms: p95,
            consecutive_rejections: self.calibrator.consecutive_rejections,
            per_backend: self.per_backend.clone(),
            language_biases,
        }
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
}

/// Self-contained snapshot of a prediction request that can execute against a backend
/// **without holding any mutex or borrow on `PointerEngine`**.
pub struct PreparedPrediction {
    pub ctx: PredictionContext,
    pub format: PromptFormat,
    pub prompt: CompiledPrompt,
    pub backend: Arc<dyn PredictionBackend>,
}

impl PreparedPrediction {
    /// Execute the backend call and return `(completion, elapsed_ms)`.
    pub fn execute(&self) -> Result<(BackendCompletion, u64)> {
        let started = Instant::now();
        let completion = self.backend.complete(&self.prompt)?;
        Ok((completion, started.elapsed().as_millis() as u64))
    }

    /// Execute cooperatively honoring `cancel` (aborts SSE streams immediately).
    pub fn execute_cancellable(&self, cancel: &AtomicBool) -> Result<(BackendCompletion, u64)> {
        let started = Instant::now();
        let completion = self.backend.complete_cancellable(&self.prompt, cancel)?;
        Ok((completion, started.elapsed().as_millis() as u64))
    }

    fn parse(&self, completion: &BackendCompletion) -> PredictionAction {
        let format = completion.format.unwrap_or(self.format);
        parse_reply(&self.ctx, format, &completion.text, completion.truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers every request with the same text.
    struct Canned(&'static str);

    impl PredictionBackend for Canned {
        fn name(&self) -> &str {
            "canned"
        }
        fn prompt_format(&self) -> PromptFormat {
            PromptFormat::EditSpan
        }
        fn complete(&self, _: &CompiledPrompt) -> Result<BackendCompletion> {
            Ok(BackendCompletion::new(self.0, "canned", 300))
        }
    }

    const TOTAL: &str = "<|marker_1|>\nlet total = compute(items);\n<|marker_2|>";

    fn engine(reply: &'static str, text: &str) -> PointerEngine {
        let mut engine = PointerEngine::new(Arc::new(Canned(reply)), EngineConfig::default());
        engine.did_open("a.rs".into(), "rust".into(), text, 1);
        engine
    }

    fn type_text(engine: &mut PointerEngine, text: &str, version: u64) -> Position {
        let cursor = Position::new(0, text.chars().count());
        engine.did_change("a.rs", text, version);
        engine.did_move_cursor("a.rs", cursor);
        cursor
    }

    fn inserted(prediction: &Prediction) -> Option<&str> {
        match &prediction.action {
            PredictionAction::Edit { edits, .. } => Some(&edits[0].new_text),
            _ => None,
        }
    }

    #[test]
    fn a_reply_that_arrives_late_is_fitted_to_what_was_typed_meanwhile() {
        let mut engine = engine(TOTAL, "let total = c");
        let prepared = engine.prepare_prediction("a.rs", Position::new(0, 13), TriggerKind::Automatic).unwrap();
        type_text(&mut engine, "let total = comp", 2);
        let (completion, elapsed) = prepared.execute().unwrap();
        let prediction = engine.finalize_prediction(prepared, completion, elapsed);
        assert_eq!(inserted(&prediction), Some("ute(items);"));
        assert_eq!(prediction.document_version, 2);
    }

    #[test]
    fn a_reply_the_user_has_typed_past_comes_back_after_a_backspace() {
        let mut engine = engine(TOTAL, "let total = c");
        let prepared = engine.prepare_prediction("a.rs", Position::new(0, 13), TriggerKind::Automatic).unwrap();
        type_text(&mut engine, "let total = cx", 2);
        let (completion, elapsed) = prepared.execute().unwrap();
        let prediction = engine.finalize_prediction(prepared, completion, elapsed);
        assert_eq!(prediction.action, PredictionAction::Keep);

        let cursor = type_text(&mut engine, "let total = c", 3);
        let hit = engine.try_fast_predict("a.rs", cursor, TriggerKind::Automatic).unwrap();
        assert_eq!(inserted(&hit), Some("ompute(items);"));
    }

    #[test]
    fn a_dismissed_suggestion_is_not_offered_again_unless_asked_for() {
        let mut engine = engine(TOTAL, "let total = c");
        let at = Position::new(0, 13);
        let first = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        engine.record_feedback(&first.id, FeedbackOutcome::Rejected);
        let again = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        assert_eq!(again.action, PredictionAction::Keep);
        engine.did_change("a.rs", "let total = c ", 2);
        engine.did_change("a.rs", "let total = c", 3);
        let still = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        assert_eq!(still.action, PredictionAction::Keep, "the same suggestion came back");
        let asked = engine.predict("a.rs", at, TriggerKind::Explicit).unwrap();
        assert_eq!(inserted(&asked), Some("ompute(items);"));
    }

    #[test]
    fn feedback_for_an_older_prediction_keeps_the_newer_one() {
        let mut engine = engine(TOTAL, "let total = c");
        let old = engine.predict("a.rs", Position::new(0, 13), TriggerKind::Explicit).unwrap();
        let new = engine.predict("a.rs", Position::new(0, 13), TriggerKind::Explicit).unwrap();
        engine.record_feedback(&old.id, FeedbackOutcome::Ignored);
        engine.record_feedback(&new.id, FeedbackOutcome::Accepted);
        let outcomes: Vec<_> = engine.trajectories().iter().map(|t| t.outcome).collect();
        assert_eq!(outcomes, [FeedbackOutcome::Ignored, FeedbackOutcome::Accepted]);
    }
}
