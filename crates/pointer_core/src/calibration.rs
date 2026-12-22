//! Online Adaptive Confidence Gate.
//!
//! Inspired by:
//! - Cursor's Online RL reward framing (`cursor.com/blog/tab-rl`): reward `+0.75` for
//!   accept, `-0.25` for reject, `0.0` for abstain -> optimal policy shows a suggestion
//!   iff `p(accept) >= threshold` (default `0.25`).
//! - GitHub Copilot's contextual filter (logistic acceptance predictor over editor features).
//!
//! Because Pointer supports arbitrary off-the-shelf backends (local models, OpenAI,
//! Copilot SDK, etc.) whose weights cannot be fine-tuned online, this lightweight
//! client-side logistic model adapts its weights via online SGD after every `Accepted`,
//! `PartialAccepted`, or `Rejected` event and can be persisted to disk.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::context::PredictionContext;
use crate::types::{FeedbackOutcome, PredictionAction, TriggerKind};

pub const NUM_FEATURES: usize = 8;

/// Feature vector extracted for a candidate prediction.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PredictionFeatures {
    pub values: [f32; NUM_FEATURES],
}

impl PredictionFeatures {
    pub fn extract(ctx: &PredictionContext, action: &PredictionAction, accept_ema: f32) -> Self {
        let is_explicit = matches!(ctx.trigger, TriggerKind::Explicit) as u8 as f32;
        let is_after_accept = matches!(ctx.trigger, TriggerKind::AfterAccept) as u8 as f32;
        let has_diagnostics = (!ctx.diagnostics.is_empty()) as u8 as f32;
        let has_recent_history = (!ctx.edit_trajectory.is_empty()) as u8 as f32;
        let has_cross_file = (!ctx.cross_file_snippets.is_empty()) as u8 as f32;

        let (is_jump, edit_size_norm) = match action {
            PredictionAction::Edit { edits, .. } => {
                let chars: usize = edits.iter().map(|e| e.new_text.len()).sum();
                (0.0, ((chars as f32) / 200.0).min(2.0))
            }
            PredictionAction::Jump { .. } => (1.0, 0.2),
            PredictionAction::Keep => (0.0, 0.0),
        };

        let at_line_end = ctx
            .editable_lines
            .get(ctx.cursor_in_editable.line)
            .is_some_and(|line| ctx.cursor_in_editable.column >= line.chars().count()) as u8 as f32;

        Self {
            values: [
                is_explicit,
                is_after_accept,
                has_diagnostics,
                has_recent_history,
                has_cross_file,
                is_jump,
                edit_size_norm,
                at_line_end * 0.5 + accept_ema * 0.5,
            ],
        }
    }
}

/// Online logistic acceptance calibrator.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OnlineCalibrator {
    pub weights: [f32; NUM_FEATURES],
    pub bias: f32,
    #[serde(default)]
    pub language_biases: HashMap<String, f32>,
    #[serde(default)]
    pub backend_biases: HashMap<String, f32>,
    #[serde(default)]
    pub consecutive_rejections: u32,
    /// Minimum predicted acceptance probability required to show an automatic suggestion.
    /// Default `0.25` matches Cursor's `+0.75 / -0.25` reward break-even point.
    pub threshold: f32,
    pub learning_rate: f32,
    pub accept_ema: f32,
    pub accepted_count: u64,
    pub rejected_count: u64,
    #[serde(skip)]
    pending_features: HashMap<String, (PredictionFeatures, String, String)>,
}

/// Explicit triggers, diagnostics, history, and cross-file cues boost confidence; very large edits
/// slightly reduce automatic confidence.
const PRIOR_WEIGHTS: [f32; 8] = [1.2, 0.7, 0.65, 0.5, 0.4, 0.2, -0.15, 0.5];
const PRIOR_BIAS: f32 = 0.25;

impl Default for OnlineCalibrator {
    fn default() -> Self {
        Self {
            weights: PRIOR_WEIGHTS,
            bias: PRIOR_BIAS,
            language_biases: HashMap::new(),
            backend_biases: HashMap::new(),
            consecutive_rejections: 0,
            threshold: 0.25,
            learning_rate: 0.25,
            accept_ema: 0.5,
            accepted_count: 0,
            rejected_count: 0,
            pending_features: HashMap::new(),
        }
    }
}

impl OnlineCalibrator {
    /// Score a candidate prediction and remember its features for subsequent feedback.
    pub fn score_and_track(
        &mut self,
        prediction_id: &str,
        ctx: &PredictionContext,
        action: &PredictionAction,
    ) -> f32 {
        self.score_and_track_with_backend(prediction_id, ctx, action, "")
    }

