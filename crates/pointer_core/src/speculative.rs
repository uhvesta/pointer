//! Speculative Prefix Reuse, Multi-Hunk LCS Diff Extraction, Partial Acceptance
//! (word / line), Prefetch Cache, and Tab-Tab-Tab Chain State.
//!
//! Key capabilities matching & exceeding Cursor Tab:
//! - `compute_region_edits`: True line-level LCS diff producing **multiple minimal disjoint
//!   `TextEdit` hunks** inside an editable region (so editing lines 12 and 19 never clobbers
//!   unchanged lines 13..18), with character-level refinement on single-line hunks.
//! - `accept_next_word` & `accept_next_line`: Granular partial acceptance for ghost text.
//! - `SpeculativeCache`: remembers the last few predictions, so typing along with one, or deleting
//!   a typo made on the way, needs no new request. Also holds the edit prefetched for `next_jump`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::rebase::{Remaining, advance, carry_over};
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

/// Split an edit at the cursor into `(accepted_part, optional_remaining_part)` at a word or line
/// boundary. The edit may replace text the editor put after the cursor on its own, such as the `)`
/// in `f(|)`; that text stays until the accepted part reaches it. Returns `None` for other edits.
pub fn split_partial_accept(
    edit: &TextEdit,
    granularity: PartialAcceptGranularity,
    replaced: &str,
) -> Option<(TextEdit, Option<TextEdit>)> {
    if edit.new_text.is_empty() || !is_subsequence(replaced, &edit.new_text) {
        return None;
    }
    let split = match granularity {
        PartialAcceptGranularity::Word => next_word_boundary(&edit.new_text),
        PartialAcceptGranularity::Line => next_line_boundary(&edit.new_text),
    };
    let (taken, left) = edit.new_text.split_at(split);
    if taken.is_empty() {
        return None;
    }
    if left.is_empty() {
        return Some((edit.clone(), None));
    }

    let used = replaced
        .char_indices()
        .map(|(i, _)| i)
        .chain([replaced.len()])
        .find(|&i| is_subsequence(&replaced[i..], left))
        .unwrap_or(replaced.len());
    let accepted = TextEdit::new(
        Range::new(edit.range.start, advance(edit.range.start, &replaced[..used])),
        taken,
    );
    let from = advance(edit.range.start, taken);
    let remaining = TextEdit::new(Range::new(from, advance(from, &replaced[used..])), left);
    Some((accepted, Some(remaining)))
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut rest = haystack.chars();
    needle.chars().all(|c| rest.any(|h| h == c))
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

/// How many predictions to remember. Enough for the last few pauses in typing.
const REMEMBERED: usize = 8;
const REMEMBERED_REJECTIONS: usize = 32;

/// A prediction as the model made it, with the text it was made for.
#[derive(Clone, Debug)]
pub struct Made {
    pub prediction: Prediction,
    pub document: Arc<Vec<String>>,
    pub cursor: Position,
}

impl Made {
    /// This prediction restated for the current text, or `None` if it no longer fits.
    fn for_text(&self, lines: &[String], cursor: Position, version: u64) -> Option<Prediction> {
        let mut now = self.prediction.clone();
        now.from_cache = true;
        now.latency_ms = 0;
        now.document_version = version;
        if *self.document == lines {
            return Some(now);
        }
        let PredictionAction::Edit { edits, next_jump, .. } = &mut now.action else {
            return None;
        };
        match carry_over(&self.document, edits, lines, cursor) {
            Remaining::Edits(rest) => *edits = rest,
            Remaining::Done => {
                let target = next_jump.take()?;
                now.id.push_str("-jump");
                now.action = PredictionAction::Jump { target };
            }
            Remaining::Stale => return None,
        }
        Some(now)
    }
}

/// Recent predictions, the one on screen, and the state of a Tab-Tab-Tab chain.
#[derive(Clone, Debug, Default)]
pub struct SpeculativeCache {
    shown: Option<Prediction>,
    made: VecDeque<Made>,
    rejected: VecDeque<String>,
    pending_jump: Option<JumpTarget>,
    /// Prefetched predictions keyed by `uri` -> `(target_line, prediction)`.
    prefetched: HashMap<DocumentUri, (usize, Made)>,
}

impl SpeculativeCache {
    /// The prediction on screen, restated for the current text.
    pub fn shown(&self) -> Option<&Prediction> {
        self.shown.as_ref()
    }

    pub fn set_shown(&mut self, prediction: Option<Prediction>) {
        self.shown = prediction;
    }

    /// Take the prediction with `id` off screen, if it is the one there.
    pub fn hide(&mut self, id: &str) {
        self.shown.take_if(|p| p.id == id);
    }

    pub fn remember(&mut self, made: Made) {
        self.made.push_front(made);
        self.made.truncate(REMEMBERED);
    }

    /// Stop offering the prediction with `id`.
    pub fn forget(&mut self, id: &str) {
        self.made.retain(|m| m.prediction.id != id);
    }

    /// Stop offering the prediction with `id`, and anything identical that a model comes up with.
    pub fn reject(&mut self, id: &str) {
        let action = self.shown.iter().chain(self.made.iter().map(|m| &m.prediction)).find(|p| p.id == id);
        if let Some(key) = action.map(|p| rejection_key(&p.action)) {
            self.rejected.push_front(key);
            self.rejected.truncate(REMEMBERED_REJECTIONS);
        }
        self.hide(id);
        self.forget(id);
    }

    pub fn was_rejected(&self, action: &PredictionAction) -> bool {
        self.rejected.contains(&rejection_key(action))
    }

    /// Find a remembered prediction that still fits the text and cursor.
    pub fn recall(&self, uri: &str, lines: &[String], cursor: Position, version: u64) -> Option<Prediction> {
        self.made
            .iter()
            .filter(|m| matches!(&m.prediction.action, PredictionAction::Edit { uri: u, .. } if u == uri))
            .filter(|m| m.cursor == cursor || *m.document != lines)
            .find_map(|m| m.for_text(lines, cursor, version))
    }

    pub fn set_pending_jump(&mut self, jump: Option<JumpTarget>) {
        self.pending_jump = jump;
    }

    pub fn take_pending_jump(&mut self) -> Option<JumpTarget> {
        self.pending_jump.take()
    }

    /// Store a prediction made ahead of time for a future jump target.
    pub fn store_prefetched(&mut self, target: &JumpTarget, made: Made) {
        self.prefetched.insert(target.uri.clone(), (target.position.line, made));
    }

    /// Use up the prefetched prediction if the user landed near its line and it still fits the
    /// text. `lines` is `None` for a file that is not open.
    pub fn take_prefetched(
        &mut self,
        uri: &str,
        lines: Option<&[String]>,
        cursor: Position,
        version: u64,
    ) -> Option<Prediction> {
        let (line, _) = self.prefetched.get(uri)?;
        if line.abs_diff(cursor.line) > 4 {
            return None;
        }
        let (_, made) = self.prefetched.remove(uri)?;
        let document = Arc::clone(&made.document);
        made.for_text(lines.unwrap_or(&document), cursor, version)
    }

    /// Drop everything that came from the previous backend.
    pub fn clear(&mut self) {
        *self = Self { rejected: std::mem::take(&mut self.rejected), ..Self::default() };
    }
}

/// What makes two suggestions the same to the person looking at them.
fn rejection_key(action: &PredictionAction) -> String {
    match action {
        PredictionAction::Edit { uri, edits, .. } => {
            let texts: Vec<&str> = edits.iter().map(|e| e.new_text.trim()).collect();
            format!("edit {uri} {}", texts.join("\0"))
        }
        PredictionAction::Jump { target } => format!("jump {} {}", target.uri, target.position.line),
        PredictionAction::Keep => String::new(),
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
        let (w_acc, w_rem) = split_partial_accept(&edit, PartialAcceptGranularity::Word, "").unwrap();
        assert_eq!(w_acc.new_text, "compute_total");
        assert_eq!(w_rem.unwrap().new_text, "(items)\n    .unwrap_or(0);");

        let (l_acc, l_rem) = split_partial_accept(&edit, PartialAcceptGranularity::Line, "").unwrap();
        assert_eq!(l_acc.new_text, "compute_total(items)\n");
        let rem = l_rem.unwrap();
        assert_eq!(rem.range.start, Position::new(3, 0));
        assert_eq!(rem.new_text, "    .unwrap_or(0);");
    }

    #[test]
    fn partial_accept_leaves_an_auto_closed_bracket_until_it_is_reached() {
        let range = Range::new(Position::new(0, 2), Position::new(0, 3));
        let edit = TextEdit::new(range, "a, b)");
        let (taken, left) = split_partial_accept(&edit, PartialAcceptGranularity::Word, ")").unwrap();
        assert_eq!(taken, TextEdit::new(Range::empty_at(Position::new(0, 2)), "a"));
        let left = left.unwrap();
        assert_eq!(left, TextEdit::new(Range::new(Position::new(0, 3), Position::new(0, 4)), ", b)"));
        let (all, none) = split_partial_accept(&left, PartialAcceptGranularity::Line, ")").unwrap();
        assert_eq!((all, none), (left, None));
    }

    fn made(id: &str, base: &str, at: Position, text: &str) -> Made {
        Made {
            prediction: Prediction {
                id: id.into(),
                action: PredictionAction::Edit {
                    uri: "a.rs".into(),
                    edits: vec![TextEdit::new(Range::empty_at(at), text)],
                    next_jump: None,
                },
                confidence: 0.9,
                backend: "mock".into(),
                document_version: 1,
                latency_ms: 120,
                from_cache: false,
            },
            document: Arc::new(base.split('\n').map(str::to_owned).collect()),
            cursor: at,
        }
    }

    fn recalled(cache: &SpeculativeCache, line: &str) -> Option<String> {
        let cursor = Position::new(0, line.chars().count());
        let hit = cache.recall("a.rs", &[line.to_owned()], cursor, 2)?;
        assert!(hit.from_cache && hit.latency_ms == 0);
        match hit.action {
            PredictionAction::Edit { edits, .. } => Some(edits[0].new_text.clone()),
            other => panic!("expected Edit, got {other:?}"),
        }
    }

    #[test]
    fn a_prediction_survives_typing_along_and_fixing_a_typo() {
        let mut cache = SpeculativeCache::default();
        cache.remember(made("p1", "let x = ", Position::new(0, 8), "compute(42);"));
        assert_eq!(recalled(&cache, "let x = comp").as_deref(), Some("ute(42);"));
        assert_eq!(recalled(&cache, "let x = comq"), None);
        assert_eq!(recalled(&cache, "let x = com").as_deref(), Some("pute(42);"));
        assert_eq!(recalled(&cache, "let x = ").as_deref(), Some("compute(42);"));
    }

    #[test]
    fn an_older_prediction_is_used_when_the_newest_does_not_fit() {
        let mut cache = SpeculativeCache::default();
        cache.remember(made("p1", "x = ", Position::new(0, 4), "alpha()"));
        cache.remember(made("p2", "x = b", Position::new(0, 5), "eta()"));
        assert_eq!(recalled(&cache, "x = al").as_deref(), Some("pha()"));
        cache.reject("p1");
        assert_eq!(recalled(&cache, "x = al"), None);
        let again = made("p3", "y = ", Position::new(0, 4), "alpha()").prediction.action;
        assert!(cache.was_rejected(&again));
    }

    #[test]
    fn a_prefetched_edit_is_dropped_when_the_file_has_changed() {
        let target = JumpTarget { uri: "a.rs".into(), position: Position::new(0, 0), reason: None, preview: None };
        let take = |lines: &str| {
            let mut cache = SpeculativeCache::default();
            cache.store_prefetched(&target, made("p1", "a\nb", Position::new(1, 1), "!"));
            let lines: Vec<String> = lines.split('\n').map(str::to_owned).collect();
            cache.take_prefetched("a.rs", Some(&lines), Position::new(0, 0), 2)
        };
        assert!(take("a\nb").is_some());
        assert!(take("new\na\nb").is_none());
    }
}
