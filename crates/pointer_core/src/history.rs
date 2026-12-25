//! Algorithm 1: Incremental Difference Detection & Instant Difference Merge
//! (adapted from the NES framework, arXiv:2508.02473, and Supermaven's streaming edit log).
//!
//! Instead of diffing entire files on every keystroke or flooding prompts with noisy
//! single-character diffs, overlapping or nearby edits in the same file are merged into
//! a single cohesive active hunk (`active`). When the developer moves to a disjoint
//! region or another file, `active` is flushed to the bounded ring buffer `history`.
//!
//! Each hunk is rendered in NES's high-density line-numbered diff format:
//! ```text
//! 12-| fn foo(x: i32) {
//! 12+| fn foo(x: i32, y: i32) {
//! 13 |     x + 1
//! ```

use std::collections::{BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::prose::{is_code_like, is_prose_file};
use crate::types::DocumentUri;
use crate::words::{is_everyday, is_keyword, names_in_code};

/// A single cohesive edit hunk in a document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditHunk {
    pub uri: DocumentUri,
    /// 0-indexed first line of the hunk in the pre-edit document.
    pub start_line: usize,
    /// Original lines before this cohesive edit began.
    pub old_lines: Vec<String>,
    /// Current lines after the latest merged edit in this region.
    pub new_lines: Vec<String>,
    /// Context lines immediately preceding `start_line` (for readability in diffs).
    pub context_before: Vec<String>,
    /// Context lines immediately following the hunk.
    pub context_after: Vec<String>,
    /// Monotonic sequence number for recency ordering.
    pub sequence: u64,
}

impl EditHunk {
    /// End line (exclusive) in the post-edit document.
    pub fn post_end_line(&self) -> usize {
        self.start_line + self.new_lines.len()
    }

    /// Stay on the same code when `later` adds or removes lines above it.
    fn follow(&mut self, later: &EditHunk) {
        if self.uri == later.uri && self.start_line >= later.start_line + later.old_lines.len() {
            self.start_line = self.start_line + later.new_lines.len() - later.old_lines.len();
        }
    }

    /// True if this hunk is a no-op (e.g. user typed something and then deleted it back).
    pub fn is_noop(&self) -> bool {
        self.old_lines == self.new_lines
    }