    /// Score a candidate prediction using both per-language and per-backend adaptive biases.
    pub fn score_and_track_with_backend(
        &mut self,
        prediction_id: &str,
        ctx: &PredictionContext,
        action: &PredictionAction,
        backend_name: &str,
    ) -> f32 {
        if matches!(action, PredictionAction::Keep) {
            return 0.0;
        }
        let features = PredictionFeatures::extract(ctx, action, self.accept_ema);
        let prob = self.predict_with_context(&features, &ctx.language_id, backend_name);
        if self.pending_features.len() > 64 {
            self.pending_features.clear();
        }
        self.pending_features.insert(
            prediction_id.to_owned(),
            (features, ctx.language_id.clone(), backend_name.to_owned()),
        );
        prob
    }

    /// A suggestion was held back. Hidden suggestions get no feedback, so without a slow way back
    /// a bad spell would silence them for good.
    pub fn record_held_back(&mut self) {
        const RECOVERY: f32 = 0.02;
        self.bias += RECOVERY * (PRIOR_BIAS - self.bias);
        for (weight, prior) in self.weights.iter_mut().zip(PRIOR_WEIGHTS) {
            *weight += RECOVERY * (prior - *weight);
        }
        for bias in self.language_biases.values_mut().chain(self.backend_biases.values_mut()) {
            *bias -= RECOVERY * *bias;
        }
    }

    /// Whether a suggestion with `confidence` should be shown for `trigger`.
    /// Explicit user requests always bypass the gate. After 3+ consecutive rejections,
    /// temporarily raise the automatic threshold by `+0.15` to give the user breathing room.
    pub fn should_show(&self, confidence: f32, trigger: TriggerKind) -> bool {
        if matches!(trigger, TriggerKind::Explicit) {
            return true;
        }
        let effective_threshold = if self.consecutive_rejections >= 3 {
            (self.threshold + 0.15).min(0.85)
        } else {
            self.threshold
        };
        confidence >= effective_threshold
    }

    /// Update weights online from user feedback (`Accepted`, `PartialAccepted`, `Rejected`).
    pub fn record_feedback(&mut self, prediction_id: &str, outcome: FeedbackOutcome) {
        let target = match outcome {
            FeedbackOutcome::Accepted => {
                self.accepted_count += 1;
                self.consecutive_rejections = 0;
                self.accept_ema = 0.9 * self.accept_ema + 0.1;
                Some(1.0_f32)
            }
            FeedbackOutcome::PartialAccepted => {
                self.accepted_count += 1;
                self.consecutive_rejections = 0;
                self.accept_ema = 0.9 * self.accept_ema + 0.08;
                Some(0.8_f32)
            }
            FeedbackOutcome::Rejected => {
                self.rejected_count += 1;
                self.consecutive_rejections = self.consecutive_rejections.saturating_add(1);
                self.accept_ema *= 0.9;
                Some(0.0_f32)
            }
            FeedbackOutcome::Ignored => None,
        };

        // An ignored suggestion may come back, and be accepted then.
        let Some(y) = target else { return };
        let Some((features, lang, backend)) = self.pending_features.remove(prediction_id) else {
            return;
        };

        let pred = self.predict_with_context(&features, &lang, &backend);
        let err = y - pred;
        let l2 = 1e-3_f32;
        for (w, x) in self.weights.iter_mut().zip(features.values.iter()) {
            *w += self.learning_rate * (err * x - l2 * *w);
        }
        self.bias += self.learning_rate * err;
        if !lang.is_empty() {
            let entry = self.language_biases.entry(lang).or_insert(0.0);
            *entry += 0.5 * self.learning_rate * (err - l2 * *entry);
        }
        if !backend.is_empty() {
            let entry = self.backend_biases.entry(backend).or_insert(0.0);
            *entry += 0.5 * self.learning_rate * (err - l2 * *entry);
        }
    }

    /// The user undid a suggestion that they had accepted.
    pub fn take_back_accept(&mut self) {
        self.accepted_count = self.accepted_count.saturating_sub(1);
        self.rejected_count += 1;
        self.consecutive_rejections = self.consecutive_rejections.saturating_add(1);
        self.accept_ema *= 0.9;
    }

    fn predict_with_context(&self, features: &PredictionFeatures, lang: &str, backend: &str) -> f32 {
        let mut z = self.bias
            + self.language_biases.get(lang).copied().unwrap_or(0.0)
            + self.backend_biases.get(backend).copied().unwrap_or(0.0);
        for (w, x) in self.weights.iter().zip(features.values.iter()) {
            z += w * x;
        }
        sigmoid(z)
    }

