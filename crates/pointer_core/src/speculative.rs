//! Speculative Prefix Reuse, Multi-Hunk LCS Diff Extraction, Partial Acceptance
//! (word / line), Prefetch Cache, and Tab-Tab-Tab Chain State.
//!
//! Key capabilities matching & exceeding Cursor Tab:
//! - `compute_region_edits`: True line-level LCS diff producing **multiple minimal disjoint
//!   `TextEdit` hunks** inside an editable region (so editing lines 12 and 19 never clobbers
//!   unchanged lines 13..18), with character-level refinement on single-line hunks.
//! - `accept_next_word` & `accept_next_line`: Granular partial acceptance for ghost text.
//! - `SpeculativeCache`: Zero-latency forward stability when typing matches a predicted prefix,
//!   plus a **prefetch cache** keyed by `(uri, line)` so jumping to `next_jump` can display
//!   the target edit in 0 ms!

use std::collections::HashMap;

use crate::types::{DocumentUri, JumpTarget, Position, Prediction, PredictionAction, Range, TextEdit};

/// Compute minimal, disjoint `TextEdit` hunks transforming `old_lines` into `new_lines`,
/// anchored at `region_start_line` (0-indexed).
pub fn compute_region_edits(
    region_start_line: usize,
    old_lines: &[String],
    new_lines: &[String],
) -> Vec<TextEdit> {
    if old_lines == new_lines {
        return Vec::new();
    }

    // Build line-level LCS table (editable windows are typically 20-80 lines, so O(N*M) is < 50µs).
    let n = old_lines.len();
    let m = new_lines.len();
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    // Walk LCS to collect matched anchor pairs `(old_idx, new_idx)`.
    let mut anchors: Vec<(usize, usize)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            anchors.push((i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    anchors.push((n, m));

    // Emit one minimal `TextEdit` for each changed span between consecutive unchanged anchors.
    let mut edits = Vec::new();
    let (mut prev_old, mut prev_new) = (0usize, 0usize);
    for (anc_old, anc_new) in anchors {
        if prev_old < anc_old || prev_new < anc_new {
            let old_slice = &old_lines[prev_old..anc_old];
            let new_slice = &new_lines[prev_new..anc_new];
            let hunk_start_line = region_start_line + prev_old;
            if let Some(edit) = build_hunk_edit(hunk_start_line, old_slice, new_slice, old_lines.len(), region_start_line) {
                edits.push(edit);
            }
        }
        prev_old = anc_old + 1;
        prev_new = anc_new + 1;
    }

    edits
}

fn build_hunk_edit(
    start_line: usize,
    old_mid: &[String],
    new_mid: &[String],
    total_old_lines: usize,
    region_start_line: usize,
) -> Option<TextEdit> {
    if old_mid == new_mid {
        return None;
    }

    // Fast path: 1 line -> 1 line -> exact character-level span!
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
        return Some(TextEdit::new(Range::new(start, end), text));
    }

    // Pure line insertion.
    if old_mid.is_empty() {
        let inserted = if start_line < region_start_line + total_old_lines {
            format!("{}\n", new_mid.join("\n"))
        } else {
            format!("\n{}", new_mid.join("\n"))
        };
        return Some(TextEdit::new(Range::empty_at(Position::new(start_line, 0)), inserted));
    }

    // Pure line deletion.
    if new_mid.is_empty() {
        let end_line = start_line + old_mid.len();
        if end_line <= region_start_line + total_old_lines {
            return Some(TextEdit::new(
                Range::new(Position::new(start_line, 0), Position::new(end_line, 0)),
                String::new(),
            ));
        }
        let last_line = start_line + old_mid.len() - 1;
        let last_col = old_mid.last().map_or(0, |l| l.chars().count());
        return Some(TextEdit::new(
            Range::new(Position::new(start_line, 0), Position::new(last_line, last_col)),
            String::new(),
        ));
    }

    // Multi-line replacement with common first-line prefix & last-line suffix trimmed.
    let end_line = start_line + old_mid.len() - 1;
    let end_col = old_mid.last().map_or(0, |l| l.chars().count());
    let mut start = Position::new(start_line, 0);
    let mut end = Position::new(end_line, end_col);
    let mut new_text = new_mid.join("\n");

    if let (Some(first_old), Some(first_new)) = (old_mid.first(), new_mid.first()) {
        let cp = first_old.chars().zip(first_new.chars()).take_while(|(a, b)| a == b).count();
        if cp > 0 {
            let byte_cut = first_old.char_indices().nth(cp).map_or(first_old.len(), |(i, _)| i);
            start.column = cp;
            new_text = new_text[byte_cut..].to_owned();
        }
    }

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

    Some(TextEdit::new(Range::new(start, end), new_text))
}

/// Granularity for partial acceptance of an inline completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartialAcceptGranularity {
    Word,
    Line,
}