    /// Format this hunk in NES high-density line-numbered diff format (1-indexed line numbers).
    pub fn format_nes_diff(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("--- {}\n", self.uri));
        let before_start = self.start_line.saturating_sub(self.context_before.len());
        for (i, line) in self.context_before.iter().enumerate() {
            let ln = before_start + i + 1;
            out.push_str(&format!("{ln} | {line}\n"));
        }
        for (i, line) in self.old_lines.iter().enumerate() {
            let ln = self.start_line + i + 1;
            out.push_str(&format!("{ln}-| {line}\n"));
        }
        for (i, line) in self.new_lines.iter().enumerate() {
            let ln = self.start_line + i + 1;
            out.push_str(&format!("{ln}+| {line}\n"));
        }
        let after_start = self.start_line + self.new_lines.len();
        for (i, line) in self.context_after.iter().enumerate() {
            let ln = after_start + i + 1;
            out.push_str(&format!("{ln} | {line}\n"));
        }
        out
    }

    /// Names in `lines`, those in strings and comments left out. In prose that is what looks like
    /// code, or else every word would count.
    fn names_in(&self, lines: &[String]) -> BTreeSet<String> {
        if is_prose_file(&self.uri) {
            return extract_identifiers(lines).into_iter().filter(|name| is_code_like(name)).collect();
        }
        names_in_code(lines, &self.uri)
    }

    /// Extract identifiers removed by this hunk.
    pub fn removed_symbols(&self) -> BTreeSet<String> {
        let (old, new) = (self.names_in(&self.old_lines), self.names_in(&self.new_lines));
        old.difference(&new).cloned().collect()
    }

    /// Names this hunk used to declare and no longer does. Other uses of them are now broken.
    pub fn removed_declarations(&self) -> BTreeSet<String> {
        self.removed_symbols()
            .into_iter()
            .filter(|name| self.old_lines.iter().any(|line| declares(line, name)))
            .collect()
    }

    /// Names that other places know something by which this hunk changed: what it declares was
    /// there before and is different now, or one name was put in place of another.
    pub fn affected_names(&self) -> BTreeSet<String> {
        let changed = |line: &&String| !self.new_lines.contains(line);
        let known = self.names_in(&self.old_lines);
        let is_redeclared = |name: &String| self.old_lines.iter().filter(changed).any(|line| declares(line, name));
        let replaced = self.detect_renames().into_iter().map(|(old, _)| old).filter(|name| !is_everyday(name));
        known.iter().filter(|name| is_redeclared(name)).cloned().chain(replaced).collect()
    }

    /// Extract identifiers added by this hunk.
    pub fn added_symbols(&self) -> BTreeSet<String> {
        let (old, new) = (self.names_in(&self.old_lines), self.names_in(&self.new_lines));
        new.difference(&old).cloned().collect()
    }

    /// Detect deterministic single-identifier renames `(old_id, new_id)` within paired lines.
    pub fn detect_renames(&self) -> Vec<(String, String)> {
        let mut renames = Vec::new();
        if self.old_lines.len() == self.new_lines.len() {
            for (old_line, new_line) in self.old_lines.iter().zip(self.new_lines.iter()) {
                if old_line == new_line {
                    continue;
                }
                let old_syms = extract_identifiers(std::slice::from_ref(old_line));
                let new_syms = extract_identifiers(std::slice::from_ref(new_line));
                let removed: Vec<&String> = old_syms.difference(&new_syms).collect();
                let added: Vec<&String> = new_syms.difference(&old_syms).collect();
                if removed.len() == 1 && added.len() == 1 && removed[0] != added[0] {
                    let pair = (removed[0].clone(), added[0].clone());
                    if !renames.contains(&pair) {
                        renames.push(pair);
                    }
                }
            }
        }
        renames
    }

    /// Extract identifiers that were added, removed, or changed in this hunk.
    /// These drive cross-file intent inference and jump candidate ranking.
    pub fn changed_symbols(&self) -> BTreeSet<String> {
        let (old, new) = (self.names_in(&self.old_lines), self.names_in(&self.new_lines));
        old.symmetric_difference(&new).cloned().collect()
    }
}

/// Configuration for the incremental edit history tracker.
#[derive(Clone, Debug)]
pub struct EditHistoryConfig {
    /// Maximum number of flushed historical hunks to retain.
    /// Ablations in arXiv:2508.02473 show 3-5 is optimal for location and 3-7 for edits.
    pub max_history: usize,
    /// Two edits in the same file within `merge_radius` lines are merged into one hunk.
    pub merge_radius: usize,
    /// Number of surrounding unchanged context lines to store per hunk.
    pub context_lines: usize,
    /// A hunk this long is a finished piece of work. What comes after it, even nearby, is kept
    /// apart, or the latest small change would drown in it.
    pub longest_hunk: usize,
}

impl Default for EditHistoryConfig {
    fn default() -> Self {
        Self {
            max_history: 6,
            merge_radius: 3,
            context_lines: 1,
            longest_hunk: 24,
        }
    }
}

/// Tracks cross-file edit trajectories using Incremental Difference Detection
/// and Instant Difference Merge.
#[derive(Clone, Debug)]
pub struct EditHistory {
    config: EditHistoryConfig,
    active: Option<EditHunk>,
    history: VecDeque<EditHunk>,
    next_seq: u64,
}

impl Default for EditHistory {
    fn default() -> Self {
        Self::new(EditHistoryConfig::default())
    }
}

impl EditHistory {
    pub fn new(config: EditHistoryConfig) -> Self {
        Self {
            config,
            active: None,
            history: VecDeque::new(),
            next_seq: 1,
        }
    }

    /// The files have other names now.
    pub fn rename_files(&mut self, name: impl Fn(&str) -> DocumentUri) {
        for hunk in self.history.iter_mut().chain(&mut self.active) {
            hunk.uri = name(&hunk.uri);
        }
    }