    pub fn accept_rate(&self) -> f32 {
        let total = self.accepted_count + self.rejected_count;
        if total == 0 {
            0.0
        } else {
            self.accepted_count as f32 / total as f32
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn save_to_path(&self, path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)?;
        Ok(())
    }

    pub fn load_from_path(path: &std::path::Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        let cal: Self = serde_json::from_str(&raw)?;
        Ok(cal)
    }
}

fn sigmoid(z: f32) -> f32 {
    1.0 / (1.0 + (-z).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ContextConfig, WorkspaceContext};
    use crate::history::EditHistory;
    use crate::types::{Position, Range, TextEdit};

    #[test]
    fn online_sgd_lowers_confidence_after_repeated_rejections() {
        let mut ws = WorkspaceContext::default();
        let history = EditHistory::default();
        ws.open_document("a.rs".into(), "rust".into(), "let x = 1;", 1);
        let ctx = ws
            .build_context("a.rs", Position::new(0, 10), TriggerKind::Automatic, &history, &ContextConfig::default())
            .unwrap();
        let action = PredictionAction::Edit {
            uri: "a.rs".into(),
            edits: vec![TextEdit::new(Range::empty_at(Position::new(0, 10)), " + 2")],
            next_jump: None,
        };

        let mut cal = OnlineCalibrator::default();
        let initial = cal.score_and_track("p0", &ctx, &action);
        for i in 0..12 {
            let id = format!("r{i}");
            cal.score_and_track(&id, &ctx, &action);
            cal.record_feedback(&id, FeedbackOutcome::Rejected);
        }
        let after = cal.score_and_track("p_after", &ctx, &action);
        assert!(after < initial, "expected confidence to drop: {initial} -> {after}");
    }

    #[test]
    fn per_language_bias_and_rejection_cooldown_adapt_independently() {
        let mut ws = WorkspaceContext::default();
        let history = EditHistory::default();
        ws.open_document("a.rs".into(), "rust".into(), "let x = 1;", 1);
        ws.open_document("b.py".into(), "python".into(), "x = 1", 1);
        let rs_ctx = ws
            .build_context("a.rs", Position::new(0, 10), TriggerKind::Automatic, &history, &ContextConfig::default())
            .unwrap();
        let py_ctx = ws
            .build_context("b.py", Position::new(0, 5), TriggerKind::Automatic, &history, &ContextConfig::default())
            .unwrap();
        let action = PredictionAction::Edit {
            uri: "a.rs".into(),
            edits: vec![TextEdit::new(Range::empty_at(Position::new(0, 10)), " + 2")],
            next_jump: None,
        };

        let mut cal = OnlineCalibrator::default();
        for i in 0..4 {
            let id = format!("rs-{i}");
            cal.score_and_track_with_backend(&id, &rs_ctx, &action, "copilot-sdk");
            cal.record_feedback(&id, FeedbackOutcome::Accepted);
        }
        assert_eq!(cal.consecutive_rejections, 0);
        for i in 0..3 {
            let id = format!("py-{i}");
            cal.score_and_track_with_backend(&id, &py_ctx, &action, "copilot-sdk");
            cal.record_feedback(&id, FeedbackOutcome::Rejected);
        }
        assert_eq!(cal.consecutive_rejections, 3);
        assert!(!cal.should_show(cal.threshold + 0.05, TriggerKind::Automatic));
        assert!(cal.should_show(cal.threshold + 0.05, TriggerKind::Explicit));
        assert!(
            cal.language_biases.get("rust").copied().unwrap_or(0.0)
                > cal.language_biases.get("python").copied().unwrap_or(0.0)
        );
    }

    #[test]
    fn suggestions_come_back_after_a_bad_spell() {
        let mut ws = WorkspaceContext::default();
        ws.open_document("a.rs".into(), "rust".into(), "let x = 1;", 1);
        let (at, history) = (Position::new(0, 10), EditHistory::default());
        let ctx = ws.build_context("a.rs", at, TriggerKind::Automatic, &history, &ContextConfig::default()).unwrap();
        let edits = vec![TextEdit::new(Range::empty_at(at), " + 2")];
        let action = PredictionAction::Edit { uri: "a.rs".into(), edits, next_jump: None };

        let mut calibrator = OnlineCalibrator::default();
        let shows = |calibrator: &mut OnlineCalibrator| {
            let confidence = calibrator.score_and_track("p", &ctx, &action);
            calibrator.should_show(confidence, TriggerKind::Automatic)
        };
        while shows(&mut calibrator) {
            calibrator.record_feedback("p", FeedbackOutcome::Rejected);
        }
        let mut held_back = 0;
        while !shows(&mut calibrator) && held_back < 500 {
            calibrator.record_held_back();
            held_back += 1;
        }
        assert!((3..100).contains(&held_back), "came back after {held_back}");
    }
}
