//! Speculative Prefix Reuse, Minimal Diff Extraction, and Tab-Tab-Tab Chain State.
//!
//! - `compute_region_edits`: Extracts minimal character/line `TextEdit`s from a rewritten
//!   editable region using LCS/prefix-suffix trimming.
//! - `SpeculativeCache`: Provides Supermaven/Cursor-style **forward stability**—when the
//!   developer keeps typing characters that already match a predicted insertion, the cached
//!   prediction is rebased in O(|typed|) time with 0ms latency instead of re-querying the LLM.

use crate::types::{DocumentUri, JumpTarget, Position, Prediction, PredictionAction, Range, TextEdit};

/// Compute minimal `TextEdit`s transforming `old_lines` into `new_lines`,
/// anchored at `region_start_line` (0-indexed).
pub fn compute_region_edits(
    region_start_line: usize,
    old_lines: &[String],
    new_lines: &[String],
) -> Vec<TextEdit> {
    if old_lines == new_lines {
        return Vec::new();
    }

    // Trim matching leading and trailing lines first.
    let prefix = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let old_rem = &old_lines[prefix..];
    let new_rem = &new_lines[prefix..];
    let suffix = old_rem
        .iter()
        .rev()
        .zip(new_rem.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    let start_line = region_start_line + prefix;

    // Fast path: single-line edit -> refine to exact character span so ghost text renders inline!
    if old_mid.len() == 1 && new_mid.len() == 1 {
        let old_chars: Vec<char> = old_mid[0].chars().collect();
        let new_chars: Vec<char> = new_mid[0].chars().collect();
        let cp = old_chars.iter().zip(new_chars.iter()).take_while(|(a, b)| a == b).count();
        let cs = old_chars[cp..]
            .iter()
            .rev()
            .zip(new_chars[cp..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let start = Position::new(start_line, cp);
        let end = Position::new(start_line, old_chars.len() - cs);
        let text: String = new_chars[cp..new_chars.len() - cs].iter().collect();
        return vec![TextEdit::new(Range::new(start, end), text)];
    }

    // Multi-line replacement or insertion.
    if old_mid.is_empty() {
        // Pure line insertion before `start_line` (or at end of previous line).
        let inserted = new_mid.join("\n") + "\n";
        let pos = Position::new(start_line, 0);
        return vec![TextEdit::new(Range::empty_at(pos), inserted)];
    }

    let end_line = start_line + old_mid.len() - 1;
    let end_col = old_mid.last().map_or(0, |l| l.chars().count());
    let mut start = Position::new(start_line, 0);
    let mut end = Position::new(end_line, end_col);
    let mut new_text = new_mid.join("\n");

    // Trim common character prefix on the first line so single-to-multi-line completions
    // become pure insertions at the cursor!
    if let (Some(first_old), Some(first_new)) = (old_mid.first(), new_mid.first()) {
        let cp = first_old.chars().zip(first_new.chars()).take_while(|(a, b)| a == b).count();
        if cp > 0 {
            let byte_cut = first_old.char_indices().nth(cp).map_or(first_old.len(), |(i, _)| i);
            start.column = cp;
            new_text = new_text[byte_cut..].to_owned();
        }
    }

    // Trim common character suffix on the last line.
    if let (Some(last_old), Some(last_new)) = (old_mid.last(), new_mid.last()) {
        let old_tail_chars: Vec<char> = if start.line == end.line {
            last_old.chars().skip(start.column).collect()
        } else {
            last_old.chars().collect()
        };
        let new_tail_chars: Vec<char> = new_text.chars().collect();
        let cs = old_tail_chars
            .iter()
            .rev()
            .zip(new_tail_chars.iter().rev())
            .take_while(|(a, b)| a == b)
            .count()
            .min(last_new.chars().count());
        if cs > 0 && cs <= end.column {
            end.column -= cs;
            let keep = new_tail_chars.len().saturating_sub(cs);
            new_text = new_tail_chars[..keep].iter().collect();
        }
    }

    vec![TextEdit::new(Range::new(start, end), new_text)]
}

/// Caches the active prediction for zero-latency speculative prefix reuse and Tab-Tab-Tab chains.
#[derive(Clone, Debug, Default)]
pub struct SpeculativeCache {
    active: Option<Prediction>,
    pending_jump: Option<JumpTarget>,
}

impl SpeculativeCache {
    pub fn store(&mut self, prediction: Prediction) {
        self.active = Some(prediction);
    }

    pub fn active(&self) -> Option<&Prediction> {
        self.active.as_ref()
    }

    pub fn clear(&mut self) {
        self.active = None;
    }

    pub fn set_pending_jump(&mut self, jump: Option<JumpTarget>) {
        self.pending_jump = jump;
    }

    pub fn take_pending_jump(&mut self) -> Option<JumpTarget> {
        self.pending_jump.take()
    }

    /// Attempt to satisfy a prediction request for `uri` at `cursor` from the cached prediction
    /// when the user has typed a prefix of the predicted text (forward stability = 0ms latency).
    pub fn try_speculative_hit(
        &mut self,
        uri: &DocumentUri,
        current_lines: &[String],
        cursor: Position,
        new_version: u64,
    ) -> Option<Prediction> {
        let cached = self.active.as_ref()?;
        let PredictionAction::Edit { uri: cached_uri, edits, next_jump } = &cached.action else {
            return None;
        };
        if cached_uri != uri || edits.len() != 1 {
            return None;
        }
        let edit = &edits[0];
        if !edit.is_pure_insertion() || edit.range.start.line != cursor.line {
            return None;
        }
        if cursor.column < edit.range.start.column {
            return None;
        }

        let line = current_lines.get(cursor.line)?;
        let typed: String = line
            .chars()
            .skip(edit.range.start.column)
            .take(cursor.column - edit.range.start.column)
            .collect();

        // User typed exact prefix of our prediction -> advance the prediction!
        let remaining = edit.new_text.strip_prefix(&typed)?.to_owned();
        let cached_id = cached.id.clone();
        let cached_conf = cached.confidence;
        let cached_backend = cached.backend.clone();
        let jump = next_jump.clone();
        if remaining.is_empty() {
            // User finished typing the whole prediction.
            self.active = None;
            return jump.map(|target| Prediction {
                id: format!("{cached_id}-jump"),
                action: PredictionAction::Jump { target },
                confidence: cached_conf,
                backend: cached_backend,
                document_version: new_version,
                latency_ms: 0,
                from_cache: true,
            });
        }

        let rebased = Prediction {
            id: cached_id,
            action: PredictionAction::Edit {
                uri: uri.clone(),
                edits: vec![TextEdit::new(Range::empty_at(cursor), remaining)],
                next_jump: jump,
            },
            confidence: cached_conf,
            backend: cached_backend,
            document_version: new_version,
            latency_ms: 0,
            from_cache: true,
        };
        self.active = Some(rebased.clone());
        Some(rebased)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_inline_single_line_insertion() {
        let old = vec!["let x = ".to_owned()];
        let new = vec!["let x = compute_value(42);".to_owned()];
        let edits = compute_region_edits(5, &old, &new);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].range, Range::empty_at(Position::new(5, 8)));
        assert_eq!(edits[0].new_text, "compute_value(42);");
    }

    #[test]
    fn speculative_cache_advances_as_user_types_prefix() {
        let mut cache = SpeculativeCache::default();
        cache.store(Prediction {
            id: "p1".into(),
            action: PredictionAction::Edit {
                uri: "a.rs".into(),
                edits: vec![TextEdit::new(Range::empty_at(Position::new(0, 8)), "compute(42);")],
                next_jump: None,
            },
            confidence: 0.9,
            backend: "mock".into(),
            document_version: 1,
            latency_ms: 120,
            from_cache: false,
        });

        let lines = vec!["let x = comp".to_owned()];
        let hit = cache
            .try_speculative_hit(&"a.rs".into(), &lines, Position::new(0, 12), 2)
            .expect("speculative hit");
        assert!(hit.from_cache);
        assert_eq!(hit.latency_ms, 0);
        match hit.action {
            PredictionAction::Edit { edits, .. } => {
                assert_eq!(edits[0].range, Range::empty_at(Position::new(0, 12)));
                assert_eq!(edits[0].new_text, "ute(42);");
            }
            other => panic!("expected Edit, got {other:?}"),
        }
    }
}