    /// Record a transition from `pre_lines` to `post_lines` in `uri`.
    pub fn record_edit(&mut self, uri: &str, pre_lines: &[String], post_lines: &[String]) {
        let Some(delta) = compute_localized_hunk(uri, pre_lines, post_lines, self.config.context_lines, self.next_seq) else {
            return;
        };
        self.next_seq += 1;

        if let Some(active) = &mut self.active
            && active.uri == delta.uri
            && active.new_lines.len() < self.config.longest_hunk
            && hunks_overlap_or_adjacent(active, &delta, self.config.merge_radius)
        {
            for hunk in &mut self.history {
                hunk.follow(&delta);
            }
            merge_into_active(active, &delta, pre_lines, post_lines, self.config.context_lines);
            if active.is_noop() {
                self.active = None;
            }
            return;
        }

        self.flush_active();
        for hunk in &mut self.history {
            hunk.follow(&delta);
        }
        self.active = Some(delta);
    }

    /// Flush the currently active hunk into the historical ring buffer.
    pub fn flush_active(&mut self) {
        if let Some(hunk) = self.active.take()
            && !hunk.is_noop()
        {
            self.history.push_back(hunk);
            while self.history.len() > self.config.max_history {
                self.history.pop_front();
            }
        }
    }

    /// Return up to `limit` most recent hunks in chronological order (oldest -> newest),
    /// including the currently active hunk if non-empty.
    pub fn recent_hunks(&self, limit: usize) -> Vec<&EditHunk> {
        let mut all: Vec<&EditHunk> = self.history.iter().collect();
        if let Some(active) = &self.active
            && !active.is_noop()
        {
            all.push(active);
        }
        let start = all.len().saturating_sub(limit);
        all[start..].to_vec()
    }

    /// What tells an edit made from now on from those before.
    pub fn now(&self) -> u64 {
        self.next_seq
    }

    /// The hunks that changed at or after `moment`, which came from `now`.
    pub fn since(&self, moment: u64) -> impl Iterator<Item = &EditHunk> {
        self.history.iter().chain(&self.active).filter(move |hunk| hunk.sequence >= moment && !hunk.is_noop())
    }

    /// Collect all changed symbols across the last `limit` hunks (for cross-file search).
    pub fn recent_changed_symbols(&self, limit: usize) -> BTreeSet<String> {
        let mut symbols = BTreeSet::new();
        for hunk in self.recent_hunks(limit) {
            symbols.extend(hunk.changed_symbols());
        }
        symbols
    }

    pub fn recent_affected_names(&self, limit: usize) -> BTreeSet<String> {
        self.recent_hunks(limit).into_iter().flat_map(EditHunk::affected_names).collect()
    }

    /// Collect identifiers removed across the last `limit` hunks (stale callers are prime jump targets).
    pub fn recent_removed_symbols(&self, limit: usize) -> BTreeSet<String> {
        let mut symbols = BTreeSet::new();
        for hunk in self.recent_hunks(limit) {
            symbols.extend(hunk.removed_symbols());
        }
        symbols
    }

    /// The lines written in each of the last `limit` hunks, newest first, with the symbols that
    /// changed in the hunks after it.
    pub fn lines_with_later_changes(&self, limit: usize) -> Vec<(DocumentUri, Vec<String>, BTreeSet<String>)> {
        let mut later = BTreeSet::new();
        let mut found = Vec::new();
        for hunk in self.recent_hunks(limit).into_iter().rev() {
            found.push((hunk.uri.clone(), hunk.new_lines.clone(), later.clone()));
            later.extend(hunk.changed_symbols());
        }
        found
    }

    /// Names whose declaration was removed or renamed across the last `limit` hunks.
    pub fn recent_removed_declarations(&self, limit: usize) -> BTreeSet<String> {
        self.recent_hunks(limit).into_iter().flat_map(EditHunk::removed_declarations).collect()
    }