/// Split a pure insertion `TextEdit` into `(accepted_part, optional_remaining_part)` at
/// a word or line boundary. Returns `None` if the edit is not a pure insertion.
pub fn split_partial_accept(
    edit: &TextEdit,
    granularity: PartialAcceptGranularity,
) -> Option<(TextEdit, Option<TextEdit>)> {
    if !edit.is_pure_insertion() {
        return None;
    }
    let text = &edit.new_text;
    let split_byte = match granularity {
        PartialAcceptGranularity::Word => next_word_boundary(text),
        PartialAcceptGranularity::Line => next_line_boundary(text),
    };
    if split_byte == 0 {
        return None;
    }

    let accepted_str = &text[..split_byte];
    let remaining_str = &text[split_byte..];
    let accepted = TextEdit::new(edit.range, accepted_str.to_owned());

    if remaining_str.is_empty() {
        return Some((accepted, None));
    }

    let new_pos = advance_position(edit.range.start, accepted_str);
    let remaining = TextEdit::new(Range::empty_at(new_pos), remaining_str.to_owned());
    Some((accepted, Some(remaining)))
}

fn next_word_boundary(s: &str) -> usize {
    let mut chars = s.char_indices().peekable();
    // Consume leading spaces/tabs (not newlines) plus the first word or punctuation run.
    while let Some(&(_, c)) = chars.peek() {
        if c == ' ' || c == '\t' {
            chars.next();
        } else {
            break;
        }
    }
    let Some(&(_, first)) = chars.peek() else {
        return s.len();
    };
    if first == '\n' {
        chars.next();
        return chars.peek().map_or(s.len(), |&(i, _)| i);
    }
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if is_ident(first) {
        while let Some(&(_, c)) = chars.peek() {
            if is_ident(c) {
                chars.next();
            } else {
                break;
            }
        }
    } else {
        chars.next();
        while let Some(&(_, c)) = chars.peek() {
            if !is_ident(c) && !c.is_whitespace() {
                chars.next();
            } else {
                break;
            }
        }
    }
    chars.peek().map_or(s.len(), |&(i, _)| i)
}

fn next_line_boundary(s: &str) -> usize {
    match s.find('\n') {
        Some(idx) => idx + 1,
        None => s.len(),
    }
}

fn advance_position(start: Position, inserted: &str) -> Position {
    match inserted.rfind('\n') {
        None => Position::new(start.line, start.column + inserted.chars().count()),
        Some(idx) => Position::new(
            start.line + inserted.matches('\n').count(),
            inserted[idx + 1..].chars().count(),
        ),
    }
}

/// Caches active predictions for zero-latency speculative prefix reuse,
/// Tab-Tab-Tab jump chains, and prefetched post-jump predictions.
#[derive(Clone, Debug, Default)]
pub struct SpeculativeCache {
    active: Option<Prediction>,
    pending_jump: Option<JumpTarget>,
    /// Prefetched predictions keyed by `uri` -> `(target_line, Prediction)`.
    prefetched: HashMap<DocumentUri, (usize, Prediction)>,
}

