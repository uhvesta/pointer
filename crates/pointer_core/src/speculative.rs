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
use std::ops::Range as StdRange;
use std::sync::Arc;

use crate::context::parse_declaration_name;
use crate::rebase::{Remaining, advance, apply_all, carry_over, carry_position, moved_by_all};
use crate::types::{DocumentUri, JumpTarget, Position, Prediction, PredictionAction, Range, TextEdit};

/// Compute minimal, disjoint `TextEdit` hunks transforming `old_lines` into `new_lines`,
/// anchored at `region_start_line` (0-indexed). `is_file_end` says that no line follows the region.
pub fn compute_region_edits(
    region_start_line: usize,
    old_lines: &[String],
    new_lines: &[String],
    is_file_end: bool,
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
    let mut edits: Vec<TextEdit> = Vec::new();
    let (mut prev_old, mut prev_new) = (0usize, 0usize);
    for (anc_old, anc_new) in anchors {
        if prev_old < anc_old || prev_new < anc_new {
            let is_last = is_file_end && anc_old == n;
            let hunks = paired_lines(&old_lines[prev_old..anc_old], &new_lines[prev_new..anc_new]);
            for (old, new) in hunks {
                // The line above, if this reaches the end of the file, where no line below is there
                // to end at. New lines among changed ones go on from the line above as well.
                let from = prev_old + old.start;
                let is_among = old.is_empty() && !(prev_old..anc_old).is_empty();
                let above = (((is_last && prev_old + old.end == n) || is_among) && from > 0)
                    .then(|| old_lines[from - 1].chars().count());
                let new = &new_lines[prev_new + new.start..prev_new + new.end];
                let Some(edit) =
                    build_hunk_edit(region_start_line + from, &old_lines[from..prev_old + old.end], new, above)
                else {
                    continue;
                };
                match edits.last_mut() {
                    // Which of two edits at the same place goes first would be up to the editor.
                    Some(TextEdit { range, new_text }) if range.end == edit.range.start => {
                        range.end = edit.range.end;
                        new_text.push_str(&edit.new_text);
                    }
                    _ => edits.push(edit),
                }
            }
        }
        prev_old = anc_old + 1;
        prev_new = anc_new + 1;
    }

    edits
}

/// Split a hunk so that each line that became another one is a hunk of its own. An edit within a
/// line shows what changed there, and an edit across lines does not.
fn paired_lines(old: &[String], new: &[String]) -> Vec<(StdRange<usize>, StdRange<usize>)> {
    let is_same_size = old.len() == new.len();
    let pairs_up = |(o, n): &(&String, &String)| is_same_size || is_like(o, n);
    let top = old.iter().zip(new).take_while(pairs_up).count();
    let bottom = old[top..].iter().rev().zip(new[top..].iter().rev()).take_while(pairs_up).count();
    let (old_end, new_end) = (old.len() - bottom, new.len() - bottom);
    let mut hunks: Vec<_> = (0..top).map(|i| (i..i + 1, i..i + 1)).collect();
    if top < old_end || top < new_end {
        hunks.push((top..old_end, top..new_end));
    }
    hunks.extend((0..bottom).map(|i| (old_end + i..old_end + i + 1, new_end + i..new_end + i + 1)));
    hunks
}

/// Whether one line is likely a new version of the other: most of the shorter one starts or ends it.
fn is_like(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    let shorter = a.chars().count().min(b.chars().count());
    let start = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let end = a.chars().rev().zip(b.chars().rev()).take_while(|(x, y)| x == y).count();
    shorter > 0 && (start + end).min(shorter) * 2 > shorter
}