    /// Summarize deterministic refactoring intent (renames, added/removed symbols) across recent hunks.
    pub fn format_refactor_signals(&self, limit: usize) -> String {
        let mut out = String::new();
        for hunk in self.recent_hunks(limit) {
            let renames = hunk.detect_renames();
            if !renames.is_empty() {
                for (old_id, new_id) in &renames {
                    out.push_str(&format!(
                        "- Renamed identifier `{old_id}` -> `{new_id}` in `{}`\n",
                        hunk.uri
                    ));
                }
            }
            let renamed_added: BTreeSet<&str> = renames.iter().map(|(_, n)| n.as_str()).collect();
            let renamed_removed: BTreeSet<&str> = renames.iter().map(|(o, _)| o.as_str()).collect();
            let added: Vec<String> = hunk
                .added_symbols()
                .into_iter()
                .filter(|s| !renamed_added.contains(s.as_str()))
                .collect();
            let removed: Vec<String> = hunk
                .removed_symbols()
                .into_iter()
                .filter(|s| !renamed_removed.contains(s.as_str()))
                .collect();
            if !added.is_empty() {
                out.push_str(&format!(
                    "- Added symbol(s) `{}` in `{}`\n",
                    added.join("`, `"),
                    hunk.uri
                ));
            }
            if !removed.is_empty() {
                out.push_str(&format!(
                    "- Removed symbol(s) `{}` in `{}`\n",
                    removed.join("`, `"),
                    hunk.uri
                ));
            }
        }
        out
    }

    /// Format the last `limit` hunks into a single NES-formatted trajectory string.
    pub fn format_trajectory(&self, limit: usize) -> String {
        let hunks = self.recent_hunks(limit);
        if hunks.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        for hunk in hunks {
            out.push_str(&hunk.format_nes_diff());
        }
        out
    }

    pub fn clear(&mut self) {
        self.active = None;
        self.history.clear();
    }
}

