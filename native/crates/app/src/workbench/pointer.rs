//! Native RSCode integration for Pointer (Next Edit Prediction & Cross-File Intent Inference).
//!
//! Embeds `pointer_core::PointerEngine` and `pointer_backends::BackendRegistry` directly into
//! RSCode's `Workbench`, feeding buffer edits, active file switches, and cursor movements into
//! the incremental diff & cross-file context graph, and surfacing predictions via RSCode's
//! native `InjectedText` ghost-text and view-zone layers.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{Context, Task, Window};
use pointer_backends::{BackendRegistry, PointerConfig};
use pointer_core::{
    EngineConfig, FeedbackOutcome, PartialAcceptGranularity, PointerEngine,
    Position as PointerPos, Prediction, PredictionAction, TriggerKind, TuningPatch,
};
use serde_json::{Value, json};

use super::Workbench;
use super::model_events::Cursor;
use crate::commands::Outcome;
use crate::editor::injected_text::{InjectedText, InjectionOwner, WrapWidth};
use crate::editor::{EditReason, Position, Reveal, Selection};

/// Debounce delay before automatic background prediction after typing.
const POINTER_DEBOUNCE: Duration = Duration::from_millis(90);

pub(super) struct PointerController {
    enabled: bool,
    engine: Arc<Mutex<PointerEngine>>,
    registry: BackendRegistry,
    active_prediction: Option<Prediction>,
    pending_task: Option<Task<()>>,
    zones: Vec<u32>,
}

impl PointerController {
    pub(super) fn new() -> Self {
        let cwd = std::env::current_dir().ok();
        let config = PointerConfig::load_default(cwd.as_deref());
        let registry = BackendRegistry::from_config(&config)
            .unwrap_or_else(|_| BackendRegistry::from_config(&PointerConfig::default()).expect("default config"));
        let mut engine = PointerEngine::new(registry.active(), EngineConfig::default());
        if let Some(root) = cwd {
            engine.index_workspace(&root);
        }
        Self {
            enabled: true,
            engine: Arc::new(Mutex::new(engine)),
            registry,
            active_prediction: None,
            pending_task: None,
            zones: Vec::new(),
        }
    }
}

impl Workbench {
    pub(super) fn register_pointer_commands(&mut self) {
        self.commands.register("pointer.trigger", |workbench, _, _, cx| {
            workbench.pointer_trigger(TriggerKind::Explicit, cx);
            Outcome::done()
        });
        self.commands.register("pointer.acceptOrJump", |workbench, _, window, cx| {
            workbench.pointer_accept_or_jump(window, cx);
            Outcome::done()
        });
        self.commands.register("pointer.acceptWord", |workbench, _, _, cx| {
            workbench.pointer_accept_partial(PartialAcceptGranularity::Word, cx);
            Outcome::done()
        });
        self.commands.register("pointer.acceptLine", |workbench, _, _, cx| {
            workbench.pointer_accept_partial(PartialAcceptGranularity::Line, cx);
            Outcome::done()
        });
        self.commands.register("pointer.configure", |workbench, args, _, _| {
            if let Some(raw) = args.first()
                && let Ok(patch) = serde_json::from_value::<TuningPatch>(raw.clone())
                && let Ok(mut engine) = workbench.pointer.engine.lock()
            {
                engine.apply_tuning(patch);
            }
            let status = workbench.pointer.engine.lock().ok().map(|e| e.status());
            Outcome::value(json!({ "status": status }))
        });
        self.commands.register("pointer.dismiss", |workbench, _, _, cx| {
            workbench.pointer_dismiss(true, cx);
            Outcome::done()
        });
        self.commands.register("pointer.toggle", |workbench, _, _, cx| {
            workbench.pointer.enabled = !workbench.pointer.enabled;
            if !workbench.pointer.enabled {
                workbench.pointer_dismiss(false, cx);
            }
            Outcome::value(json!({ "enabled": workbench.pointer.enabled }))
        });
        self.commands.register("pointer.switchBackend", |workbench, args, _, cx| {
            let Some(name) = args.first().and_then(Value::as_str) else {
                return Outcome::value(json!({
                    "active": workbench.pointer.registry.active_name(),
                    "available": workbench.pointer.registry.list(),
                }));
            };
            match workbench.pointer.registry.switch(name) {
                Ok(backend) => {
                    if let Ok(mut engine) = workbench.pointer.engine.lock() {
                        engine.set_backend(backend);
                    }
                    workbench.pointer_dismiss(false, cx);
                    Outcome::value(json!({
                        "active": workbench.pointer.registry.active_name(),
                        "available": workbench.pointer.registry.list(),
                    }))
                }
                Err(err) => Outcome::value(json!({ "error": err.to_string() })),
            }
        });
        self.commands.register("pointer.status", |workbench, _, _, _| {
            let status = workbench
                .pointer
                .engine
                .lock()
                .ok()
                .map(|engine| engine.status());
            Outcome::value(json!({
                "enabled": workbench.pointer.enabled,
                "status": status,
                "available_backends": workbench.pointer.registry.list(),
            }))
        });
    }