/// Rebase a pure-insertion `edit` (computed against an older buffer state) onto
/// `current_lines` when the user has typed forward from `edit.range.start` to `cursor`
/// (including across newlines for multi-line insertions).
///
/// Returns:
/// - `Some(Some(rebased_edit))` if the typed prefix matches and text remains
/// - `Some(None)` if the user finished typing the entire predicted insertion
/// - `None` if the user diverged or the edit is not a pure insertion
pub fn rebase_insertion_onto_current(
    edit: &TextEdit,
    current_lines: &[String],
    cursor: Position,
) -> Option<Option<TextEdit>> {
    if !edit.is_pure_insertion() || cursor < edit.range.start {
        return None;
    }
    let start = edit.range.start;
    if start.line >= current_lines.len() || cursor.line >= current_lines.len() {
        return None;
    }

    let typed = if start.line == cursor.line {
        let line = &current_lines[start.line];
        line.chars()
            .skip(start.column)
            .take(cursor.column - start.column)
            .collect::<String>()
    } else {
        let mut buf = String::new();
        let first_line = &current_lines[start.line];
        buf.extend(first_line.chars().skip(start.column));
        for line in current_lines.iter().take(cursor.line).skip(start.line + 1) {
            buf.push('\n');
            buf.push_str(line);
        }
        buf.push('\n');
        let last_line = &current_lines[cursor.line];
        buf.extend(last_line.chars().take(cursor.column));
        buf
    };

    let remaining = edit.new_text.strip_prefix(&typed)?;
    if remaining.is_empty() {
        Some(None)
    } else {
        Some(Some(TextEdit::new(Range::empty_at(cursor), remaining.to_owned())))
    }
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

    /// Store a speculatively prefetched prediction for a future jump target.
    pub fn store_prefetched(&mut self, uri: DocumentUri, target_line: usize, mut prediction: Prediction) {
        prediction.from_cache = true;
        prediction.latency_ms = 0;
        self.prefetched.insert(uri, (target_line, prediction));
    }

    /// Consume a prefetched prediction if the user landed near `target_line` in `uri`.
    pub fn take_prefetched(&mut self, uri: &str, cursor_line: usize) -> Option<Prediction> {
        let matches = self
            .prefetched
            .get(uri)
            .is_some_and(|(line, _)| line.abs_diff(cursor_line) <= 4);
        if matches {
            self.prefetched.remove(uri).map(|(_, p)| p)
        } else {
            None
        }
    }

    pub fn clear_prefetched(&mut self) {
        self.prefetched.clear();
    }

    /// Attempt to satisfy a prediction request for `uri` at `cursor` from the cached prediction
    /// when the user has typed a prefix of the predicted text (forward stability = 0ms latency,
    /// including across newlines for multi-line insertions).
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
        let rebased_opt = rebase_insertion_onto_current(&edits[0], current_lines, cursor)?;

        let cached_id = cached.id.clone();
        let cached_conf = cached.confidence;
        let cached_backend = cached.backend.clone();
        let jump = next_jump.clone();
        match rebased_opt {
            None => {
                // User finished typing the whole prediction.
                self.active = None;
                jump.map(|target| Prediction {
                    id: format!("{cached_id}-jump"),
                    action: PredictionAction::Jump { target },
                    confidence: cached_conf,
                    backend: cached_backend,
                    document_version: new_version,
                    latency_ms: 0,
                    from_cache: true,
                })
            }
            Some(rebased_edit) => {
                let rebased = Prediction {
                    id: cached_id,
                    action: PredictionAction::Edit {
                        uri: uri.clone(),
                        edits: vec![rebased_edit],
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
    fn extracts_multiple_disjoint_hunks_without_clobbering_middle_lines() {
        let old: Vec<String> = [
            "fn demo(foo: i32) {",
            "    let a = 1;",
            "    let b = 2;",
            "    println!(\"{foo}\");",
            "}",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        let new: Vec<String> = [
            "fn demo(bar: i32) {",
            "    let a = 1;",
            "    let b = 2;",
            "    println!(\"{bar}\");",
            "}",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

        let edits = compute_region_edits(10, &old, &new);
        assert_eq!(edits.len(), 2, "expected 2 surgical hunks, got: {edits:?}");
        assert_eq!(edits[0].range, Range::new(Position::new(10, 8), Position::new(10, 11)));
        assert_eq!(edits[0].new_text, "bar");
        assert_eq!(edits[1].range, Range::new(Position::new(13, 15), Position::new(13, 18)));
        assert_eq!(edits[1].new_text, "bar");
    }

    #[test]
    fn partial_accept_splits_by_word_and_line() {
        let edit = TextEdit::new(
            Range::empty_at(Position::new(2, 8)),
            "compute_total(items)\n    .unwrap_or(0);",
        );
        let (w_acc, w_rem) = split_partial_accept(&edit, PartialAcceptGranularity::Word).unwrap();
        assert_eq!(w_acc.new_text, "compute_total");
        assert_eq!(w_rem.unwrap().new_text, "(items)\n    .unwrap_or(0);");

        let (l_acc, l_rem) = split_partial_accept(&edit, PartialAcceptGranularity::Line).unwrap();
        assert_eq!(l_acc.new_text, "compute_total(items)\n");
        let rem = l_rem.unwrap();
        assert_eq!(rem.range.start, Position::new(3, 0));
        assert_eq!(rem.new_text, "    .unwrap_or(0);");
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
