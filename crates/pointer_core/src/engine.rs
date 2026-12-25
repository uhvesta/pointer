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
use crate::context::{ContextConfig, PredictionContext, WorkspaceContext, name_from};
use crate::history::{EditHistory, EditHistoryConfig};
use crate::prompt::{compile_prompt, idle_jump, missing_place, parse_reply};
use crate::rebase::{apply_all, carry_position, moved_by, text_between};
use crate::speculative::{
    Made, PartialAcceptGranularity, SpeculativeCache, after_edits, compute_region_edits, end_of_edits, lines_after, restated, split_off_declaration,
    split_off_next_lines, split_off_next_piece, split_partial_accept,
};
use crate::types::{
    BackendCompletion, Cause, CompiledPrompt, Diagnostic, DocumentUri, FeedbackOutcome, JumpTarget,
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
    /// The user took some of it, word by word or line by line.
    partly_accepted: bool,
}

struct TurnedDown {
    uri: DocumentUri,
    /// How the lines would have read.
    code: String,
    line: usize,
    /// How many edits the user had made by then.
    after_edits: u64,
}

/// Forget what was turned down after this many more edits: by then it may be just the thing.
const EDITS_UNTIL_FORGIVEN: u64 = 60;
const REMEMBERED_TURNED_DOWN: usize = 4;

/// A suggestion whose edits have just been made.
struct Taken {
    id: String,
    uri: DocumentUri,
    action: PredictionAction,
    before: Arc<Vec<String>>,
    /// Whether the user accepted it, rather than typing it out themselves.
    is_accepted: bool,
}

/// How many accepted suggestions the user can undo one after the other.
const REMEMBERED_TAKEN: usize = 8;
const REMEMBERED_VISITS: usize = 16;

struct Removed {
    uri: DocumentUri,
    at: Position,
    text: String,
}

/// Someone who removes more lines than this is not turning down a suggestion.
const LONGEST_REMOVAL: usize = 100;

/// Removing less than this is fixing a typo, and the rest of the word is welcome then.
const MIN_REMOVED_CHARS: usize = 3;

impl Removed {
    /// Text taken out in one piece between two versions, joined to what was taken out just before.
    fn between(uri: &str, before: &[String], after: &[String], earlier: Option<Self>) -> Option<Self> {
        // Only the lines that changed, and one on each side: comparing a whole file takes too long to
        // do on every key.
        let same_above = before.iter().zip(after).take_while(|(a, b)| a == b).count();
        let same_below = before[same_above..].iter().rev().zip(after[same_above..].iter().rev());
        let same_below = same_below.take_while(|(a, b)| a == b).count().saturating_sub(1);
        let top = same_above.saturating_sub(1);
        let (old, new) = (&before[top..before.len() - same_below], &after[top..after.len() - same_below]);
        if old.len() > LONGEST_REMOVAL || new.len() > LONGEST_REMOVAL {
            return None;
        }
        let edits = compute_region_edits(top, old, new, true);
        let [TextEdit { range, new_text }] = edits.as_slice() else { return None };
        if !new_text.is_empty() || range.is_empty() {
            return None;
        }
        let text = text_between(before, *range);
        let text = match earlier.filter(|e| e.uri == uri) {
            Some(earlier) if range.end == earlier.at => text + &earlier.text,
            Some(earlier) if range.start == earlier.at => earlier.text + &text,
            _ => text,
        };
        Some(Self { uri: uri.to_owned(), at: range.start, text })
    }

    /// Whether `action` would only put it back.
    fn is_put_back_by(&self, action: &PredictionAction) -> bool {
        let PredictionAction::Edit { uri, edits, .. } = action else { return false };
        *uri == self.uri
            && self.text.trim().chars().count() >= MIN_REMOVED_CHARS
            && edits.iter().any(|e| e.range.start == self.at && e.new_text.starts_with(self.text.trim_end()))
    }
}

/// They said no to writing something that is missing, which means that they are busy with something
/// else. It holds for a while, or until their code needs something more.
struct Quiet {
    /// The number of edits.
    until: u64,
    /// The files that lacked something.
    about: Vec<DocumentUri>,
}

/// Cut `action` down to the first of several steps that the model wrote at once, and return the rest,
/// for the text with that step made.
fn one_step(action: &mut PredictionAction, ctx: &PredictionContext) -> Option<PredictionAction> {
    let PredictionAction::Edit { uri, edits, next_jump } = action else { return None };
    // The rest of this file comes before what others lack.
    next_jump.take_if(|_| has_pieces_left(ctx));
    let next = match &ctx.to_write {
        Some(to_write) if to_write.is_here => {
            if to_write.is_blank {
                return None;
            }
            vec![split_off_next_piece(edits, &[&to_write.names[..], &to_write.later].concat())?]
        }
        // Someone who asks wants to see all of it.
        _ if ctx.trigger == TriggerKind::Explicit || ctx.blank.is_some() => return None,
        _ => split_off_next_lines(edits, &ctx.document, ctx.cursor)?,
    };
    let next_jump = next_jump.take().map(|target| after_edits(uri, edits, target));
    Some(PredictionAction::Edit { uri: uri.clone(), edits: next, next_jump })
}