    pub(super) fn pointer_model_changed(&mut self, cx: &mut Context<Self>) {
        self.pointer_clear_preview(cx);
        let Some(editor) = self.editors.active() else { return };
        let doc = editor.document();
        let uri = doc.path.to_string_lossy().into_owned();
        let lang = doc.language_id.clone();
        let text = doc.lines.join("\n");
        let version = editor.text_model().version_id as u64;
        if let Ok(mut engine) = self.pointer.engine.lock() {
            engine.did_open(uri, lang, &text, version);
        }
    }

    pub(super) fn pointer_edited(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editors.active() else { return };
        let doc = editor.document();
        let uri = doc.path.to_string_lossy().into_owned();
        let text = doc.lines.join("\n");
        let version = editor.text_model().version_id as u64;
        let head = editor.selection().head;
        if let Ok(mut engine) = self.pointer.engine.lock() {
            engine.did_change(&uri, &text, version);
            engine.did_move_cursor(&uri, PointerPos::new(head.line, head.column));
        }
        if self.pointer.enabled {
            self.pointer_trigger(TriggerKind::Automatic, cx);
        }
    }

    pub(super) fn pointer_cursor_moved(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editors.active() else { return };
        let uri = editor.document().path.to_string_lossy().into_owned();
        let head = editor.selection().head;
        if let Ok(mut engine) = self.pointer.engine.lock() {
            engine.did_move_cursor(&uri, PointerPos::new(head.line, head.column));
        }
        if self.pointer.active_prediction.is_some() {
            self.pointer_dismiss(false, cx);
        }
    }