/// Compute the minimal localized changed line span between `pre` and `post`.
pub(crate) fn compute_localized_hunk(
    uri: &str,
    pre: &[String],
    post: &[String],
    context_lines: usize,
    sequence: u64,
) -> Option<EditHunk> {
    let prefix = pre.iter().zip(post.iter()).take_while(|(a, b)| a == b).count();
    if prefix == pre.len() && prefix == post.len() {
        return None;
    }

    let pre_rem = &pre[prefix..];
    let post_rem = &post[prefix..];
    let suffix = pre_rem
        .iter()
        .rev()
        .zip(post_rem.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let pre_end = pre.len() - suffix;
    let post_end = post.len() - suffix;

    let ctx_before_start = prefix.saturating_sub(context_lines);
    let context_before = post[ctx_before_start..prefix].to_vec();
    let ctx_after_end = (post_end + context_lines).min(post.len());
    let context_after = post[post_end..ctx_after_end].to_vec();

    Some(EditHunk {
        uri: uri.to_owned(),
        start_line: prefix,
        old_lines: pre[prefix..pre_end].to_vec(),
        new_lines: post[prefix..post_end].to_vec(),
        context_before,
        context_after,
        sequence,
    })
}

fn hunks_overlap_or_adjacent(active: &EditHunk, incoming: &EditHunk, radius: usize) -> bool {
    let a_start = active.start_line.saturating_sub(radius);
    let a_end = active.post_end_line().saturating_add(radius);
    let b_start = incoming.start_line;
    let b_end = incoming.start_line + incoming.old_lines.len().max(1);
    b_start <= a_end && b_end >= a_start
}

/// Merge `incoming` (which transformed `pre_lines` -> `post_lines`) into `active`,
/// preserving `active`'s original pre-edit baseline while expanding bounds if needed.
fn merge_into_active(
    active: &mut EditHunk,
    incoming: &EditHunk,
    pre_lines: &[String],
    post_lines: &[String],
    context_lines: usize,
) {
    let old_start = active.start_line;
    let old_post_end = active.post_end_line();
    let inc_start = incoming.start_line;
    let inc_pre_end = incoming.start_line + incoming.old_lines.len();
    let inc_post_end = incoming.start_line + incoming.new_lines.len();

    let merged_start = old_start.min(inc_start);
    let merged_pre_end = old_post_end.max(inc_pre_end);
    let line_delta = incoming.new_lines.len() as isize - incoming.old_lines.len() as isize;
    let merged_post_end = ((merged_pre_end as isize) + line_delta).max(inc_post_end as isize) as usize;

    // Reconstruct the original pre-edit lines covering `[merged_start, merged_pre_end)`:
    // - Lines before `old_start` were unchanged before `incoming`, so they live in `pre_lines`.
    // - Lines in `[old_start, old_post_end)` were originally `active.old_lines`.
    // - Lines after `old_post_end` up to `merged_pre_end` were unchanged before `incoming`.
    let mut new_old_lines = Vec::new();
    if merged_start < old_start {
        let end = old_start.min(pre_lines.len());
        new_old_lines.extend_from_slice(&pre_lines[merged_start..end]);
    }
    new_old_lines.extend_from_slice(&active.old_lines);
    if merged_pre_end > old_post_end {
        let start = old_post_end.min(pre_lines.len());
        let end = merged_pre_end.min(pre_lines.len());
        new_old_lines.extend_from_slice(&pre_lines[start..end]);
    }

    let clamped_post_end = merged_post_end.min(post_lines.len());
    let clamped_start = merged_start.min(clamped_post_end);
    let new_post_lines = post_lines[clamped_start..clamped_post_end].to_vec();

    // Trim any common prefix/suffix that cancelled out after merging.
    let trim_prefix = new_old_lines
        .iter()
        .zip(new_post_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let trim_suffix = new_old_lines[trim_prefix..]
        .iter()
        .rev()
        .zip(new_post_lines[trim_prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let final_start = clamped_start + trim_prefix;
    let final_old = new_old_lines[trim_prefix..new_old_lines.len() - trim_suffix].to_vec();
    let final_new = new_post_lines[trim_prefix..new_post_lines.len() - trim_suffix].to_vec();
    let final_post_end = (final_start + final_new.len()).min(post_lines.len());

    let ctx_before_start = final_start.saturating_sub(context_lines);
    active.start_line = final_start;
    active.old_lines = final_old;
    active.new_lines = final_new;
    active.context_before = post_lines[ctx_before_start..final_start.min(post_lines.len())].to_vec();
    active.context_after = post_lines[final_post_end..(final_post_end + context_lines).min(post_lines.len())].to_vec();
    active.sequence = incoming.sequence;
}

/// Extract meaningful code identifiers (length >= 3, not common keywords) from lines.
pub fn extract_identifiers(lines: &[String]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in lines {
        let mut current = String::new();
        for ch in line.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                current.push(ch);
            } else {
                push_if_identifier(&mut out, &mut current);
            }
        }
        push_if_identifier(&mut out, &mut current);
    }
    out
}

fn push_if_identifier(out: &mut BTreeSet<String>, token: &mut String) {
    if token.len() >= 3
        && !token.chars().next().is_some_and(|c| c.is_ascii_digit())
        && !is_keyword(token)
    {
        out.insert(std::mem::take(token));
    } else {
        token.clear();
    }
}

/// Whether `line` looks like it declares `name`, judged by the words around it so that it works
/// for any language: `let name`, `def name`, `name: Type`, `name = value`.
fn declares(line: &str, name: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    line.match_indices(name).any(|(at, _)| {
        let (before, after) = (&line[..at], line[at + name.len()..].trim_start());
        if before.ends_with(is_word) || line[at + name.len()..].starts_with(is_word) {
            return false;
        }
        let previous = before.trim_end().rsplit(|c| !is_word(c)).next().unwrap_or("");
        let has_keyword = before.ends_with(char::is_whitespace)
            && matches!(
                previous,
                "let" | "mut" | "const" | "static" | "var" | "val" | "fn" | "def" | "func" | "fun"
                    | "function" | "class" | "struct" | "enum" | "type" | "trait" | "interface" | "mod"
            );
        has_keyword
            || (after.starts_with(':') && !after.starts_with("::"))
            || (after.starts_with('=') && !after.starts_with("==") && !after.starts_with("=>"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(ToOwned::to_owned).collect()
    }

    #[test]
    fn merges_consecutive_edits_in_same_region() {
        let mut history = EditHistory::default();
        let v0 = lines("fn greet(name: &str) {\n    println!(\"hi {name}\");\n}");
        let v1 = lines("fn greet(name: &str, loud) {\n    println!(\"hi {name}\");\n}");
        let v2 = lines("fn greet(name: &str, loud: bool) {\n    println!(\"hi {name}\");\n}");

        history.record_edit("src/lib.rs", &v0, &v1);
        history.record_edit("src/lib.rs", &v1, &v2);

        let hunks = history.recent_hunks(5);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_lines, vec!["fn greet(name: &str) {"]);
        assert_eq!(hunks[0].new_lines, vec!["fn greet(name: &str, loud: bool) {"]);
        assert!(hunks[0].changed_symbols().contains("loud"));
    }

    #[test]
    fn flushes_when_switching_files_and_formats_nes_diff() {
        let mut history = EditHistory::default();
        let a0 = lines("struct Props {\n    label: String,\n}");
        let a1 = lines("struct Props {\n    label: String,\n    aria_label: String,\n}");
        history.record_edit("src/types.rs", &a0, &a1);

        let b0 = lines("fn render(p: Props) {\n    draw(p.label);\n}");
        let b1 = lines("fn render(p: Props) {\n    draw_accessible(p.label, p.aria_label);\n}");
        history.record_edit("src/button.rs", &b0, &b1);

        let hunks = history.recent_hunks(5);
        assert_eq!(hunks.len(), 2);
        let formatted = history.format_trajectory(5);
        assert!(formatted.contains("--- src/types.rs"));
        assert!(formatted.contains("3+|     aria_label: String,"));
        assert!(formatted.contains("--- src/button.rs"));
    }

    #[test]
    fn cancels_out_noop_edits() {
        let mut history = EditHistory::default();
        let v0 = lines("let x = 1;");
        let v1 = lines("let x = 12;");
        history.record_edit("a.rs", &v0, &v1);
        history.record_edit("a.rs", &v1, &v0);
        assert!(history.recent_hunks(5).is_empty());
    }

    #[test]
    fn only_removed_declarations_count_as_broken() {
        let removed = |old: &str, new: &str| {
            let mut history = EditHistory::default();
            history.record_edit("a.rs", &lines(old), &lines(new));
            history.recent_removed_declarations(5).into_iter().collect::<Vec<_>>()
        };
        assert_eq!(removed("fn load_user() {", "fn fetch_user() {"), ["load_user"]);
        assert_eq!(removed("  user_id: u32,", "  account: u32,"), ["user_id"]);
        assert!(removed("  log(total);\n  done();", "  done();").is_empty());
        assert!(removed("  Color::Red", "  Color::Blue").is_empty());
    }

    #[test]
    fn detects_identifier_renames_and_formats_refactor_signals() {
        let mut history = EditHistory::default();
        let v0 = lines("function getUser(userId: string) {\n  return fetch(userId);\n}");
        let v1 = lines("function getUser(accountId: string) {\n  return fetch(userId);\n}");
        history.record_edit("src/user.ts", &v0, &v1);

        let hunks = history.recent_hunks(5);
        assert_eq!(hunks.len(), 1);
        assert_eq!(
            hunks[0].detect_renames(),
            vec![("userId".to_owned(), "accountId".to_owned())]
        );
        let sig = history.format_refactor_signals(5);
        assert!(sig.contains("Renamed identifier `userId` -> `accountId` in `src/user.ts`"));
    }

    #[test]
    fn older_edits_keep_their_place_when_lines_are_added_above_them() {
        let text = |lines: &[&str]| lines.iter().map(|l| (*l).to_owned()).collect::<Vec<_>>();
        let body: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        let mut below = body.clone();
        below[15] = "changed".into();
        let above = [text(&["new", "newer"]), below.clone()].concat();
        let mut history = EditHistory::default();
        history.record_edit("a.rs", &body, &below);
        history.record_edit("a.rs", &below, &above);
        let starts: Vec<usize> = history.recent_hunks(5).iter().map(|h| h.start_line).collect();
        assert_eq!(starts, [17, 0]);
    }

    #[test]
    fn a_small_change_after_a_long_one_stands_by_itself() {
        let long: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        let mut tweaked = long.clone();
        tweaked[3] = "tweak".into();
        let mut history = EditHistory::default();
        history.record_edit("a.rs", &[], &long);
        history.record_edit("a.rs", &long, &tweaked);
        assert_eq!(history.recent_hunks(1)[0].new_lines, ["tweak"]);
    }
}