/// Whether the file still lacks something once what is asked for here has been written.
fn has_pieces_left(ctx: &PredictionContext) -> bool {
    ctx.to_write.as_ref().is_some_and(|to_write| to_write.is_here && !to_write.later.is_empty())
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
    /// The line and text version where the user last dismissed a suggestion.
    dismissed_at: Option<(DocumentUri, u64, usize)>,
    /// What the user turned down lately, newest last.
    turned_down: VecDeque<TurnedDown>,
    /// Text the user has just removed, for as long as they do nothing else.
    removed: Option<Removed>,
    /// Newest last.
    taken: Vec<Taken>,
    /// Set when they don't want to hear about what is missing just now.
    quiet: Option<Quiet>,
    /// Where they went last and what was there, until they change something in that file.
    visited: VecDeque<JumpTarget>,
    /// Offers to write something missing that they turned down.
    declined: Vec<JumpTarget>,
    /// What was on screen when the user asked for something else.
    set_aside: Option<(Prediction, Arc<Vec<String>>)>,
    /// Predictions without a verdict from the user so far, newest last. Some were never on screen,
    /// but any of them may still come out of the cache.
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
            turned_down: VecDeque::new(),
            removed: None,
            taken: Vec::new(),
            quiet: None,
            visited: VecDeque::new(),
            declined: Vec::new(),
            set_aside: None,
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
        self.start_project(root);
        self.workspace.index_workspace(root);
    }

    /// Turn to the project at `root`. The latest edits still count, also those in the one before.
    pub fn start_project(&mut self, root: &Path) {
        let before = self.workspace.root().map(Path::to_path_buf);
        self.history.rename_files(|uri| name_from(uri, before.as_deref(), root));
        self.workspace.start_project(root);
        self.cache.clear();
        (self.dismissed_at, self.removed, self.quiet, self.set_aside) = (None, None, None, None);
        self.turned_down.clear();
        self.taken.clear();
        self.visited.clear();
        self.declined.clear();
    }

    /// The open files and the project's files.
    pub fn workspace_mut(&mut self) -> &mut WorkspaceContext {
        &mut self.workspace
    }

    pub fn workspace(&self) -> &WorkspaceContext {
        &self.workspace
    }

    /// How many edits the user has made.
    pub fn edit_count(&self) -> u64 {
        self.request_epoch
    }

    pub fn record_cancelled(&mut self) {
        self.cancelled_requests += 1;
    }

    pub fn set_backend(&mut self, backend: Arc<dyn PredictionBackend>) {
        self.backend = backend;
        self.cache.clear();
    }

    /// What the user says they are working on. It is part of every prompt, so what was predicted
    /// without it no longer counts.
    pub fn set_goal(&mut self, goal: Option<&str>) {
        let goal = goal.map(str::trim).filter(|goal| !goal.is_empty());
        if goal != self.workspace.goal() {
            self.workspace.set_goal(goal);
            self.cache.clear();
            self.quiet = None;
        }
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
        let before = self.text_of(uri);
        self.workspace.update_document(uri, text, version, &mut self.history);
        let now = self.text_of(uri);
        self.visited.retain(|target| target.uri != uri);
        self.removed = Removed::between(uri, &before, &now, self.removed.take());
        self.notice_undo(uri, &now);
        if let Some(Prediction { id, action, .. }) = self.cache.shown()
            && let PredictionAction::Edit { uri: shown_in, edits, .. } = action
            && shown_in == uri
            && let Some((_, text)) = self.cache.shown_as(id)
            && apply_all(text, edits) == *now
        {
            let (id, action, before) = (id.clone(), action.clone(), Arc::clone(text));
            self.taken.push(Taken { id, uri: uri.to_owned(), action, before, is_accepted: false });
            if self.taken.len() > REMEMBERED_TAKEN {
                self.taken.remove(0);
            }
        }
    }

    /// Undoing an accepted suggestion turns it down, along with those accepted after it.
    fn notice_undo(&mut self, uri: &str, now: &[String]) {
        let is_undone = |t: &Taken| t.is_accepted && t.uri == uri && *t.before == now;
        let Some(at) = self.taken.iter().rposition(is_undone) else { return };
        for Taken { id, uri, action, before, is_accepted } in self.taken.split_off(at) {
            if is_accepted {
                self.calibrator.take_back_accept();
                self.conclude(&id, FeedbackOutcome::Rejected);
                self.turn_down(&uri, &action, &before);
                self.cache.reject_action(&action, &before);
            }
        }
        self.cache.set_pending_jump(None);
    }

    /// Tell the model about it the next time it is asked for something here.
    fn turn_down(&mut self, uri: &str, action: &PredictionAction, text: &[String]) {
        let PredictionAction::Edit { edits, .. } = action else { return };
        let Some(edit) = edits.first() else { return };
        let code = lines_after(edit, text);
        self.turned_down.retain(|t| t.code != code);
        self.turned_down.push_back(TurnedDown {
            uri: uri.to_owned(),
            code,
            line: edit.range.start.line,
            after_edits: self.request_epoch,
        });
        if self.turned_down.len() > REMEMBERED_TURNED_DOWN {
            self.turned_down.pop_front();
        }
    }

    pub fn did_close(&mut self, uri: &str) {
        // They went there and wrote nothing after all.
        if let Some(position) = self.workspace.left_unwritten(uri) {
            let target =
                JumpTarget { uri: uri.to_owned(), position, reason: None, preview: None, is_new: true, cause: Cause::Missing };
            self.cache.reject_action(&PredictionAction::Jump { target: target.clone() }, &[]);
            self.decline(target);
        }
        self.workspace.close_document(uri);
    }

    fn decline(&mut self, offered: JumpTarget) {
        let missing = self.workspace.missing(&offered.uri, true, &self.history);
        let about = missing.into_iter().map(|missing| missing.uri).collect();
        self.quiet = Some(Quiet { until: self.request_epoch + EDITS_UNTIL_FORGIVEN, about });
        self.declined.push(offered);
    }

    /// They went to write something that was missing, so now they do want to hear about the rest.
    fn welcome_offers(&mut self) {
        self.quiet = None;
        for target in std::mem::take(&mut self.declined) {
            self.cache.forgive(&PredictionAction::Jump { target }, &[]);
        }
    }

    pub fn did_move_cursor(&mut self, uri: &str, cursor: Position) {
        self.workspace.update_cursor(uri, cursor);
    }

    /// The user saved `uri` themselves.
    pub fn did_save(&mut self, uri: &str) {
        self.workspace.save_document(uri);
    }

    pub fn did_view(&mut self, uri: &str, start_line: usize, end_line: usize) {
        self.workspace.record_viewport(uri, start_line, end_line);
    }

    pub fn did_yank(&mut self, uri: &str, text: &str) {
        self.workspace.record_yank(uri, text);
    }

    pub fn did_update_diagnostics(&mut self, uri: &str, diagnostics: Vec<Diagnostic>) {
        self.workspace.update_diagnostics(uri, diagnostics, &self.history);
    }

    pub fn enable_prefetch(&self) -> bool {
        self.config.enable_prefetch
    }

    pub fn build_context(&self, uri: &str, cursor: Position, trigger: TriggerKind) -> Option<PredictionContext> {
        let mut ctx = self.workspace.build_context(uri, cursor, trigger, &self.history, &self.config.context)?;
        let region = ctx.editable_start_line..ctx.editable_end_line;
        let is_near = |t: &&TurnedDown| {
            t.uri == uri && region.contains(&t.line) && self.request_epoch - t.after_edits <= EDITS_UNTIL_FORGIVEN
        };
        if !matches!(trigger, TriggerKind::Explicit | TriggerKind::Missing) {
            let is_quiet = self.quiet.as_ref().is_some_and(|quiet| {
                let mut missing = ctx.jump_candidates.iter().filter(|c| c.target.cause == Cause::Missing);
                self.request_epoch < quiet.until && missing.all(|c| quiet.about.contains(&c.target.uri))
            });
            ctx.jump_candidates.retain(|c| {
                let action = PredictionAction::Jump { target: c.target.clone() };
                !(c.is_missing && is_quiet || self.has_seen(&c.target) || self.cache.was_rejected(&action, &[]))
            });
        }
        // They may only be passing by, or writing it this very moment.
        ctx.blank.take_if(|_| !matches!(trigger, TriggerKind::Explicit) && !self.has_gone_to(uri, cursor));
        ctx.turned_down = self.turned_down.iter().filter(is_near).map(|t| t.code.clone()).collect();
        Some(ctx)
    }

    /// Whether to keep `action` from a user who did not ask for it.
    fn is_unwanted(&self, action: &PredictionAction, text: &[String]) -> bool {
        self.cache.was_rejected(action, text)
            || self.removed.as_ref().is_some_and(|removed| removed.is_put_back_by(action))
    }

    /// Accept the next word or next line of the currently active inline prediction.
    /// Returns `(edit_to_apply, optional_remaining_prediction)` so editors can update
    /// both buffer and ghost text atomically.
    pub fn partial_accept(
        &mut self,
        prediction_id: &str,
        granularity: PartialAcceptGranularity,
    ) -> Option<(TextEdit, Option<Prediction>)> {
        let (mut shown, text) = self.cache.shown_as(prediction_id)?.clone();
        let PredictionAction::Edit { uri, edits, next_jump } = &mut shown.action else {
            return None;
        };
        // An edit made for other text would land in the wrong place.
        let document = self.workspace.document(uri).filter(|document| document.lines == text)?;
        let at = edits.iter().position(|edit| edit.range.start == document.cursor).unwrap_or(0);
        let current = edits.get(at)?;
        let (accepted, rest) = split_partial_accept(current, granularity, &document.text_in(current.range))?;
        let text = Arc::new(apply_all(&text, std::slice::from_ref(&accepted)));
        self.calibrator.record_feedback(prediction_id, FeedbackOutcome::PartialAccepted);

        for (i, edit) in edits.iter_mut().enumerate() {
            if i != at {
                edit.range.start = moved_by(&accepted, edit.range.start);
                edit.range.end = moved_by(&accepted, edit.range.end);
            }
        }
        *next_jump = next_jump.take().map(|target| after_edits(uri, std::slice::from_ref(&accepted), target));
        edits.splice(at..=at, rest);
        if edits.is_empty() {
            let next_jump = next_jump.take();
            self.cache.set_pending_jump(next_jump);
            self.cache.hide(prediction_id);
            self.conclude(prediction_id, FeedbackOutcome::Accepted);
            return Some((accepted, None));
        }
        if let Some((_, pending)) = self.pending_trajectories.iter_mut().find(|(id, _)| id == prediction_id) {
            pending.partly_accepted = true;
        }
        shown.latency_ms = 0;
        shown.from_cache = true;
        self.cache.set_shown(Some(shown.clone()), text);
        Some((accepted, Some(shown)))
    }

    /// Write down how a prediction ended.
    fn conclude(&mut self, prediction_id: &str, outcome: FeedbackOutcome) {
        let Some(at) = self.pending_trajectories.iter().position(|(id, _)| id == prediction_id) else {
            // It was ignored at first, then came back out of the cache. Or it was accepted, then undone.
            let earlier = self.trajectories.iter_mut().rev().find(|t| t.prediction_id == prediction_id);
            let can_change = |t: &&mut TrajectoryRecord| {
                t.outcome == FeedbackOutcome::Ignored
                    || t.outcome == FeedbackOutcome::Accepted && outcome == FeedbackOutcome::Rejected
            };
            if let Some(record) = earlier.filter(can_change) {
                record.outcome = outcome;
            }
            return;
        };
        let Some((prediction_id, pending)) = self.pending_trajectories.remove(at) else { return };
        let was_ignored = outcome == FeedbackOutcome::Ignored;
        let outcome = if was_ignored && pending.partly_accepted { FeedbackOutcome::PartialAccepted } else { outcome };
        self.trajectories.push(TrajectoryRecord {
            prediction_id,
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

    /// Record user feedback on a prediction, emit a `TrajectoryRecord` for fine-tuning,
    /// and advance Tab-Tab-Tab chain state if accepted.
    pub fn record_feedback(&mut self, prediction_id: &str, outcome: FeedbackOutcome) {
        self.calibrator.record_feedback(prediction_id, outcome);

        let shown_in = self.cache.shown_as(prediction_id).and_then(|(prediction, _)| match &prediction.action {
            PredictionAction::Edit { uri, .. } => Some(uri.clone()),
            _ => None,
        });
        let asked_in = self.pending_trajectories.iter().find(|(id, _)| id == prediction_id);
        let asked_in = asked_in.map(|(_, pending)| pending.uri.clone()).or(shown_in);
        if outcome != FeedbackOutcome::PartialAccepted {
            self.conclude(prediction_id, outcome);
        }

        match outcome {
            FeedbackOutcome::Accepted => {
                if let Some((Prediction { action: PredictionAction::Jump { target }, .. }, _)) =
                    self.cache.shown_as(prediction_id)
                {
                    let target = target.clone();
                    self.workspace.go_to(&target.uri, &self.history);
                    if target.cause == Cause::Missing {
                        self.welcome_offers();
                    } else {
                        self.visited.push_back(target);
                        if self.visited.len() > REMEMBERED_VISITS {
                            self.visited.pop_front();
                        }
                    }
                }
                if let Some(taken) = self.taken.iter_mut().rev().find(|t| t.id == prediction_id) {
                    taken.is_accepted = true;
                }
                let next_jump = self.cache.next_jump_after(prediction_id);
                self.cache.hide(prediction_id);
                self.cache.forget(prediction_id);
                self.cache.set_pending_jump(next_jump);
            }
            FeedbackOutcome::Rejected => {
                if let Some((Prediction { action, .. }, text)) = self.cache.shown_as(prediction_id).cloned()
                    && let PredictionAction::Edit { uri, .. } = &action
                {
                    self.turn_down(uri, &action, &text);
                }
                if let Some((Prediction { action: PredictionAction::Jump { target }, .. }, _)) =
                    self.cache.shown_as(prediction_id)
                    && target.cause == Cause::Missing
                {
                    self.decline(target.clone());
                }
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
    /// It is asked for the way things will be then, with the edit on screen already made.
    pub fn prepare_prefetch(&mut self) -> Option<(JumpTarget, PreparedPrediction)> {
        if !self.config.enable_prefetch {
            return None;
        }
        let shown = self.cache.shown()?;
        let has_more = shown.has_more;
        let (target, ctx) = match &shown.action {
            PredictionAction::Keep => return None,
            PredictionAction::Jump { target } => {
                let target = target.clone();
                let mut ctx = self.build_context(&target.uri, target.position, TriggerKind::Automatic)?;
                if target.cause == Cause::Blank {
                    ctx.blank = self.workspace.blank_at(&target.uri, target.position.line);
                }
                (target, ctx)
            }
            PredictionAction::Edit { uri, edits, next_jump } => {
                let uri = uri.clone();
                let now = &self.workspace.document(&uri)?.lines;
                let then = apply_all(now, edits);
                let target = match next_jump {
                    Some(target) => after_edits(&uri, edits, target.clone()),
                    // They go on right where this ends.
                    None if has_more => {
                        let position = end_of_edits(edits)?;
                        if self.cache.recall(&uri, &then, position, 0).is_some() {
                            return None;
                        }
                        JumpTarget { uri: uri.clone(), position, reason: None, preview: None, is_new: false, cause: Cause::Other }
                    }
                    None => return None,
                };
                if self.cache.is_ready_for(&target.uri, &then) {
                    return None;
                }
                let mut history = self.history.clone();
                history.record_edit(&uri, now, &then);
                let now = self.workspace.swap_lines(&uri, Arc::new(then))?;
                let ctx = self.workspace.build_context(
                    &target.uri,
                    target.position,
                    TriggerKind::Automatic,
                    &history,
                    &self.config.context,
                );
                self.workspace.swap_lines(&uri, now);
                let mut ctx = ctx?;
                ctx.blank.take_if(|_| target.cause != Cause::Blank);
                (target, ctx)
            }
        };
        let (format, prompt) = self.compile(&ctx);
        let prepared = PreparedPrediction {
            ctx,
            format,
            prompt,
            backend: Arc::clone(&self.backend),
        };
        Some((target, prepared))
    }

    /// Have the rest of an answer ready, step by step, for when `first` has been accepted or typed.
    fn keep_next_steps(
        &mut self,
        mut next: PredictionAction,
        first: &PredictionAction,
        ctx: &PredictionContext,
        confidence: f32,
        backend: &str,
    ) {
        let PredictionAction::Edit { edits, .. } = first else { return };
        let mut document = apply_all(&ctx.document, edits);
        let mut cursor = end_of_edits(edits);
        let pieces = ctx.to_write.as_ref().filter(|to_write| to_write.is_here);
        let pieces: Vec<String> = pieces.map(|to_write| to_write.later.clone()).unwrap_or_default();
        loop {
            let PredictionAction::Edit { uri, edits, next_jump } = &mut next else { return };
            let further = split_off_next_piece(edits, &pieces).map(|further| PredictionAction::Edit {
                uri: uri.clone(),
                edits: vec![further],
                next_jump: next_jump.take(),
            });
            let after = apply_all(&document, edits);
            let end = end_of_edits(edits);
            let made = Made { cursor: cursor.unwrap_or_default(), document: Arc::new(document), written_for: Vec::new(), prediction: Prediction {
                id: self.alloc_id(),
                action: next,
                confidence,
                backend: backend.to_owned(),
                document_version: ctx.document_version,
                latency_ms: 0,
                from_cache: true,
                has_more: further.is_some(),
            } };
            self.cache.remember(made);
            let Some(further) = further else { return };
            (next, document, cursor) = (further, after, end);
        }
    }

    /// Whether `prediction` leads to a place that the model named without seeing the code there. That
    /// is worth showing only once the edit for it is ready.
    pub fn is_guess(prediction: &Prediction) -> bool {
        matches!(&prediction.action, PredictionAction::Jump { target } if target.cause == Cause::Guess)
    }

    /// Nothing came of going to `target`. If that was only a guess, don't lead anyone there.
    pub fn withdraw_guess(&mut self, target: &JumpTarget) {
        if target.cause == Cause::Guess {
            self.cache.withdraw_jump(target);
        }
    }

    /// Commit the result of a lock-free prefetch into the speculative prefetch cache.
    pub fn finalize_prefetch(
        &mut self,
        target: JumpTarget,
        prepared: PreparedPrediction,
        completion: BackendCompletion,
    ) -> bool {
        let mut action = prepared.parse(&completion);
        let is_nothing = match action {
            PredictionAction::Keep => true,
            // Being sent on from there is no reason to go.
            PredictionAction::Jump { .. } => target.cause == Cause::Guess,
            PredictionAction::Edit { .. } => false,
        };
        if is_nothing || self.is_outdated(&prepared) {
            self.withdraw_guess(&target);
            return false;
        }
        if let PredictionAction::Edit { next_jump, .. } = &mut action {
            next_jump.take_if(|target| self.cache.was_rejected(&PredictionAction::Jump { target: target.clone() }, &[]));
        }
        let next = one_step(&mut action, &prepared.ctx);
        let has_more = next.is_some() || has_pieces_left(&prepared.ctx);
        let id = self.alloc_id();
        let backend = completion.backend_name.clone();
        let confidence = self.calibrator.score_and_track_with_backend(&id, &prepared.ctx, &action, &backend);
        if let Some(next) = next {
            self.keep_next_steps(next, &action, &prepared.ctx, confidence, &backend);
        }
        let pred = Prediction {
            id: id.clone(),
            action: action.clone(),
            confidence,
            backend,
            document_version: prepared.ctx.document_version,
            latency_ms: 0,
            from_cache: true,
            has_more,
        };
        self.await_verdict(id, &prepared, completion, action, confidence, 0);
        let PredictionContext { document, cursor, to_write, .. } = prepared.ctx;
        let written_for = to_write.map(|to_write| to_write.users).unwrap_or_default();
        self.cache.store_prefetched(&target, Made { prediction: pred, document, cursor, written_for });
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
        if matches!(trigger, TriggerKind::Automatic | TriggerKind::Diagnostics)
            && self.dismissed_at.as_ref() == Some(&(uri.to_owned(), doc_version, cursor.line))
        {
            return Some(self.keep_prediction(doc_version, 0));
        }

        if trigger == TriggerKind::Diagnostics {
            return Some(self.point_at_breakage(uri, cursor));
        }
        if trigger == TriggerKind::Missing {
            let ctx = self.build_context(uri, cursor, trigger);
            if ctx.as_ref().is_some_and(|ctx| ctx.to_write.as_ref().is_some_and(|to_write| to_write.is_here)) {
                // They are there already, so it is for the model to write.
                return None;
            }
            let target = ctx.and_then(|ctx| missing_place(&ctx));
            return Some(self.offer_jump(uri, target, true));
        }

        // 1. Tab-Tab-Tab chained jump immediately after accepting an edit.
        if matches!(trigger, TriggerKind::AfterAccept)
            && let Some(target) = self.cache.take_pending_jump()
            && let Some(target) = self.now_due(uri, cursor, target)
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
                has_more: false,
            };
            self.cache.set_shown(Some(pred.clone()), self.text_of(uri));
            return Some(pred);
        }

        if matches!(trigger, TriggerKind::Explicit) {
            // Asking with a suggestion on screen means: something else, please.
            self.set_aside = None;
            if let Some((shown, text)) = self.cache.take_shown()
                && let Prediction { id, action, .. } = shown.clone()
                && matches!(&action, PredictionAction::Edit { uri: shown_in, .. } if shown_in == uri)
                && text == self.text_of(uri)
            {
                self.turn_down(uri, &action, &text);
                self.cache.reject_action(&action, &text);
                self.set_aside = Some((Prediction { id, action, ..shown }, text));
            }
            return None;
        }
        let workspace = &self.workspace;
        self.cache.drop_outdated(|uri, text| workspace.reads_like(uri, text));
        let document = self.workspace.document(uri);

        // 2. Zero-latency prefetched edit hit (after jumping to a predicted target).
        if self.config.enable_prefetch
            && let Some(prefetched) =
                self.cache.take_prefetched(uri, document.map(|d| d.lines.as_slice()), cursor, doc_version)
        {
            self.prefetch_hits += 1;
            self.per_backend.entry(prefetched.backend.clone()).or_default().cache_hits += 1;
            self.cache.set_shown(Some(prefetched.clone()), self.text_of(uri));
            return Some(prefetched);
        }

        // 3. A remembered prediction that agrees with what the user has typed since.
        if self.config.enable_speculative_cache
            && let Some(doc) = document
            && let Some(hit) = self.cache.recall(uri, &doc.lines, cursor, doc_version)
            && !self.is_unwanted(&hit.action, &doc.lines)
        {
            self.speculative_cache_hits += 1;
            self.per_backend.entry(hit.backend.clone()).or_default().cache_hits += 1;
            self.cache.set_shown(Some(hit.clone()), self.text_of(uri));
            return Some(hit);
        }

        None
    }

    /// Offer to go to what the user's last edits broke. Errors arrive after the reply to the last
    /// key did, and this needs no second one. A jump on offer stays while there is a reason for it.
    fn point_at_breakage(&mut self, uri: &str, cursor: Position) -> Prediction {
        let ctx = self.build_context(uri, cursor, TriggerKind::Diagnostics);
        let target = ctx.and_then(|ctx| idle_jump(&ctx)).or_else(|| match self.cache.shown_for(&self.text_of(uri))? {
            PredictionAction::Jump { target } if self.is_due(uri, target) => Some(target.clone()),
            _ => None,
        });
        self.offer_jump(uri, target, false)
    }

    /// Whether they went to `target` already and left it as it was.
    fn has_seen(&self, target: &JumpTarget) -> bool {
        const NEAR: usize = 2;
        let is_near = |seen: &JumpTarget| seen.position.line.abs_diff(target.position.line) <= NEAR;
        self.visited.iter().any(|seen| seen.uri == target.uri && is_near(seen))
    }

    /// Whether they followed a jump to where they are now.
    fn has_gone_to(&self, uri: &str, cursor: Position) -> bool {
        self.visited.iter().any(|seen| seen.uri == uri && seen.position.line == cursor.line)
    }

    /// Whether what led to `target`, for someone in `uri`, is still the case.
    fn is_due(&self, uri: &str, target: &JumpTarget) -> bool {
        !self.has_seen(target)
            && !self.cache.was_rejected(&PredictionAction::Jump { target: target.clone() }, &[])
            && match target.cause {
                Cause::Error => self.workspace.has_error_at(&target.uri, target.position.line, &self.history),
                Cause::Missing => self.workspace.is_missing(&target.uri, uri, &self.history),
                Cause::Blank => self.workspace.blank_at(&target.uri, target.position.line).is_some(),
                Cause::Guess | Cause::Other => true,
            }
    }

    /// `target` was the place to go to next when a suggestion was made. That has been accepted since,
    /// and more may have changed.
    fn now_due(&self, uri: &str, cursor: Position, target: JumpTarget) -> Option<JumpTarget> {
        if self.is_due(uri, &target) {
            return Some(target);
        }
        idle_jump(&self.build_context(uri, cursor, TriggerKind::AfterAccept)?)
    }

    /// Put a jump on screen, or nothing without a `target`.
    fn offer_jump(&mut self, uri: &str, target: Option<JumpTarget>, is_asked: bool) -> Prediction {
        let version = self.workspace.document(uri).map_or(0, |d| d.version);
        let mut prediction = self.keep_prediction(version, 0);
        if let Some(target) = target {
            let action = PredictionAction::Jump { target };
            let text = self.text_of(uri);
            if is_asked || !self.is_unwanted(&action, &text) {
                prediction = Prediction { id: self.alloc_id(), action, confidence: 0.9, ..prediction };
                self.cache.set_shown(Some(prediction.clone()), text);
            }
        }
        prediction
    }

    fn text_of(&self, uri: &str) -> Arc<Vec<String>> {
        self.workspace.document(uri).map(|document| Arc::clone(&document.lines)).unwrap_or_default()
    }

    /// Whether the text is still the one that `prepared` was made for.
    pub fn is_current(&self, prepared: &PreparedPrediction) -> bool {
        self.workspace.document(&prepared.ctx.uri).is_some_and(|document| document.lines == prepared.ctx.document)
    }

    /// Whether `prepared` is from before the user turned to another goal or project.
    pub fn is_outdated(&self, prepared: &PreparedPrediction) -> bool {
        prepared.ctx.era != self.workspace.era()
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
        let uri = prepared.ctx.uri.clone();
        let is_explicit = prepared.ctx.trigger == TriggerKind::Explicit;
        let mut prediction = self.keep_for_later(prepared, completion, elapsed_ms);
        // With nothing else to offer, what was there is better than nothing.
        if is_explicit
            && prediction.action == PredictionAction::Keep
            && let Some((earlier, text)) = self.set_aside.take()
            && text == self.text_of(&uri)
        {
            self.cache.forgive(&earlier.action, &text);
            prediction = earlier;
        }
        if prediction.action != PredictionAction::Keep {
            self.cache.set_shown(Some(prediction.clone()), self.text_of(&uri));
        }
        prediction
    }

    /// Like `finalize_prediction`, for a reply that nobody waits for. It goes into the cache, and
    /// what is on screen stays there.
    pub fn keep_for_later(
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
        if self.is_outdated(&prepared) {
            return Prediction { backend: completion.backend_name, ..self.keep_prediction(0, latency_ms) };
        }

        let mut action = prepared.parse(&completion);

        // Validate / clamp jump targets against known workspace files when workspace is populated.
        let has_multi_file_view =
            self.workspace.indexed_file_count() > 0 || self.workspace.document_count() > 1;
        action = match action {
            PredictionAction::Jump { mut target } => {
                if has_multi_file_view
                    && !target.is_new
                    && target.uri != prepared.ctx.uri
                    && !self.workspace.has_file(&target.uri)
                {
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
                    if has_multi_file_view
                    && !target.is_new
                    && target.uri != prepared.ctx.uri
                    && !self.workspace.has_file(&target.uri)
                {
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
        let is_unwanted = if matches!(prepared.ctx.trigger, TriggerKind::Explicit | TriggerKind::Missing) {
            self.cache.forgive(&action, &prepared.ctx.document);
            false
        } else {
            self.is_unwanted(&action, &prepared.ctx.document)
        };
        if matches!(action, PredictionAction::Keep) || is_unwanted {
            return Prediction { backend: completion.backend_name, ..self.keep_prediction(version, latency_ms) };
        }

        // One thing at a time: what else it wrote is ready for when they get there.
        let mut rest = None;
        if let PredictionAction::Edit { uri, edits, next_jump } = &mut action
            && !prepared.ctx.to_write.as_ref().is_some_and(|to_write| to_write.is_here)
            && let Some((declaration, name)) = split_off_declaration(edits, prepared.ctx.cursor)
        {
            let target = JumpTarget {
                uri: uri.clone(),
                position: declaration.range.start,
                reason: Some(format!("write `{name}`")),
                preview: None,
                is_new: false,
                cause: Cause::Other,
            };
            let to = after_edits(uri, edits, target.clone());
            let text = apply_all(&prepared.ctx.document, edits);
            let edit = TextEdit::new(crate::types::Range::empty_at(to.position), declaration.new_text);
            let next = PredictionAction::Edit { uri: uri.clone(), edits: vec![edit], next_jump: next_jump.replace(target) };
            rest = Some((to, next, Arc::new(text)));
        }

        let next = one_step(&mut action, &prepared.ctx);
        let has_more = next.is_some() || has_pieces_left(&prepared.ctx);

        let id = self.alloc_id();
        let confidence = self.calibrator.score_and_track_with_backend(
            &id,
            &prepared.ctx,
            &action,
            &completion.backend_name,
        );
        if self.config.enable_calibration_gate
            // They went there to have it written.
            && !prepared.ctx.to_write.as_ref().is_some_and(|to_write| to_write.is_here)
            && !self.calibrator.should_show(confidence, prepared.ctx.trigger)
        {
            self.calibrator.record_held_back();
            return Prediction { backend: completion.backend_name, ..self.keep_prediction(version, latency_ms) };
        }

        if let Some((to, action, document)) = rest {
            let id = self.alloc_id();
            let prediction = Prediction {
                id,
                action,
                confidence,
                backend: completion.backend_name.clone(),
                document_version: prepared.ctx.document_version,
                latency_ms: 0,
                from_cache: true,
                has_more: false,
            };
            self.cache.store_prefetched(&to, Made { prediction, document, cursor: to.position, written_for: Vec::new() });
        }
        if let Some(next) = next {
            self.keep_next_steps(next, &action, &prepared.ctx, confidence, &completion.backend_name);
        }
        let mut prediction = Prediction {
            id: id.clone(),
            action: action.clone(),
            confidence,
            backend: completion.backend_name.clone(),
            document_version: prepared.ctx.document_version,
            latency_ms,
            from_cache: false,
            has_more,
        };
        self.cache.remember(Made {
            prediction: prediction.clone(),
            document: Arc::clone(&prepared.ctx.document),
            cursor: prepared.ctx.cursor,
            written_for: prepared.ctx.to_write.as_ref().map(|to_write| to_write.users.clone()).unwrap_or_default(),
        });

        self.await_verdict(id, &prepared, completion, action, confidence, latency_ms);

        // The user may have kept typing while the model was working.
        if let Some(doc) = self.workspace.document(&prepared.ctx.uri)
            && doc.lines != prepared.ctx.document
        {
            let base = &prepared.ctx.document;
            let now = match prediction.action {
                PredictionAction::Jump { mut target } => {
                    if target.uri == prepared.ctx.uri {
                        target.position = carry_position(base, &doc.lines, target.position);
                    }
                    Some(PredictionAction::Jump { target })
                }
                action => restated(&action, base, &doc.lines, doc.cursor),
            };
            let Some(now) = now else {
                return Prediction { backend: prediction.backend, ..self.keep_prediction(version, latency_ms) };
            };
            prediction.action = now;
        }
        prediction.document_version = version;
        prediction
    }

    /// Hold on to what is needed to learn from the user's verdict on `id`.
    fn await_verdict(
        &mut self,
        id: String,
        prepared: &PreparedPrediction,
        completion: BackendCompletion,
        action: PredictionAction,
        confidence: f32,
        latency_ms: u64,
    ) {
        let format = completion.format.unwrap_or(prepared.format);
        let prompt = prepared.prompt.in_format(format);
        let pending = PendingTrajectory {
            uri: prepared.ctx.uri.clone(),
            language_id: prepared.ctx.language_id.clone(),
            backend: completion.backend_name,
            prompt_format: format,
            system_prompt: prompt.system.clone(),
            user_prompt: prompt.prompt.clone(),
            editable_before: prepared.ctx.editable_lines.join("\n"),
            raw_completion: completion.text,
            action,
            latency_ms,
            confidence,
            partly_accepted: false,
        };
        self.pending_trajectories.push_back((id, pending));
        if self.pending_trajectories.len() > 32 {
            self.pending_trajectories.pop_front();
        }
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
        let prediction = self.finalize_prediction(prepared, completion, elapsed_ms);
        if Self::is_guess(&prediction) && let Some((target, prepared)) = self.prepare_prefetch() {
            let (completion, more_ms) = prepared.execute_cancellable(&AtomicBool::new(false))?;
            if !self.finalize_prefetch(target, prepared, completion) {
                return Ok(self.keep_prediction(doc_version, elapsed_ms + more_ms));
            }
        }
        Ok(prediction)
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
            has_more: false,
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

    fn applied(engine: &PointerEngine, edits: &[TextEdit]) -> String {
        apply_all(&engine.text_of("a.rs"), edits).join("\n")
    }

    /// Accept word by word or line by line until nothing is left, as an editor does.
    fn accept_all(engine: &mut PointerEngine, mut left: Prediction, granularity: PartialAcceptGranularity) -> String {
        for version in 10..60 {
            let (edit, rest) = engine.partial_accept(&left.id, granularity).expect("nothing accepted");
            let text = applied(engine, std::slice::from_ref(&edit));
            engine.did_change("a.rs", &text, version);
            engine.did_move_cursor("a.rs", crate::rebase::advance(edit.range.start, &edit.new_text));
            match rest {
                Some(rest) => left = rest,
                None => return text,
            }
        }
        panic!("it never ends");
    }

    #[test]
    fn accepting_piece_by_piece_ends_where_accepting_at_once_does() {
        let reply = "<|marker_1|>\nuse b;\nfn f() {\n    x\n    a();\n    b();\n}\nlet a = old + 1;\n<|marker_6|>";
        for granularity in [PartialAcceptGranularity::Line, PartialAcceptGranularity::Word] {
            let mut engine = engine(reply, "use b;\nfn f() {\n    x\n}\nlet a = old;");
            engine.did_move_cursor("a.rs", Position::new(2, 5));
            let prediction = engine.predict("a.rs", Position::new(2, 5), TriggerKind::Automatic).unwrap();
            let PredictionAction::Edit { edits, .. } = &prediction.action else { panic!() };
            assert_eq!(edits.len(), 2);
            let wanted = applied(&engine, edits);
            assert_eq!(accept_all(&mut engine, prediction, granularity), wanted);
            assert_eq!(engine.trajectories()[0].outcome, FeedbackOutcome::Accepted);
        }
    }

    #[test]
    fn a_part_is_not_accepted_into_text_it_was_not_made_for() {
        let mut engine = engine(TOTAL, "let total = c");
        let prediction = engine.predict("a.rs", Position::new(0, 13), TriggerKind::Automatic).unwrap();
        type_text(&mut engine, "let total = cx", 2);
        assert!(engine.partial_accept(&prediction.id, PartialAcceptGranularity::Word).is_none());
        // It is back on screen once it fits again, whatever the version of the text.
        type_text(&mut engine, "let total = c", 3);
        assert!(engine.partial_accept(&prediction.id, PartialAcceptGranularity::Word).is_some());
    }

    #[test]
    fn a_reply_nobody_waits_for_leaves_the_screen_alone() {
        let mut engine = engine(TOTAL, "let total = c");
        let at = Position::new(0, 13);
        let shown = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        let prepared = engine.prepare_prediction("a.rs", at, TriggerKind::Automatic).unwrap();
        let (completion, elapsed) = prepared.execute().unwrap();
        engine.keep_for_later(prepared, completion, elapsed);
        assert!(engine.partial_accept(&shown.id, PartialAcceptGranularity::Word).is_some());
    }

    #[test]
    fn a_suggestion_that_was_ignored_and_came_back_counts_when_it_is_accepted() {
        let mut engine = engine(TOTAL, "let total = c");
        let first = engine.predict("a.rs", Position::new(0, 13), TriggerKind::Automatic).unwrap();
        engine.record_feedback(&first.id, FeedbackOutcome::Ignored);
        let cursor = type_text(&mut engine, "let total = co", 2);
        let back = engine.try_fast_predict("a.rs", cursor, TriggerKind::Automatic).unwrap();
        engine.record_feedback(&back.id, FeedbackOutcome::Accepted);
        let outcomes: Vec<_> = engine.trajectories().iter().map(|t| t.outcome).collect();
        assert_eq!(outcomes, [FeedbackOutcome::Accepted]);
    }

    /// `load` in `a.rs`, just given a parameter, with a caller further down in the same file.
    fn renamed_signature(reply: &'static str) -> (PointerEngine, String) {
        let filler: String = (0..100).map(|i| format!("let v{i} = 1;\n")).collect();
        let before = format!("fn load() {{}}\n{filler}fn a() {{\n    load();\n}}");
        let mut engine = engine(reply, &before);
        let text = before.replacen("load()", "load(id: u8)", 1);
        engine.did_change("a.rs", &text, 2);
        engine.did_move_cursor("a.rs", Position::new(0, 10));
        (engine, text)
    }

    #[test]
    fn a_jump_in_the_same_file_allows_for_the_lines_just_added_above_it() {
        let (mut engine, _) =
            renamed_signature("<|marker_1|>\nfn load(id: u8) {\n    one();\n    two();\n}\n<|marker_2|>");
        let at = Position::new(0, 10);
        let prediction = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        let PredictionAction::Edit { edits, .. } = &prediction.action else { panic!() };
        let after = applied(&engine, edits);
        let caller = after.lines().position(|line| line == "    load();").unwrap();

        let (target, prepared) = engine.prepare_prefetch().unwrap();
        assert_eq!(target.position.line, caller);
        assert_eq!(prepared.ctx.document.join("\n"), after, "the model was asked about text that is gone by then");

        engine.did_change("a.rs", &after, 3);
        assert!(engine.is_current(&prepared));
        engine.record_feedback(&prediction.id, FeedbackOutcome::Accepted);
        let jump = engine.predict("a.rs", at, TriggerKind::AfterAccept).unwrap();
        let PredictionAction::Jump { target } = jump.action else { panic!("{jump:?}") };
        assert_eq!(target.position.line, caller);
    }

    #[test]
    fn text_the_user_has_just_removed_does_not_come_straight_back() {
        let mut engine = engine(TOTAL, "let total = c");
        let suggest = |engine: &mut PointerEngine, text: &str, version, trigger| {
            let cursor = type_text(engine, text, version);
            inserted(&engine.predict("a.rs", cursor, trigger).unwrap()).map(str::to_owned)
        };
        let automatic = TriggerKind::Automatic;
        assert_eq!(suggest(&mut engine, "let total = compute(", 2, automatic).as_deref(), Some("items);"));
        // One key too many is a typo. Going on is a change of mind.
        assert_eq!(suggest(&mut engine, "let total = compute", 3, automatic).as_deref(), Some("(items);"));
        assert!(suggest(&mut engine, "let total = comput", 4, automatic).is_some());
        assert_eq!(suggest(&mut engine, "let total = compu", 5, automatic), None);
        assert_eq!(suggest(&mut engine, "let total = ", 6, automatic), None);
        assert!(suggest(&mut engine, "let total = ", 7, TriggerKind::Explicit).is_some());
        assert_eq!(suggest(&mut engine, "let total = c", 8, automatic).as_deref(), Some("ompute(items);"));
    }

    #[test]
    fn a_dismissed_suggestion_that_was_asked_for_again_survives_typing_into_it() {
        let mut engine = engine(TOTAL, "let total = c");
        let shown = engine.predict("a.rs", Position::new(0, 13), TriggerKind::Automatic).unwrap();
        engine.record_feedback(&shown.id, FeedbackOutcome::Rejected);
        let again = engine.predict("a.rs", Position::new(0, 13), TriggerKind::Explicit).unwrap();
        assert_eq!(inserted(&again), Some("ompute(items);"));
        let cursor = type_text(&mut engine, "let total = comp", 2);
        let rest = engine.predict("a.rs", cursor, TriggerKind::Automatic).unwrap();
        assert!(rest.from_cache);
        assert_eq!(inserted(&rest), Some("ute(items);"));
    }

    #[test]
    fn a_key_in_a_long_file_does_not_cost_a_look_at_every_pair_of_lines() {
        let line = |i: usize| format!("let value_{i} = compute_{}(value_{i}, other);", i % 97);
        let mut lines: Vec<String> = (0..5_000).map(line).collect();
        let mut engine = engine("", &lines.join("\n"));
        let started = std::time::Instant::now();
        for key in 1..40 {
            lines[2_500] = "let total = compute_everything_there_is(items);"[..key].to_owned();
            engine.did_change("a.rs", &lines.join("\n"), key as u64 + 1);
        }
        // Under a second even without optimizations. Comparing every pair took about 14 with them.
        assert!(started.elapsed().as_secs() < 15, "{:?}", started.elapsed());
    }

    #[test]
    fn asking_again_asks_the_model_for_something_else() {
        let mut engine = engine(TOTAL, "let total = c");
        let at = Position::new(0, 13);
        engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        assert!(engine.try_fast_predict("a.rs", at, TriggerKind::Explicit).is_none());
        let prompt = engine.prepare_prediction("a.rs", at, TriggerKind::Explicit).unwrap().prompt.prompt;
        assert!(prompt.contains("Turned Down") && prompt.contains("let total = compute(items);"));
        // The first one does not come back by itself. It did not count as a bad suggestion either.
        assert_eq!(engine.predict("a.rs", at, TriggerKind::Automatic).unwrap().action, PredictionAction::Keep);
        assert_eq!(engine.calibrator.rejected_count, 0);
    }

    #[test]
    fn the_suggestion_stays_when_there_is_no_other() {
        let mut engine = engine(TOTAL, "let total = c");
        let at = Position::new(0, 13);
        let first = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        engine.backend = Arc::new(Canned("<|marker_1|><|marker_1|>"));
        let again = engine.predict("a.rs", at, TriggerKind::Explicit).unwrap();
        assert_eq!((&again.id, inserted(&again)), (&first.id, Some("ompute(items);")));
        assert!(engine.try_fast_predict("a.rs", at, TriggerKind::Automatic).is_some());
    }

    fn error_at(line: usize, message: &str) -> Diagnostic {
        Diagnostic {
            range: crate::types::Range::empty_at(Position::new(line, 0)),
            severity: crate::types::DiagnosticSeverity::Error,
            message: message.into(),
            code: None,
        }
    }

    #[test]
    fn errors_that_come_late_point_at_what_the_edit_broke_without_the_model() {
        let mut engine = engine("never asked", "a: u8,");
        engine.did_open("b.rs".into(), "rust".into(), "fn b() {\n    make(Thing)\n}", 1);
        engine.did_change("a.rs", "a: u8,\nwanted: u8,", 2);
        let cursor = Position::new(1, 11);
        let ask = |engine: &mut PointerEngine| engine.predict("a.rs", cursor, TriggerKind::Diagnostics).unwrap();
        assert_eq!(ask(&mut engine).action, PredictionAction::Keep);
        engine.did_update_diagnostics("b.rs", vec![error_at(1, "missing field `wanted`")]);
        let offered = ask(&mut engine);
        let PredictionAction::Jump { target } = &offered.action else { panic!("{offered:?}") };
        assert_eq!((target.uri.as_str(), target.position.line), ("b.rs", 1));
        engine.record_feedback(&offered.id, FeedbackOutcome::Rejected);
        assert_eq!(ask(&mut engine).action, PredictionAction::Keep);
    }

    #[test]
    fn what_the_last_edit_broke_comes_before_what_is_left_from_earlier() {
        let mut engine = engine("never asked", "a: u8,");
        for name in ["b.rs", "c.rs", "d.rs"] {
            engine.did_open(name.into(), "rust".into(), "fn b() {\n    make(Thing)\n}", 1);
        }
        engine.did_change("d.rs", "fn earlier_one() {\n    make(Thing)\n}", 2);
        engine.did_change("a.rs", "a: u8,\nwanted: u8,", 2);
        engine.did_update_diagnostics("b.rs", vec![error_at(1, "cannot find `earlier_one`")]);
        engine.did_update_diagnostics("c.rs", vec![error_at(1, "missing field `wanted`")]);
        let offered = engine.predict("a.rs", Position::new(1, 11), TriggerKind::Diagnostics).unwrap();
        let PredictionAction::Jump { target } = &offered.action else { panic!("{offered:?}") };
        assert_eq!(target.uri, "c.rs");
    }

    #[test]
    fn a_sentence_is_not_finished_for_them_unless_they_ask() {
        let reply = "<|marker_1|>\nI met with the team and we agreed on a plan for the year.\n<|marker_2|>";
        let mut engine = engine(reply, "");
        engine.did_open("notes.md".into(), "markdown".into(), "", 1);
        engine.did_change("notes.md", "I met with the team and ", 2);
        let ask = |engine: &mut PointerEngine, trigger| engine.predict("notes.md", Position::new(0, 24), trigger).unwrap();
        assert_eq!(ask(&mut engine, TriggerKind::Automatic).action, PredictionAction::Keep);
        let ctx = engine.build_context("notes.md", Position::new(0, 24), TriggerKind::Automatic).unwrap();
        assert!(ctx.changed_symbols.is_empty(), "{:?}", ctx.changed_symbols);
        assert!(matches!(ask(&mut engine, TriggerKind::Explicit).action, PredictionAction::Edit { .. }));
    }

    #[test]
    fn after_one_repair_comes_the_next_of_the_same_kind() {
        let mut engine = engine("never asked", "struct Props {\n    label: u8,\n}");
        let made = |f: &str| format!("fn {f}() {{\n    Props {{\n        label: 1,\n    }}\n}}");
        engine.did_open("b.rs".into(), "rust".into(), &made("b"), 1);
        engine.did_open("d.rs".into(), "rust".into(), &made("d"), 1);
        engine.did_open("c.rs".into(), "rust".into(), "fn old_name() {\n    make(Thing)\n}", 1);
        engine.did_change("c.rs", "fn earlier_one() {\n    make(Thing)\n}", 2);
        engine.did_change("a.rs", "struct Props {\n    label: u8,\n    wanted: u8,\n}", 2);
        engine.did_change("b.rs", "fn b() {\n    Props {\n        label: 1,\n        wanted: 2,\n    }\n}", 2);
        engine.did_open("e.rs".into(), "rust".into(), "x", 1);
        engine.did_update_diagnostics("e.rs", vec![error_at(0, "cannot find `earlier_one`")]);
        let offered = engine.predict("b.rs", Position::new(3, 18), TriggerKind::Diagnostics).unwrap();
        let PredictionAction::Jump { target } = &offered.action else { panic!("{offered:?}") };
        assert_eq!((target.uri.as_str(), target.position.line), ("d.rs", 1));
    }

    #[test]
    fn an_error_in_a_line_the_user_just_wrote_is_not_news_to_them() {
        let mut engine = engine("never asked", "one();\n");
        engine.did_open("b.rs".into(), "rust".into(), "fn b() {\n}\n", 1);
        engine.did_change("b.rs", "fn b() {\n    not_there_yet();\n}\n", 2);
        engine.did_update_diagnostics("b.rs", vec![error_at(1, "cannot find `not_there_yet`")]);
        engine.did_change("a.rs", "one();\nlet unrelated = 1;", 2);
        let cursor = Position::new(1, 18);
        let ask = |engine: &mut PointerEngine| engine.predict("a.rs", cursor, TriggerKind::Diagnostics).unwrap();
        assert_eq!(ask(&mut engine).action, PredictionAction::Keep);
        // Until something they change later is what breaks it.
        engine.did_update_diagnostics("b.rs", vec![error_at(1, "expected `unrelated`")]);
        assert!(matches!(ask(&mut engine).action, PredictionAction::Jump { .. }));
    }

    #[test]
    fn undoing_an_accepted_suggestion_turns_it_down() {
        let mut engine = engine(TOTAL, "let total = c");
        let at = Position::new(0, 13);
        let shown = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        type_text(&mut engine, "let total = compute(items);", 2);
        engine.record_feedback(&shown.id, FeedbackOutcome::Accepted);
        type_text(&mut engine, "let total = c", 3);

        let again = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        assert_eq!(again.action, PredictionAction::Keep);
        let prompt = engine.prepare_prediction("a.rs", at, TriggerKind::Automatic).unwrap().prompt.prompt;
        assert!(prompt.contains("Turned Down"));
        assert_eq!(engine.trajectories.last().unwrap().outcome, FeedbackOutcome::Rejected);
        assert_eq!((engine.calibrator.accepted_count, engine.calibrator.rejected_count), (0, 1));
        assert!(inserted(&engine.predict("a.rs", at, TriggerKind::Explicit).unwrap()).is_some());
    }

    #[test]
    fn deleting_what_the_user_typed_out_themselves_turns_nothing_down() {
        let mut engine = engine(TOTAL, "let total = c");
        engine.predict("a.rs", Position::new(0, 13), TriggerKind::Automatic).unwrap();
        type_text(&mut engine, "let total = compute(items);", 2);
        let cursor = type_text(&mut engine, "let total = compute(items)", 3);
        let shown = engine.predict("a.rs", cursor, TriggerKind::Automatic).unwrap();
        assert_eq!(inserted(&shown), Some(";"));
    }

    #[test]
    fn the_model_hears_what_was_turned_down_here_for_a_while() {
        let mut engine = engine(TOTAL, "let total = c");
        let at = Position::new(0, 13);
        let shown = engine.predict("a.rs", at, TriggerKind::Automatic).unwrap();
        engine.record_feedback(&shown.id, FeedbackOutcome::Rejected);
        let prompt = |engine: &PointerEngine| engine.prepare_prediction("a.rs", at, TriggerKind::Automatic).unwrap().prompt.prompt;
        assert!(prompt(&engine).contains("Turned Down"));
        assert!(prompt(&engine).contains("let total = compute(items);"));
        for version in 2..70 {
            engine.did_change("a.rs", &format!("let total = c{version}"), version);
        }
        assert!(!prompt(&engine).contains("Turned Down"));
    }

    /// A project whose files are all still to be written, apart from `main.go`.
    fn top_down(reply: &'static str) -> (PointerEngine, Position) {
        let root = std::env::temp_dir().join(format!("pointer-top-down-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("go.mod"), "module todo\n").unwrap();
        let mut engine = PointerEngine::new(Arc::new(Canned(reply)), EngineConfig::default());
        engine.index_workspace(&root);
        std::fs::remove_dir_all(&root).unwrap();
        engine.did_open("main.go".into(), "go".into(), "", 1);
        engine.did_change("main.go", MAIN_GO, 2);
        (engine, Position::new(11, 15))
    }

    const MAIN_GO: &str = "package main\n\nimport (\n\t\"todo/api\"\n\t\"todo/config\"\n\t\"todo/store\"\n)\n\nfunc main() {\n\tcfg := config.Load()\n\ts := store.Open(cfg.Path)\n\tapi.Serve(s)()\n}\n";

    fn jump(prediction: &Prediction) -> Option<(&str, bool)> {
        match &prediction.action {
            PredictionAction::Jump { target } => Some((target.uri.as_str(), target.is_new)),
            _ => None,
        }
    }

    #[test]
    fn another_project_keeps_the_latest_edits_under_new_names() {
        let folder = std::env::temp_dir().join(format!("pointer-two-projects-{}", std::process::id()));
        let (api, web) = (folder.join("api"), folder.join("web"));
        for root in [&api, &web] {
            std::fs::create_dir_all(root).unwrap();
        }
        std::fs::write(web.join("a.ts"), "export const port = 1;\n").unwrap();
        let mut engine = engine("<|marker_1|><|marker_1|>", "let total = c");
        engine.start_project(&api);
        let left_over = engine.prepare_prediction("a.rs", Position::new(0, 0), TriggerKind::Automatic).unwrap();
        engine.did_open("main.go".into(), "go".into(), "package main\n", 1);
        engine.did_change("main.go", "package main\n\nfunc main() { store.Open() }\n", 2);

        engine.index_workspace(&web);
        assert!(engine.is_outdated(&left_over));
        engine.did_open("a.ts".into(), "typescript".into(), "export const port = 1;\n", 1);
        let there = api.join("main.go").to_string_lossy().into_owned();
        let prepared = engine.prepare_prediction("a.ts", Position::new(0, 0), TriggerKind::Automatic).unwrap();
        assert_eq!(prepared.ctx.recent_edits[0].uri, there);
        // Its own files are out of sight now, so nothing says that `store` is missing.
        assert!(engine.workspace().missing("a.ts", true, &engine.history).is_empty());

        engine.start_project(&api);
        let back = engine.prepare_prediction("main.go", Position::new(2, 0), TriggerKind::Automatic).unwrap();
        assert_eq!(back.ctx.recent_edits[0].uri, "main.go");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn tab_leads_from_one_missing_file_to_the_next() {
        let (mut engine, end) = top_down("<|marker_1|>\npackage config\n\nfunc Load() int { return 1 }\n<|marker_2|>");
        // While the last line is still being typed, there is nothing to point out.
        let half = MAIN_GO.replace("Serve(s)()", "Serve(s)(");
        engine.did_change("main.go", &half, 3);
        assert!(engine.predict("main.go", Position::new(11, 13), TriggerKind::Diagnostics).unwrap().action == PredictionAction::Keep);
        engine.did_change("main.go", MAIN_GO, 4);
        let offered = engine.predict("main.go", end, TriggerKind::Diagnostics).unwrap();
        assert_eq!(jump(&offered), Some(("config/config.go", true)));
        // What is there is ready before they get there.
        let (target, prepared) = engine.prepare_prefetch().unwrap();
        assert!(prepared.prompt.prompt.contains("cfg := config.Load()"), "{}", prepared.prompt.prompt);
        assert!(prepared.prompt.max_tokens > 1_000);
        let (completion, _) = prepared.execute().unwrap();
        assert!(engine.finalize_prefetch(target, prepared, completion));

        engine.record_feedback(&offered.id, FeedbackOutcome::Accepted);
        engine.did_open("config/config.go".into(), "go".into(), "", 1);
        let draft = engine.predict("config/config.go", Position::new(0, 0), TriggerKind::Automatic).unwrap();
        assert!(draft.from_cache);
        assert_eq!(inserted(&draft), Some("package config\n\nfunc Load() int { return 1 }\n"));
        let PredictionAction::Edit { next_jump: Some(next), .. } = &draft.action else { panic!("{draft:?}") };
        assert_eq!((next.uri.as_str(), next.is_new), ("store/store.go", true));

        engine.did_change("config/config.go", inserted(&draft).unwrap(), 2);
        engine.record_feedback(&draft.id, FeedbackOutcome::Accepted);
        let next = engine.predict("config/config.go", Position::new(3, 0), TriggerKind::AfterAccept).unwrap();
        assert_eq!(jump(&next), Some(("store/store.go", true)));
    }

    #[test]
    fn what_is_missing_is_offered_only_for_code_that_was_just_written_unless_they_ask() {
        let (mut engine, end) = top_down("never asked");
        engine.did_close("main.go");
        engine.did_open("main.go".into(), "go".into(), MAIN_GO, 1);
        let ask = |engine: &mut PointerEngine, trigger| engine.predict("main.go", end, trigger).unwrap();
        assert_eq!(jump(&ask(&mut engine, TriggerKind::Diagnostics)), None);
        let asked = ask(&mut engine, TriggerKind::Missing);
        assert_eq!(jump(&asked), Some(("config/config.go", true)));
        // A dismissed offer stays away until they ask again.
        engine.did_change("main.go", &MAIN_GO.replace("cfg", "conf"), 2);
        engine.record_feedback(&asked.id, FeedbackOutcome::Rejected);
        assert_eq!(jump(&engine.predict("main.go", Position::new(10, 27), TriggerKind::Diagnostics).unwrap()), None);
        assert!(jump(&ask(&mut engine, TriggerKind::Missing)).is_some());
    }

    #[test]
    fn a_line_is_finished_first_and_the_lines_below_it_are_the_next_step() {
        let mut engine = engine("<|marker_1|>\nlet total = compute(items);\nprint(total);\nlog();\n<|marker_2|>", "let total = c()");
        let cursor = Position::new(0, 13);
        let first = engine.predict("a.rs", cursor, TriggerKind::Automatic).unwrap();
        // It takes the bracket with it that the editor put behind the cursor.
        assert_eq!((inserted(&first), first.has_more), (Some("ompute(items);"), true));
        assert!(engine.prepare_prefetch().is_none(), "the rest is there already");
        engine.did_change("a.rs", "let total = compute(items);", 2);
        engine.record_feedback(&first.id, FeedbackOutcome::Accepted);
        let second = engine.predict("a.rs", Position::new(0, 27), TriggerKind::AfterAccept).unwrap();
        assert_eq!((inserted(&second), second.has_more), (Some("\nprint(total);\nlog();"), false));

        // So are changes further down that came with it.
        let changes = "<|marker_1|>\nlet total = compute(items);\n<|marker_2|>\n<|marker_3|>\nprint(total);\n<|marker_4|>";
        let mut both = self::engine(changes, "let total = \nkeep();\nprint(1);");
        let first = both.predict("a.rs", Position::new(0, 12), TriggerKind::Automatic).unwrap();
        assert_eq!((inserted(&first), first.has_more), (Some("compute(items);"), true));
        both.did_change("a.rs", "let total = compute(items);\nkeep();\nprint(1);", 2);
        both.record_feedback(&first.id, FeedbackOutcome::Accepted);
        let second = both.predict("a.rs", Position::new(0, 27), TriggerKind::AfterAccept).unwrap();
        assert_eq!((inserted(&second), second.from_cache), (Some("total"), true));

        // Someone who asks sees all of it, and a block stays in one piece.
        engine.did_change("a.rs", "let total = c()", 3);
        let asked = engine.predict("a.rs", cursor, TriggerKind::Explicit).unwrap();
        assert!(inserted(&asked).unwrap().ends_with("log();"), "{asked:?}");
        let mut engine = self::engine("<|marker_1|>\nif ready {\n    go();\n} else {\n    wait();\n}\nlater();\n<|marker_2|>", "if re");
        let block = engine.predict("a.rs", Position::new(0, 5), TriggerKind::Automatic).unwrap();
        assert_eq!(inserted(&block), Some("ady {\n    go();\n} else {\n    wait();\n}"));
    }

    #[test]
    fn a_file_that_lacks_several_functions_gets_them_one_by_one() {
        const MAIN: &str = "package main\n\nfunc main() {\n\tlinks := readLinks()\n\tprintReport(links)\n}\n";
        const READ: &str = "func readLinks() []string {\n\treturn nil\n}";
        const PRINT: &str = "// printReport is last.\nfunc printReport(links []string) {\n}";
        let reply: &'static str = format!("<|marker_1|>\n// Prints links.\npackage main\n<|marker_2|>\n<|marker_6|>\n}}\n\n{READ}\n\n{PRINT}\n<|marker_7|>").leak();
        let mut engine = PointerEngine::new(Arc::new(Canned(reply)), EngineConfig::default());
        engine.did_open("main.go".into(), "go".into(), "", 1);
        engine.did_change("main.go", MAIN, 2);
        let end = Position::new(5, 1);
        let prompt = engine.prepare_prediction("main.go", end, TriggerKind::Automatic).unwrap().prompt.prompt;
        assert!(prompt.contains("already uses `readLinks`, which") && prompt.contains("`printReport` come after it"), "{prompt}");

        // Asking for what is missing does the same as waiting for it.
        let first = engine.predict("main.go", end, TriggerKind::Missing).unwrap();
        let made = |engine: &PointerEngine, prediction: &Prediction| {
            let PredictionAction::Edit { edits, .. } = &prediction.action else { panic!("{prediction:?}") };
            apply_all(&engine.text_of("main.go"), edits).join("\n")
        };
        let text = made(&engine, &first);
        assert_eq!((text.as_str(), first.has_more), (&*format!("// Prints links.\n{MAIN}\n{READ}\n"), true));
        engine.did_change("main.go", &text, 3);
        engine.record_feedback(&first.id, FeedbackOutcome::Accepted);
        let second = engine.predict("main.go", Position::new(10, 1), TriggerKind::AfterAccept).unwrap();
        assert_eq!((made(&engine, &second), second.has_more), (format!("{text}\n{PRINT}\n"), false));
    }

    #[test]
    fn a_new_function_that_comes_with_another_change_is_the_next_step() {
        let text = "fn is_same(a: &str, b: &str) -> bool {\n    a == b\n}\n";
        let reply = "<|marker_2|>\n    unescape(a) == b\n}\n\n/// Without braces.\nfn unescape(text: &str) -> String {\n    text.replace('{', \"\")\n}\n<|marker_4|>";
        let mut engine = engine(reply, text);
        let first = engine.predict("a.rs", Position::new(1, 10), TriggerKind::Automatic).unwrap();
        let PredictionAction::Edit { edits, next_jump: Some(next), .. } = &first.action else { panic!("{first:?}") };
        assert_eq!(apply_all(&engine.text_of("a.rs"), edits).join("\n"), text.replace("a ==", "unescape(a) =="));
        assert_eq!((next.position.line, next.reason.as_deref()), (2, Some("write `unescape`")));
        assert!(engine.prepare_prefetch().is_none(), "that is there already");

        engine.did_change("a.rs", &text.replace("a ==", "unescape(a) =="), 2);
        engine.record_feedback(&first.id, FeedbackOutcome::Accepted);
        let offered = engine.predict("a.rs", Position::new(1, 20), TriggerKind::AfterAccept).unwrap();
        assert_eq!(jump(&offered), Some(("a.rs", false)));
        engine.record_feedback(&offered.id, FeedbackOutcome::Accepted);
        let second = engine.predict("a.rs", Position::new(2, 1), TriggerKind::Automatic).unwrap();
        assert!(second.from_cache && inserted(&second).is_some_and(|text| text.contains("fn unescape(")), "{second:?}");
    }

    fn error(line: usize, message: &str) -> Diagnostic {
        let range = crate::types::Range::empty_at(Position::new(line, 1));
        Diagnostic { range, severity: crate::types::DiagnosticSeverity::Error, message: message.into(), code: None }
    }

    /// Go where `offered` leads, and write `text` there.
    fn write_there(engine: &mut PointerEngine, offered: &Prediction, text: &str) -> Position {
        let (uri, is_new) = jump(offered).map(|(uri, is_new)| (uri.to_owned(), is_new)).unwrap();
        engine.record_feedback(&offered.id, FeedbackOutcome::Accepted);
        if is_new {
            engine.did_open(uri.clone(), "go".into(), "", 1);
        }
        engine.did_change(&uri, text, 2);
        let last = text.lines().count() - 1;
        Position::new(last, text.lines().last().unwrap().chars().count())
    }

    #[test]
    fn errors_of_the_language_server_do_not_get_in_the_way_of_what_is_missing() {
        let (mut engine, end) = top_down("<|marker_1|><|marker_1|>");
        let absent = |line, name: &str| {
            error(line, &format!("could not import todo/{name} (no required module provides package \"todo/{name}\")"))
        };
        engine.did_update_diagnostics("main.go", vec![absent(3, "api"), absent(4, "config"), absent(5, "store")]);
        let offered = engine.predict("main.go", end, TriggerKind::Diagnostics).unwrap();
        assert_eq!(jump(&offered), Some(("config/config.go", true)));
        let at = write_there(&mut engine, &offered, "package config\n\nfunc Load() Config {}");
        // The errors are those from before.
        let offered = engine.predict("config/config.go", at, TriggerKind::AfterAccept).unwrap();
        assert_eq!(jump(&offered), Some(("store/store.go", true)));
        let at = write_there(&mut engine, &offered, "package store\n\nfunc Open(path string) *Store {}");
        engine.did_update_diagnostics("main.go", vec![absent(3, "api")]);
        let offered = engine.predict("store/store.go", at, TriggerKind::Diagnostics).unwrap();
        assert_eq!(jump(&offered), Some(("api/api.go", true)));
        let at = write_there(&mut engine, &offered, "package api\n\nfunc Serve(s *store.Store) func() {}");
        let done = engine.predict("api/api.go", at, TriggerKind::AfterAccept).unwrap();
        assert_eq!(done.action, PredictionAction::Keep, "the import of api is fine now");
        // Something else is wrong with it, or a library isn't there.
        let library = "could not import modernc.org/sqlite (no required module provides package \"modernc.org/sqlite\")";
        engine.did_update_diagnostics("store/store.go", vec![error(0, library)]);
        assert!(!engine.predict("api/api.go", at, TriggerKind::Diagnostics).is_ok_and(|p| jump(&p).is_some()));
    }

    #[test]
    fn a_no_to_writing_something_holds_until_more_is_missing() {
        let (mut engine, _) = top_down("never asked");
        let early = "package main\n\nimport (\n\t\"todo/config\"\n)\n\nfunc main() {\n\tcfg := config.Load()\n}\n";
        engine.did_change("main.go", early, 3);
        let ask = |engine: &mut PointerEngine, line, column| {
            engine.predict("main.go", Position::new(line, column), TriggerKind::Diagnostics).unwrap()
        };
        let offered = ask(&mut engine, 7, 21);
        assert_eq!(jump(&offered), Some(("config/config.go", true)));
        engine.record_feedback(&offered.id, FeedbackOutcome::Rejected);
        engine.did_change("main.go", &early.replace("Load()\n", "Load()\n\tuse(cfg)\n"), 4);
        assert_eq!(jump(&ask(&mut engine, 8, 9)).map(|(uri, _)| uri), None);
        // Their code needs two more files now. One is on offer, and going there brings back the first.
        engine.did_change("main.go", MAIN_GO, 5);
        let offered = ask(&mut engine, 11, 15);
        assert_eq!(jump(&offered), Some(("store/store.go", true)));
        write_there(&mut engine, &offered, "package store\n\nfunc Open(path string) *Store {}");
        assert_eq!(jump(&ask(&mut engine, 11, 15)), Some(("config/config.go", true)));
    }

    #[test]
    fn tab_leads_to_code_that_was_just_left_out_and_not_to_old_notes() {
        const OLD: &str = "package main\n\nfunc stop() {\n\tpanic(\"not implemented\")\n}\n";
        let mut engine = PointerEngine::new(Arc::new(Canned("<|marker_1|><|marker_1|>")), EngineConfig::default());
        engine.did_open("main.go".into(), "go".into(), OLD, 1);
        let text = format!("{OLD}\nfunc main() {{\n\tcfg := load()\n\trun(cfg)\n}}\n\nfunc load() int {{\n\t// TODO: read PORT\n}}\n\nfunc run(port int) {{}}");
        engine.did_change("main.go", &text, 2);
        let end = Position::new(15, 21);
        engine.did_move_cursor("main.go", end);
        let reasons = |prediction: &Prediction| match &prediction.action {
            PredictionAction::Jump { target } => (target.position.line, target.reason.clone().unwrap()),
            other => panic!("{other:?}"),
        };
        let offer = engine.predict("main.go", end, TriggerKind::Automatic).unwrap();
        assert_eq!(reasons(&offer), (12, "fill in: read PORT".to_owned()));

        // Once there, the model hears that it is wanted now. Passing by says nothing.
        let there = Position::new(12, 19);
        let is_told = |engine: &mut PointerEngine| {
            engine.prepare_prediction("main.go", there, TriggerKind::Automatic).unwrap().prompt.prompt.contains("### To Fill In")
        };
        assert!(!is_told(&mut engine));
        engine.record_feedback(&offer.id, FeedbackOutcome::Accepted);
        assert!(is_told(&mut engine));

        // Left as it was, it isn't offered again. Only someone who asks hears about the old one.
        engine.did_move_cursor("main.go", end);
        assert_eq!(engine.predict("main.go", end, TriggerKind::Automatic).unwrap().action, PredictionAction::Keep);
        let asked = engine.predict("main.go", end, TriggerKind::Missing).unwrap();
        assert_eq!(reasons(&asked), (3, "fill in `stop`".to_owned()));
    }

    #[test]
    fn a_goal_is_in_every_prompt_and_gets_a_new_file_written() {
        let mut engine = engine("<|marker_1|>\npackage main\n\nfunc main() {}\n<|marker_2|>", "let total = c");
        let prompt = |engine: &mut PointerEngine, uri: &str| {
            engine.prepare_prediction(uri, Position::new(0, 0), TriggerKind::Automatic).unwrap().prompt.prompt
        };
        engine.did_open("main.go".into(), "go".into(), "", 1);
        let before = prompt(&mut engine, "main.go");
        assert!(!before.contains("Goal") && !before.contains("To Write"), "{before}");

        engine.set_goal(Some(" A todo server in Go.\n"));
        assert!(prompt(&mut engine, "a.rs").starts_with("### Goal\n"));
        let told = prompt(&mut engine, "main.go");
        assert!(told.contains("<goal>\nA todo server in Go.\n</goal>") && told.contains("main.go is new and empty"), "{told}");
        let draft = engine.predict("main.go", Position::new(0, 0), TriggerKind::Automatic).unwrap();
        assert_eq!(inserted(&draft), Some("package main\n\nfunc main() {}\n"));

        // An answer that was made for another goal is not used again.
        assert!(engine.try_fast_predict("main.go", Position::new(0, 0), TriggerKind::Automatic).is_some());
        engine.set_goal(Some("A todo page in the browser."));
        assert!(engine.try_fast_predict("main.go", Position::new(0, 0), TriggerKind::Automatic).is_none());
        engine.did_open("notes.txt".into(), "plaintext".into(), "", 1);
        assert!(!prompt(&mut engine, "notes.txt").contains("To Write"));
        engine.set_goal(Some(" "));
        assert_eq!(prompt(&mut engine, "main.go"), before);

        // Nor is a file written again that they have just emptied.
        engine.set_goal(Some("A todo server in Go."));
        engine.did_open("old.go".into(), "go".into(), "package old", 1);
        engine.did_change("old.go", "", 2);
        assert!(!prompt(&mut engine, "old.go").contains("To Write"));
    }

    #[test]
    fn a_draft_for_code_that_has_changed_since_is_not_used() {
        let (mut engine, end) = top_down("<|marker_1|>\npackage config\n<|marker_2|>");
        let offered = engine.predict("main.go", end, TriggerKind::Diagnostics).unwrap();
        let (target, prepared) = engine.prepare_prefetch().unwrap();
        let (completion, _) = prepared.execute().unwrap();
        assert!(engine.finalize_prefetch(target, prepared, completion));
        // Tidying up makes no difference to it.
        engine.did_change("main.go", &MAIN_GO.replace("\n}", "\n\n}"), 3);
        engine.record_feedback(&offered.id, FeedbackOutcome::Accepted);
        engine.did_open("config/config.go".into(), "go".into(), "", 1);
        let mut other = engine.cache.clone();
        let start = Position::new(0, 0);
        assert!(engine.try_fast_predict("config/config.go", start, TriggerKind::Automatic).is_some());
        std::mem::swap(&mut engine.cache, &mut other);
        engine.did_change("main.go", &MAIN_GO.replace("cfg.Path", "cfg.Driver"), 4);
        assert_eq!(engine.try_fast_predict("config/config.go", start, TriggerKind::Automatic), None);
    }

    #[test]
    fn saving_a_file_says_that_the_user_is_done_there() {
        let (mut engine, _) = top_down("never asked");
        let inside = Position::new(11, 12);
        let ask = |engine: &mut PointerEngine| engine.predict("main.go", inside, TriggerKind::Diagnostics).unwrap();
        assert_eq!(jump(&ask(&mut engine)), None, "they are in the middle of a line");
        engine.did_save("main.go");
        assert_eq!(jump(&ask(&mut engine)), Some(("config/config.go", true)));
        engine.did_change("main.go", &MAIN_GO.replace("Serve(s)", "Serve(st)"), 3);
        assert_eq!(jump(&ask(&mut engine)), None);
        // A formatter may add a last line, and the cursor ends up on it.
        let last = engine.predict("main.go", Position::new(13, 0), TriggerKind::Diagnostics).unwrap();
        assert_eq!(jump(&last), Some(("config/config.go", true)));
    }

    #[test]
    fn an_error_about_half_a_line_is_over_once_the_line_is_done() {
        let filler = "\n// filler".repeat(60);
        let (mut engine, _) = top_down("<|marker_1|><|marker_1|>");
        engine.did_change("main.go", "package main\n\nimport (\n\t\"todo/config\"", 3);
        engine.did_update_diagnostics("main.go", vec![error(3, "expected ')', found 'EOF'")]);
        let done = format!("package main\n\nimport (\n\t\"todo/config\"\n)\n{filler}\n\nfunc main() {{\n\tcfg := config.Load()\n}}");
        engine.did_change("main.go", &done, 4);
        let end = Position::new(done.lines().count() - 1, 1);
        let offered = engine.predict("main.go", end, TriggerKind::Automatic).unwrap();
        assert_eq!(jump(&offered).map(|(uri, _)| uri), Some("config/config.go"));
    }

    #[test]
    fn a_jump_to_an_error_ends_with_the_error() {
        let text = "fn compute(items: u8) {}\nfn a() {}\n";
        let mut engine = engine("never asked", text);
        engine.did_open("b.rs".into(), "rust".into(), "fn b() {\n    let f = 1;\n}\n", 1);
        engine.did_change("a.rs", &text.replace("items: u8", "items: u8, more: u8"), 2);
        let ask = |engine: &mut PointerEngine| engine.predict("a.rs", Position::new(0, 34), TriggerKind::Diagnostics).unwrap();
        engine.did_update_diagnostics("b.rs", vec![error(1, "`compute` takes 2 arguments")]);
        let first = ask(&mut engine);
        assert_eq!(jump(&first), Some(("b.rs", false)));
        engine.did_update_diagnostics("b.rs", Vec::new());
        assert_eq!(jump(&ask(&mut engine)), None);
        engine.did_update_diagnostics("b.rs", vec![error(1, "`compute` takes 2 arguments")]);
        let again = ask(&mut engine);
        assert_eq!(jump(&again), Some(("b.rs", false)));
        engine.record_feedback(&again.id, FeedbackOutcome::Rejected);
        engine.did_change("a.rs", &text.replace("items: u8", "items: u8, most: u8"), 3);
        assert_eq!(jump(&ask(&mut engine)), None, "they said no to that place");
    }

    #[test]
    fn errors_that_are_sent_again_are_no_news() {
        let (mut engine, end) = top_down("<|marker_1|><|marker_1|>");
        let absent = || vec![error(3, "Cannot find module 'todo/api'"), error(4, "undefined: config.Load")];
        engine.did_update_diagnostics("main.go", absent());
        let offered = engine.predict("main.go", end, TriggerKind::Diagnostics).unwrap();
        let at = write_there(&mut engine, &offered, "package config\n\nfunc Load() Config {}");
        engine.did_update_diagnostics("main.go", absent());
        assert_eq!(jump(&engine.predict("config/config.go", at, TriggerKind::Diagnostics).unwrap()), Some(("store/store.go", true)));
        assert!(!engine.workspace.has_error_at("main.go", 4, &engine.history));
    }

    #[test]
    fn a_place_that_was_left_as_it_was_is_not_offered_again() {
        let text = "fn compute(items: u8) {}\nfn a() {}\n";
        let mut engine = engine("never asked", text);
        engine.did_open("b.rs".into(), "rust".into(), "fn b() {\n    let f = 1;\n\n\n\n\n    let g = 2;\n}\n", 1);
        engine.did_change("a.rs", &text.replace("items: u8", "items: u8, more: u8"), 2);
        engine.did_update_diagnostics("b.rs", vec![error(1, "`compute` is wrong"), error(6, "`compute` is off")]);
        let ask = |engine: &mut PointerEngine| engine.predict("a.rs", Position::new(0, 34), TriggerKind::Diagnostics).unwrap();
        let line = |prediction: &Prediction| match &prediction.action {
            PredictionAction::Jump { target } => Some(target.position.line),
            _ => None,
        };
        for expected in [1, 6] {
            let offered = ask(&mut engine);
            assert_eq!(line(&offered), Some(expected));
            engine.record_feedback(&offered.id, FeedbackOutcome::Accepted);
        }
        assert_eq!(line(&ask(&mut engine)), None);
        engine.did_change("b.rs", "fn b() {\n    let f = 3;\n\n\n\n\n    let g = 2;\n}\n", 2);
        assert!(line(&ask(&mut engine)).is_some());
    }

    #[test]
    fn a_word_in_a_text_of_several_lines_is_no_use_of_a_name() {
        let filler = "\nfunc filler() {}".repeat(60);
        let table = "const table = `\nCREATE TABLE todos (\n\tdone BOOLEAN NOT NULL\n)`\n";
        let code = |name: &str| format!("package store\n\n{table}{filler}\n\nfunc isOpen() bool {{\n\t{name} := true\n\treturn {name}\n}}\n");
        let mut engine = engine("never asked", "");
        engine.did_open("store.go".into(), "go".into(), &code("done"), 1);
        engine.did_open("other.go".into(), "go".into(), &format!("package store\n\n{}", table.replace("table", "second")), 1);
        engine.did_change("store.go", &code("finished"), 2);
        let line = code("finished").lines().count() - 2;
        let ctx = engine.build_context("store.go", Position::new(line, 16), TriggerKind::AfterAccept).unwrap();
        assert_eq!(ctx.jump_candidates, []);
    }

    #[test]
    fn a_change_is_offered_where_the_same_code_is_left() {
        let mut engine = engine("never asked", "fn save_all() {}\nfn a() {\n    save_all(user_id, first_name);\n}\n");
        engine.did_open("b.rs".into(), "rust".into(), "fn b() {\n    if ready {\n        save_all(user_id, first_name);\n    }\n}\n", 1);
        engine.did_change("a.rs", "fn save_all() {}\nfn a() {\n    save_all(user_id, first_name, now);\n}\n", 2);
        let offered = engine.predict("a.rs", Position::new(2, 39), TriggerKind::Diagnostics).unwrap();
        let PredictionAction::Jump { target } = &offered.action else { panic!("{offered:?}") };
        assert_eq!((target.uri.as_str(), target.position), ("b.rs", Position::new(2, 8)));
        // Once it is done there, that was it.
        engine.did_change("b.rs", "fn b() {\n    if ready {\n        save_all(user_id, first_name, now);\n    }\n}\n", 2);
        let done = engine.predict("b.rs", Position::new(2, 43), TriggerKind::Diagnostics).unwrap();
        assert_eq!(done.action, PredictionAction::Keep);
    }

    #[test]
    fn a_variable_that_is_gone_matters_only_where_it_was() {
        let before = "fn a() {\n    let entry = one();\n    two(entry);\n}\n\nfn b(entry: u8) {\n    three(entry);\n}\n";
        let filler = "\nfn filler() {}".repeat(60);
        let mut engine = engine("never asked", &(before.to_owned() + &filler + "\nfn c(entry: u8) {\n    four(entry);\n}\n"));
        let now = before.replace("let entry", "let found").replace("two(entry)", "two(found)");
        engine.did_change("a.rs", &(now + &filler + "\nfn c(entry: u8) {\n    four(entry);\n}\n"), 2);
        let action = engine.predict("a.rs", Position::new(2, 15), TriggerKind::Diagnostics).unwrap().action;
        assert_eq!(action, PredictionAction::Keep);
    }
}