    pub(super) fn pointer_trigger(&mut self, trigger: TriggerKind, cx: &mut Context<Self>) {
        if !self.pointer.enabled {
            return;
        }
        let Some(editor) = self.editors.active() else { return };
        let model_id = editor.model_id;
        let version = editor.text_model().version_id as u64;
        let uri = editor.document().path.to_string_lossy().into_owned();
        let lang = editor.document().language_id.clone();
        let text = editor.document().lines.join("\n");
        let head = editor.selection().head;

        if let Ok(mut engine) = self.pointer.engine.lock() {
            engine.did_open(uri.clone(), lang, &text, version);
            engine.did_move_cursor(&uri, PointerPos::new(head.line, head.column));
        }

        let engine = Arc::clone(&self.pointer.engine);
        let delay = match trigger {
            TriggerKind::Explicit | TriggerKind::AfterAccept => Duration::ZERO,
            TriggerKind::Automatic | TriggerKind::CursorMove => POINTER_DEBOUNCE,
        };

        self.pointer.pending_task = Some(cx.spawn(async move |workbench, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let pos = PointerPos::new(head.line, head.column);
            let uri_bg = uri.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut guard = engine.lock().map_err(|_| anyhow::anyhow!("pointer mutex poisoned"))?;
                    guard.predict(&uri_bg, pos, trigger)
                })
                .await;

            let Ok(prediction) = result else { return };
            let _ = workbench.update(cx, |workbench, cx| {
                let still_current = workbench
                    .editors
                    .active()
                    .is_some_and(|e| e.model_id == model_id && e.text_model().version_id as u64 == version);
                if !still_current {
                    return;
                }
                workbench.pointer_apply_preview(prediction, cx);
            });
        }));
    }

    fn pointer_apply_preview(&mut self, prediction: Prediction, cx: &mut Context<Self>) {
        self.pointer_clear_preview(cx);
        if matches!(prediction.action, PredictionAction::Keep) {
            return;
        }

        let line_height = self.editors.viewport.line_height;
        let Some(editor) = self.editors.active_mut() else { return };
        let mut injections = Vec::new();

        match &prediction.action {
            PredictionAction::Edit { edits, next_jump, .. } => {
                if let Some(first_edit) = edits.first() {
                    let mut lines = first_edit.new_text.split('\n');
                    let first_line = lines.next().unwrap_or_default();
                    let start = Position::new(first_edit.range.start.line, first_edit.range.start.column);
                    injections.push(InjectedText {
                        position: start,
                        columns: first_line.chars().count() as f32,
                        content: first_line.into(),
                        wrap: WrapWidth::Chars,
                        owner: InjectionOwner::GhostText,
                        id: 0,
                        at_range_start: false,
                    });
                    let extra_count = lines.count() + usize::from(next_jump.is_some());
                    if extra_count > 0 && start.line < editor.document().lines.len() {
                        let line_end = editor.document().lines[start.line].chars().count();
                        let zone = editor.add_view_zone(
                            Some(Position::new(start.line, line_end)),
                            extra_count as f32 * line_height,
                        );
                        self.pointer.zones.push(zone);
                    }
                }
            }
            PredictionAction::Jump { target } => {
                let head = editor.selection().head;
                let line_end = editor
                    .document()
                    .lines
                    .get(head.line)
                    .map_or(head.column, |l| l.chars().count());
                let hint = format!(
                    "  ⇥ Tab -> {}:{}",
                    target.uri,
                    target.position.line + 1
                );
                injections.push(InjectedText {
                    position: Position::new(head.line, line_end),
                    columns: hint.chars().count() as f32,
                    content: hint.into(),
                    wrap: WrapWidth::Chars,
                    owner: InjectionOwner::GhostText,
                    id: 0,
                    at_range_start: false,
                });
            }
            PredictionAction::Keep => {}
        }

        editor.set_injected_text(InjectionOwner::GhostText, injections);
        self.pointer.active_prediction = Some(prediction);
        cx.notify();
    }

    pub(super) fn pointer_accept_or_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prediction) = self.pointer.active_prediction.take() else { return };
        self.pointer_clear_preview(cx);

        match &prediction.action {
            PredictionAction::Edit { edits, .. } => {
                if let Some(editor) = self.editors.active_mut() {
                    editor.push_undo_stop();
                    let raw_edits: Vec<_> = edits
                        .iter()
                        .map(|e| {
                            (
                                Position::new(e.range.start.line, e.range.start.column),
                                Position::new(e.range.end.line, e.range.end.column),
                                e.new_text.clone(),
                                false,
                            )
                        })
                        .collect();
                    let change = editor.execute_edits(raw_edits, None, EditReason::Unknown("pointer.accept"));
                    editor.push_undo_stop();
                    self.model_content_changed(
                        change,
                        Cursor {
                            moved: true,
                            source: "pointer.accept",
                            reveal: Reveal::All,
                        },
                        cx,
                    );
                }
                if let Ok(mut engine) = self.pointer.engine.lock() {
                    engine.record_feedback(&prediction.id, FeedbackOutcome::Accepted);
                }
                // Trigger Tab-Tab-Tab chained jump if one was predicted.
                self.pointer_trigger(TriggerKind::AfterAccept, cx);
            }
            PredictionAction::Jump { target } => {
                let current_uri = self
                    .editors
                    .active()
                    .map(|e| e.document().path.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if target.uri != current_uri {
                    self.open_file(PathBuf::from(&target.uri), false, window, cx);
                }
                if let Some(editor) = self.editors.active_mut() {
                    let line = target.position.line.min(editor.document().lines.len().saturating_sub(1));
                    let col = target
                        .position
                        .column
                        .min(editor.document().lines.get(line).map_or(0, |l| l.chars().count()));
                    editor.set_selections(vec![Selection::caret(Position::new(line, col))]);
                }
                if let Ok(mut engine) = self.pointer.engine.lock() {
                    engine.record_feedback(&prediction.id, FeedbackOutcome::Accepted);
                }
                self.pointer_trigger(TriggerKind::Automatic, cx);
            }
            PredictionAction::Keep => {}
        }
    }

    pub(super) fn pointer_accept_partial(&mut self, granularity: PartialAcceptGranularity, cx: &mut Context<Self>) {
        let Some(pred_id) = self.pointer.active_prediction.as_ref().map(|p| p.id.clone()) else { return };
        let partial = self
            .pointer
            .engine
            .lock()
            .ok()
            .and_then(|mut engine| engine.partial_accept(&pred_id, granularity));
        let Some((accepted_edit, remaining)) = partial else { return };
        self.pointer_clear_preview(cx);
        if let Some(editor) = self.editors.active_mut() {
            let raw = vec![(
                Position::new(accepted_edit.range.start.line, accepted_edit.range.start.column),
                Position::new(accepted_edit.range.end.line, accepted_edit.range.end.column),
                accepted_edit.new_text,
                false,
            )];
            let change = editor.execute_edits(raw, None, EditReason::Unknown("pointer.partialAccept"));
            self.model_content_changed(
                change,
                Cursor {
                    moved: true,
                    source: "pointer.partialAccept",
                    reveal: Reveal::All,
                },
                cx,
            );
        }
        if let Some(rem) = remaining {
            self.pointer_apply_preview(rem, cx);
        }
    }

    pub(super) fn pointer_dismiss(&mut self, rejected: bool, cx: &mut Context<Self>) {
        if let Some(pred) = self.pointer.active_prediction.take()
            && rejected
            && let Ok(mut engine) = self.pointer.engine.lock()
        {
            engine.record_feedback(&pred.id, FeedbackOutcome::Rejected);
        }
        self.pointer_clear_preview(cx);
    }

    fn pointer_clear_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(editor) = self.editors.active_mut() {
            for zone in std::mem::take(&mut self.pointer.zones) {
                editor.remove_view_zone(zone);
            }
            if self.inline_completions.ghosts.is_empty() {
                editor.set_injected_text(InjectionOwner::GhostText, Vec::new());
            }
        }
        cx.notify();
    }
}