/// `above` is the length of the line above, given when the hunk goes on from its end.
fn build_hunk_edit(
    start_line: usize,
    old_mid: &[String],
    new_mid: &[String],
    above: Option<usize>,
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
        let text = new_mid.join("\n");
        return Some(match above {
            Some(column) => {
                TextEdit::new(Range::empty_at(Position::new(start_line - 1, column)), format!("\n{text}"))
            }
            None => TextEdit::new(Range::empty_at(Position::new(start_line, 0)), format!("{text}\n")),
        });
    }

    // Pure line deletion.
    if new_mid.is_empty() {
        let end_line = start_line + old_mid.len();
        let range = match above {
            Some(column) => {
                let last_column = old_mid[old_mid.len() - 1].chars().count();
                Range::new(Position::new(start_line - 1, column), Position::new(end_line - 1, last_column))
            }
            None => Range::new(Position::new(start_line, 0), Position::new(end_line, 0)),
        };
        return Some(TextEdit::new(range, ""));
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

/// Marks the jump that is left of a prediction once its edits have been typed.
const JUMP_SUFFIX: &str = "-jump";

/// An edit made for `base`, restated for `lines`: what is left of it, or where to go next when the
/// user has typed all of it. `None` if it no longer fits.
pub(crate) fn restated(
    action: &PredictionAction,
    base: &[String],
    lines: &[String],
    cursor: Position,
) -> Option<PredictionAction> {
    let PredictionAction::Edit { uri, edits, next_jump } = action else {
        return None;
    };
    match carry_over(base, edits, lines, cursor) {
        Remaining::Edits(edits) => {
            let next_jump = next_jump.clone().map(|mut target| {
                if target.uri == *uri {
                    target.position = carry_position(base, lines, target.position);
                }
                target
            });
            Some(PredictionAction::Edit { uri: uri.clone(), edits, next_jump })
        }
        Remaining::Done => {
            next_jump.clone().map(|target| PredictionAction::Jump { target: after_edits(uri, edits, target) })
        }
        Remaining::Stale => None,
    }
}

/// Take a whole new declaration out of `edits`, if there is another change and it isn't where the
/// user is writing. That is a step of its own. Returns it with the name that it declares.
pub(crate) fn split_off_declaration(edits: &mut Vec<TextEdit>, cursor: Position) -> Option<(TextEdit, String)> {
    let declared_in = |edit: &TextEdit| {
        let mut lines = edit.new_text.lines().map(str::trim).filter(|line| !line.is_empty());
        let is_aside = |line: &&str| ["//", "/*", "*", "#", "@", "\"\"\""].iter().any(|start| line.starts_with(start));
        let name = parse_declaration_name(lines.by_ref().find(|line| !is_aside(line))?)?;
        (edit.range.is_empty() && edit.range.start != cursor && lines.next().is_some()).then_some(name)
    };
    let mut found = edits.iter().enumerate().filter_map(|(i, edit)| Some((i, declared_in(edit)?)));
    let (Some((at, name)), None) = (found.next(), found.next()) else { return None };
    drop(found);
    (edits.len() > 1).then(|| (edits.remove(at), name))
}

/// How many of `lines` belong to what the first of them starts: a statement with its block, a call or
/// a text over several lines, or a comment.
fn length_of_first(lines: &[String]) -> usize {
    let indent = |line: &str| line.chars().take_while(|c| c.is_whitespace()).count();
    let is_comment = |line: &str| ["//", "# ", "--", "* ", "/*"].iter().any(|start| line.trim_start().starts_with(start));
    let goes_on = |line: &String| {
        let text = line.trim_start();
        let word: String = text.chars().take_while(|c| c.is_alphanumeric()).collect();
        text.is_empty()
            || indent(line) > indent(&lines[0])
            || text.starts_with(['}', ')', ']', '{'])
            || ["else", "elif", "elsif", "except", "catch", "finally", "rescue", "ensure", "end", "where"].contains(&word.as_str())
            || (is_comment(&lines[0]) && is_comment(line))
    };
    let is_in_text = |above: &[String]| {
        ["\"\"\"", "'''", "`"].iter().any(|quote| above.iter().map(|line| line.matches(quote).count()).sum::<usize>() % 2 == 1)
    };
    let is_next = |&i: &usize| !(goes_on(&lines[i]) || is_in_text(&lines[..i]));
    let end = (1..lines.len()).find(is_next).unwrap_or(lines.len());
    // Blank lines go with what comes after them.
    lines[..end].iter().rposition(|line| !line.trim().is_empty()).map_or(end, |last| last + 1)
}

/// `position` is where an edit at `line` ends. Say where that is once those of `edits` further up are
/// made.
fn below_others(position: Position, edits: &[TextEdit], line: usize) -> Position {
    let above: Vec<TextEdit> = edits.iter().filter(|other| other.range.end.line < line).cloned().collect();
    moved_by_all(&above, position)
}

/// Where the last of `edits` ends once all of them are made.
pub fn end_of_edits(edits: &[TextEdit]) -> Option<Position> {
    let last = edits.iter().max_by_key(|edit| (edit.range.start.line, edit.range.start.column))?;
    Some(below_others(advance(last.range.start, &last.new_text), edits, last.range.start.line))
}

/// Someone who is in the middle of a line wants to see that finished, and what comes below it is the
/// next step. Cut `edits` there, and return what is left, for the text with `edits` made.
pub(crate) fn split_off_next_lines(
    edits: &mut Vec<TextEdit>,
    document: &[String],
    cursor: Position,
) -> Option<Vec<TextEdit>> {
    let line = document.get(cursor.line)?;
    let is_on_line = |edit: &&mut TextEdit| edit.range.start.line == cursor.line && edit.range.end.line == cursor.line;
    let edit = edits.iter_mut().find(is_on_line)?;
    let before: String = line.chars().take(edit.range.start.column).collect();
    let after: String = line.chars().skip(edit.range.end.column).collect();
    if before.trim().is_empty() || edit.new_text.starts_with('\n') {
        return None;
    }
    let is_typing = edit.range.start == cursor;
    let mut rest = Vec::new();
    let lines: Vec<String> = format!("{before}{}{after}", edit.new_text).split('\n').map(str::to_owned).collect();
    let (first, next) = lines.split_at(length_of_first(&lines));
    if next.iter().any(|line| !line.trim().is_empty()) {
        let first = first.join("\n");
        // The cursor should end up where the next line starts, so this takes in what stands behind it.
        edit.range.end.column = line.chars().count();
        edit.new_text = first[before.len()..].to_owned();
        let end = advance(edit.range.start, &edit.new_text);
        let text = format!("\n{}", next.join("\n"));
        rest.push(TextEdit::new(Range::empty_at(below_others(end, edits, cursor.line)), text));
    }
    if is_typing {
        let is_below = |edit: &TextEdit| edit.range.start.line > cursor.line;
        let (below, now): (Vec<_>, Vec<_>) = edits.drain(..).partition(is_below);
        *edits = now;
        rest.extend(below.into_iter().map(|edit| {
            let [start, end] = [edit.range.start, edit.range.end].map(|at| moved_by_all(edits, at));
            TextEdit::new(Range::new(start, end), edit.new_text)
        }));
    }
    (!rest.is_empty()).then_some(rest)
}

/// The same for new code with several of the pieces in it that were still to be written: one of
/// `edits` ends after the first of `names`.
pub(crate) fn split_off_next_piece(edits: &mut [TextEdit], names: &[String]) -> Option<TextEdit> {
    let (line, mut rest) = edits.iter_mut().find_map(|edit| Some((edit.range.start.line, split_piece(edit, names)?)))?;
    rest.range = Range::empty_at(below_others(rest.range.start, edits, line));
    Some(rest)
}

fn split_piece(edit: &mut TextEdit, names: &[String]) -> Option<TextEdit> {
    let lines: Vec<String> = edit.new_text.split('\n').map(str::to_owned).collect();
    let mut at = 0;
    while at < lines.len() {
        let is_blank = lines[at].trim().is_empty();
        let end = at + if is_blank { 1 } else { length_of_first(&lines[at..]) };
        let is_piece = parse_declaration_name(lines[at].trim()).is_some_and(|name| names.contains(&name));
        let next = &lines[end..];
        if is_piece && next.iter().any(|line| !line.trim().is_empty()) {
            let rest = format!("\n{}", next.join("\n"));
            edit.new_text = lines[..end].join("\n");
            return Some(TextEdit::new(Range::empty_at(advance(edit.range.start, &edit.new_text)), rest));
        }
        at = end;
    }
    None
}

/// Where `target` is once `edits` have been applied to `uri`.
pub(crate) fn after_edits(uri: &str, edits: &[TextEdit], mut target: JumpTarget) -> JumpTarget {
    if target.uri == uri {
        target.position = moved_by_all(edits, target.position);
    }
    target
}

/// A prediction as the model made it, with the text it was made for.
#[derive(Clone, Debug)]
pub struct Made {
    pub prediction: Prediction,
    pub document: Arc<Vec<String>>,
    pub cursor: Position,
    /// For a draft of something missing: the code that it was written for, by file.
    pub written_for: Vec<(DocumentUri, String)>,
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
        now.action = restated(&self.prediction.action, &self.document, lines, cursor)?;
        if matches!(now.action, PredictionAction::Jump { .. }) {
            now.id.push_str(JUMP_SUFFIX);
        }
        Some(now)
    }
}

/// Recent predictions, the one on screen, and the state of a Tab-Tab-Tab chain.
#[derive(Clone, Debug, Default)]
pub struct SpeculativeCache {
    /// With the text it applies to.
    shown: Option<(Prediction, Arc<Vec<String>>)>,
    made: VecDeque<Made>,
    rejected: VecDeque<String>,
    pending_jump: Option<JumpTarget>,
    /// Prefetched predictions keyed by `uri` -> `(target_line, prediction)`.
    prefetched: HashMap<DocumentUri, (usize, Made)>,
}

impl SpeculativeCache {
    /// The prediction on screen, restated for the text it was put up for.
    pub fn shown(&self) -> Option<&Prediction> {
        self.shown.as_ref().map(|(prediction, _)| prediction)
    }

    /// What is on screen if that is for `text`.
    pub fn shown_for(&self, text: &Arc<Vec<String>>) -> Option<&PredictionAction> {
        self.shown.as_ref().filter(|(_, shown_for)| shown_for == text).map(|(prediction, _)| &prediction.action)
    }

    /// The prediction on screen if it is the one with `id`, and the text that it applies to.
    pub fn shown_as(&self, id: &str) -> Option<&(Prediction, Arc<Vec<String>>)> {
        self.shown.as_ref().filter(|(prediction, _)| prediction.id == id)
    }

    pub fn set_shown(&mut self, prediction: Option<Prediction>, text: Arc<Vec<String>>) {
        self.shown = prediction.map(|prediction| (prediction, text));
    }

    /// Take whatever is on screen off it.
    pub fn take_shown(&mut self) -> Option<(Prediction, Arc<Vec<String>>)> {
        self.shown.take()
    }

    /// Take the prediction with `id` off screen, if it is the one there.
    pub fn hide(&mut self, id: &str) {
        self.shown.take_if(|(prediction, _)| prediction.id == id);
    }

    /// Where the user should go once the prediction with `id` has been accepted.
    pub fn next_jump_after(&self, id: &str) -> Option<JumpTarget> {
        let shown = self.shown()?;
        match &shown.action {
            PredictionAction::Edit { uri, edits, next_jump } if shown.id == id => {
                Some(after_edits(uri, edits, next_jump.clone()?))
            }
            // An editor that asks again as soon as the text changes sees the rest before it reports.
            PredictionAction::Jump { target } if shown.id.strip_suffix(JUMP_SUFFIX) == Some(id) => {
                Some(target.clone())
            }
            _ => None,
        }
    }

    pub fn remember(&mut self, made: Made) {
        self.made.push_front(made);
        self.made.truncate(REMEMBERED);
    }

    /// There turned out to be nothing to do at `target`, so nothing may lead there.
    pub fn withdraw_jump(&mut self, target: &JumpTarget) {
        let leads_there = |jump: &JumpTarget| jump.uri == target.uri && jump.position.line == target.position.line;
        self.pending_jump.take_if(|jump| leads_there(jump));
        if let Some((Prediction { action, .. }, _)) = &mut self.shown {
            match action {
                PredictionAction::Jump { target } if leads_there(target) => self.shown = None,
                PredictionAction::Edit { uri, edits, next_jump } => {
                    next_jump.take_if(|jump| leads_there(&after_edits(uri, edits, jump.clone())));
                }
                _ => {}
            }
        }
    }

    /// Stop offering the prediction with `id`.
    pub fn forget(&mut self, id: &str) {
        self.made.retain(|m| m.prediction.id != id);
    }

    /// Stop offering the prediction with `id`, and anything identical that a model comes up with.
    pub fn reject(&mut self, id: &str) {
        let made = self.made.iter().find(|m| m.prediction.id == id).map(|m| (&m.prediction, &m.document));
        let shown = self.shown_as(id).map(|(prediction, text)| (prediction, text));
        if let Some((prediction, text)) = made.or(shown) {
            let keys = rejection_keys(&prediction.action, text);
            self.remember_rejected(keys);
        }
        self.hide(id);
        self.forget(id);
    }

    /// Stop offering `action`, which was made for `text`.
    pub fn reject_action(&mut self, action: &PredictionAction, text: &[String]) {
        self.remember_rejected(rejection_keys(action, text));
    }

    fn remember_rejected(&mut self, keys: Vec<String>) {
        for key in keys {
            self.rejected.push_front(key);
        }
        self.rejected.truncate(REMEMBERED_REJECTIONS);
    }

    /// Whether the user has turned down everything in `action`, which was made for `text`.
    pub fn was_rejected(&self, action: &PredictionAction, text: &[String]) -> bool {
        let keys = rejection_keys(action, text);
        !keys.is_empty() && keys.iter().all(|key| self.rejected.contains(key))
    }

    /// The user asked for `action` again after rejecting it.
    pub fn forgive(&mut self, action: &PredictionAction, text: &[String]) {
        let keys = rejection_keys(action, text);
        self.rejected.retain(|key| !keys.contains(key));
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

    /// Whether what to do in `uri` once it reads like `text` is known already.
    pub fn is_ready_for(&self, uri: &str, text: &[String]) -> bool {
        self.prefetched.get(uri).is_some_and(|(_, made)| *made.document == text)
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

    /// Drop drafts for code that reads differently now. `is_as_it_was` tells for the text of a file.
    pub fn drop_outdated(&mut self, is_as_it_was: impl Fn(&str, &str) -> bool) {
        let is_current = |made: &Made| made.written_for.iter().all(|(uri, text)| is_as_it_was(uri, text));
        self.made.retain(is_current);
        self.prefetched.retain(|_, (_, made)| is_current(made));
    }

    /// Drop everything that came from the previous backend.
    pub fn clear(&mut self) {
        *self = Self { rejected: std::mem::take(&mut self.rejected), ..Self::default() };
    }
}

/// How the lines that `edit` touches would read with it.
pub(crate) fn lines_after(edit: &TextEdit, text: &[String]) -> String {
    let Range { start, end } = edit.range;
    let old = text.get(start.line..=end.line).unwrap_or_default();
    let local = |p: Position| Position::new(p.line - start.line, p.column);
    let moved = TextEdit::new(Range::new(local(start), local(end)), edit.new_text.as_str());
    apply_all(old, &[moved]).join("\n")
}

/// What makes two suggestions the same to the person looking at them, for each edit: how the lines
/// would read afterwards, which stays the same as they type along, and any text that would go.
fn rejection_keys(action: &PredictionAction, text: &[String]) -> Vec<String> {
    match action {
        PredictionAction::Edit { uri, edits, .. } => edits
            .iter()
            .map(|edit| {
                let old = text.get(edit.range.start.line..=edit.range.end.line).unwrap_or_default();
                let after = lines_after(edit, text);
                let gone = if edit.new_text.trim().is_empty() { old.join("\n") } else { String::new() };
                format!("edit {uri}\0{}\0{gone}", after.trim())
            })
            .collect(),
        // Lines move. What is on them, or what is to be written there, stays the same.
        PredictionAction::Jump { target: JumpTarget { uri, position, reason, preview, is_new, .. } } => {
            let what = preview.as_deref().or(reason.as_deref()).map_or(position.line.to_string(), |text| text.trim().to_owned());
            vec![if *is_new { format!("create {uri}") } else { format!("jump {uri} {what}") }]
        }
        PredictionAction::Keep => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Cause;

    #[test]
    fn extracts_inline_single_line_insertion() {
        let old = vec!["let x = ".to_owned()];
        let new = vec!["let x = compute_value(42);".to_owned()];
        let edits = compute_region_edits(5, &old, &new, false);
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

        let edits = compute_region_edits(10, &old, &new, false);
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
                has_more: false,
            },
            document: Arc::new(base.split('\n').map(str::to_owned).collect()),
            cursor: at,
            written_for: Vec::new(),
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
    fn a_statement_keeps_all_of_its_lines() {
        let length = |text: &str| length_of_first(&text.split('\n').map(str::to_owned).collect::<Vec<_>>());
        assert_eq!(length("total = 1\nprint(total)"), 1);
        assert_eq!(length("total = 1\n\nprint(total)"), 1);
        assert_eq!(length("call(\n    a,\n\n    b,\n)\nnext()"), 5);
        assert_eq!(length("try:\n    a()\nexcept Error:\n    b()\nnext()"), 4);
        assert_eq!(length("def a(self):\n    return 1\n\n@property\ndef b(self):"), 2);
        assert_eq!(length("#[test]\nfn a() {\n}"), 1);
        assert_eq!(length("text = \"\"\"\nusage: x\n\"\"\"\nnext()"), 3);
        assert_eq!(length("// One\n// two.\nnext();"), 2);
        assert_eq!(length("*a = 1;\n*b = 2;"), 1);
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
        let is_rejected = |line: &str, text: &str| {
            let at = Position::new(0, line.chars().count());
            cache.was_rejected(&made("p3", line, at, text).prediction.action, &[line.to_owned()])
        };
        assert!(is_rejected("x = ", "alpha()"));
        assert!(is_rejected("x = al", "pha()"));
        assert!(!is_rejected("y = ", "alpha()"));
    }

    #[test]
    fn turning_down_one_deletion_does_not_silence_the_others() {
        let text: Vec<String> = ["a", "b", "c", "d"].map(str::to_owned).to_vec();
        let delete = |line: usize| {
            let mut made = made("p", "a\nb\nc\nd", Position::new(0, 0), "");
            let range = Range::new(Position::new(line, 0), Position::new(line + 1, 0));
            let PredictionAction::Edit { edits, .. } = &mut made.prediction.action else { panic!() };
            *edits = vec![TextEdit::new(range, "")];
            made
        };
        let mut cache = SpeculativeCache::default();
        cache.remember(delete(1));
        cache.reject("p");
        assert!(cache.was_rejected(&delete(1).prediction.action, &text));
        assert!(!cache.was_rejected(&delete(2).prediction.action, &text));
    }

    #[test]
    fn a_jump_in_the_same_file_moves_with_the_edit_before_it() {
        let target = JumpTarget { uri: "a.rs".into(), position: Position::new(3, 0), reason: None, preview: None, is_new: false, cause: Cause::Other };
        let mut made = made("p1", "x\ny\nz\ncall", Position::new(0, 1), "1\n2");
        let PredictionAction::Edit { next_jump, .. } = &mut made.prediction.action else { panic!() };
        *next_jump = Some(target);
        let mut cache = SpeculativeCache::default();
        cache.set_shown(Some(made.prediction.clone()), Arc::clone(&made.document));
        assert_eq!(cache.next_jump_after("p1").unwrap().position.line, 4);

        cache.remember(made);
        let after = |text: &str, cursor: Position| {
            let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
            cache.recall("a.rs", &lines, cursor, 2).unwrap()
        };
        let typed = after("x1\n\ny\nz\ncall", Position::new(1, 0));
        let PredictionAction::Edit { next_jump: Some(target), .. } = &typed.action else { panic!() };
        assert_eq!(target.position.line, 4);
        let done = after("x1\n2\ny\nz\ncall", Position::new(1, 1));
        let PredictionAction::Jump { target } = &done.action else { panic!("{done:?}") };
        assert_eq!((done.id.as_str(), target.position.line), ("p1-jump", 4));
    }

    #[test]
    fn a_prefetched_edit_is_dropped_when_the_file_has_changed() {
        let target = JumpTarget { uri: "a.rs".into(), position: Position::new(0, 0), reason: None, preview: None, is_new: false, cause: Cause::Other };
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
