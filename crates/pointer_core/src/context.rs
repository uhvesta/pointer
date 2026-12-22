//! Cross-File Intent & Context Engine.
//!
//! Combines:
//! 1. Multi-file open document snapshots & recent visit order (Supermaven stream model)
//! 2. Recently viewed viewport snapshots (passive reading context when glancing at APIs/types)
//! 3. On-disk `WorkspaceIndex` so **unopened** callers/types across the repo are discovered
//! 4. Structural scope-aware editable window snapping (complete functions/structs/blocks)
//! 5. Changed-symbol propagation from `EditHistory`, import neighborhood, and diagnostics
//! 6. Deterministic ranking of same-file and cross-file jump candidates
//! 7. Prefix-cache-aware token budgeting (stable context first, volatile context last)

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::breakage::{Breakage, find_breakages};
use crate::history::{EditHistory, EditHunk, compute_localized_hunk, extract_identifiers};
use crate::noise::LastEdit;
use crate::rebase::text_between;
use crate::types::{Diagnostic, DiagnosticSeverity, DocumentUri, JumpTarget, Position, Range, TriggerKind};
use crate::workspace_index::WorkspaceIndex;

/// Files whose text should not leave the computer. The editors have the same list as a setting.
const SECRET_FILES: [&str; 9] =
    [".env*", "*.env", "*.pem", "*.key", "*.p12", "*.pfx", "id_rsa*", "id_ed25519*", "credentials*"];

/// Snapshot of an open document tracked by Pointer.
#[derive(Clone, Debug)]
pub struct DocumentState {
    pub uri: DocumentUri,
    pub language_id: String,
    pub lines: Arc<Vec<String>>,
    pub version: u64,
    pub cursor: Position,
    pub diagnostics: Vec<Diagnostic>,
    /// Monotonic counter incremented on every open/edit/focus for recency ranking.
    pub last_touched: u64,
}

impl DocumentState {
    pub fn from_text(uri: DocumentUri, language_id: String, text: &str, version: u64, touched: u64) -> Self {
        Self {
            uri,
            language_id,
            lines: Arc::new(split_lines(text)),
            version,
            cursor: Position::default(),
            diagnostics: Vec::new(),
            last_touched: touched,
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The text inside `range`, or nothing if it lies outside the document.
    pub fn text_in(&self, range: Range) -> String {
        text_between(&self.lines, range)
    }
}

/// A recently viewed viewport region (Supermaven-style passive reading context).
#[derive(Clone, Debug)]
pub struct ViewportSnapshot {
    pub uri: DocumentUri,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub touched: u64,
}

/// A ranked cross-file (or distant same-file) snippet packed into the prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnippet {
    pub uri: DocumentUri,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub reason: String,
    pub score: u32,
}

/// A candidate next-edit location (same-file or cross-file) discovered locally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpCandidate {
    pub target: JumpTarget,
    pub score: u32,
    /// The user's own edit broke this place: it still uses a name they removed, or has an error
    /// about something they changed. Only these are worth offering without the model's say-so.
    pub broken_by_edit: bool,
}

/// Parameters controlling editable window size and prompt token budget.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContextConfig {
    /// Lines above cursor included in the editable region.
    pub editable_lines_above: usize,
    /// Lines below cursor included in the editable region.
    pub editable_lines_below: usize,
    /// Snap editable bounds to enclosing function/block boundaries (up to +8 lines each side).
    #[serde(default = "default_true")]
    pub scope_aware_window: bool,
    /// Lines of read-only file prefix above the editable region.
    pub prefix_lines: usize,
    /// Lines of read-only file suffix below the editable region.
    pub suffix_lines: usize,
    /// Number of recent merged edit hunks to include (ablation optimal: 3-5).
    pub history_hunks: usize,
    /// Approximate character budget for cross-file snippets (~4 chars/token).
    pub cross_file_char_budget: usize,
    /// Maximum cross-file/same-file jump candidates to include.
    pub max_jump_candidates: usize,
}

fn default_true() -> bool {
    true
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            editable_lines_above: 12,
            editable_lines_below: 16,
            scope_aware_window: true,
            prefix_lines: 60,
            suffix_lines: 40,
            history_hunks: 5,
            cross_file_char_budget: 7_500,
            max_jump_candidates: 8,
        }
    }
}

/// Fully assembled, prefix-cache-ordered context for a single prediction request.
#[derive(Clone, Debug)]
pub struct PredictionContext {
    pub uri: DocumentUri,
    pub language_id: String,
    pub document_version: u64,
    /// The whole document this context was built from.
    pub document: Arc<Vec<String>>,
    pub cursor: Position,
    pub trigger: TriggerKind,
    /// The latest edit, when it was in this file.
    pub last_edit: Option<LastEdit>,
    /// Stable cross-file snippets, deterministically sorted by `(uri, start_line)` for KV-cache hits.
    pub cross_file_snippets: Vec<ContextSnippet>,
    /// Declarations of what the code around the cursor uses, wherever they are.
    pub definitions: Vec<ContextSnippet>,
    /// How the code would have read with suggestions that the user turned down around here.
    pub turned_down: Vec<String>,
    /// Read-only lines above the editable region (`[prefix_start, editable_start)`).
    pub prefix_start_line: usize,
    pub file_prefix: String,
    /// Editable region `[editable_start_line, editable_end_line)` (0-indexed lines, exclusive end).
    pub editable_start_line: usize,
    pub editable_end_line: usize,
    pub editable_lines: Vec<String>,
    /// Cursor position relative to `editable_start_line`.
    pub cursor_in_editable: Position,
    /// Read-only lines below the editable region (`[editable_end_line, suffix_end)`).
    pub file_suffix: String,
    /// Active diagnostics in the current file (and top cross-file errors).
    pub diagnostics: Vec<(DocumentUri, Diagnostic)>,
    /// NES-formatted recent merged edit trajectory.
    pub edit_trajectory: String,
    /// The edits behind `edit_trajectory`, oldest first.
    pub recent_edits: Vec<EditHunk>,
    /// Ranked same-file and cross-file jump candidates.
    pub jump_candidates: Vec<JumpCandidate>,
    /// Changed identifiers from recent edits (used by online confidence calibrator).
    pub changed_symbols: BTreeSet<String>,
    /// Deterministic summary of detected renames and added/removed symbols.
    pub refactor_signals: String,
    /// Recently yanked/copied text snippet `(source_uri, text)` if still fresh.
    pub recent_yank: Option<(DocumentUri, String)>,
    /// Compact uncommitted `git diff --unified=2` snapshot refreshed on workspace index / save.
    pub git_diff_context: Option<String>,
}

/// Maintains live open documents, passive viewport history, yank memory, git diff, and on-disk `WorkspaceIndex`.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceContext {
    documents: HashMap<DocumentUri, DocumentState>,
    recent_viewports: VecDeque<ViewportSnapshot>,
    recent_yank: Option<(DocumentUri, String, u64)>,
    git_diff_context: Option<String>,
    index: WorkspaceIndex,
    touch_clock: u64,
}

impl WorkspaceContext {
    /// Scan a workspace root on disk so unopened callers and types are available for cross-file intent.
    pub fn index_workspace(&mut self, root: &Path) {
        self.index.index_directory(root);
        // What is open may be newer than what is on disk.
        for (uri, document) in &self.documents {
            self.index.index_file_content(uri.clone(), &document.text());
        }
        self.refresh_git_diff();
    }

    pub fn set_git_diff_context(&mut self, diff: Option<String>) {
        self.git_diff_context = diff.and_then(|d| {
            let trimmed = d.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(truncate_at_line_boundary(trimmed, 1_500))
            }
        });
    }

    /// Capture a compact `git diff --unified=2` from the workspace root if it is a git repo.
    pub fn refresh_git_diff(&mut self) {
        let Some(root) = self.index.root() else {
            self.git_diff_context = None;
            return;
        };
        // This runs in whatever project is open, so follow none of its settings that run programs,
        // and leave out files that tend to hold secrets.
        let output = std::process::Command::new("git")
            .args(["-c", "core.fsmonitor=false", "-C", &root.to_string_lossy()])
            .args(["diff", "--unified=2", "--no-color", "--no-ext-diff", "--no-textconv", "--", "."])
            .args(SECRET_FILES.map(|pattern| format!(":(exclude,icase,glob)**/{pattern}")))
            .output();
        match output {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                self.set_git_diff_context(Some(text.into_owned()));
            }
            _ => {
                self.git_diff_context = None;
            }
        }
    }

    /// Refresh the on-disk index and git diff context when a file is saved.
    pub fn did_save(&mut self, uri: &str) {
        if let Some(doc) = self.documents.get(uri) {
            self.index.index_file_content(uri.to_owned(), &doc.lines.join("\n"));
        } else if let Some(root) = self.index.root() {
            let path = root.join(uri);
            if let Ok(text) = std::fs::read_to_string(path) {
                self.index.index_file_content(uri.to_owned(), &text);
            }
        }
        self.refresh_git_diff();
    }

    pub fn has_file(&self, uri: &str) -> bool {
        self.documents.contains_key(uri) || self.index.file(uri).is_some()
    }

    pub fn file_line_count(&self, uri: &str) -> Option<usize> {
        self.documents
            .get(uri)
            .map(|d| d.lines.len())
            .or_else(|| self.index.file(uri).map(|f| f.lines.len()))
    }

    pub fn indexed_file_count(&self) -> usize {
        self.index.file_count()
    }

    pub fn open_document(&mut self, uri: DocumentUri, language_id: String, text: &str, version: u64) {
        self.touch_clock += 1;
        let state = DocumentState::from_text(uri.clone(), language_id, text, version, self.touch_clock);
        self.index.index_file_content(uri.clone(), text);
        self.documents.insert(uri, state);
    }

    pub fn close_document(&mut self, uri: &str) {
        self.documents.remove(uri);
    }

    pub fn update_document(
        &mut self,
        uri: &str,
        text: &str,
        version: u64,
        history: &mut EditHistory,
    ) {
        self.touch_clock += 1;
        let new_lines = split_lines(text);
        if let Some(doc) = self.documents.get_mut(uri) {
            history.record_edit(uri, &doc.lines, &new_lines);
            move_diagnostics(&mut doc.diagnostics, &doc.lines, &new_lines);
            doc.lines = Arc::new(new_lines);
            doc.version = version;
            doc.last_touched = self.touch_clock;
        } else {
            let state = DocumentState {
                uri: uri.to_owned(),
                language_id: infer_language_from_uri(uri).to_owned(),
                lines: Arc::new(new_lines),
                version,
                cursor: Position::default(),
                diagnostics: Vec::new(),
                last_touched: self.touch_clock,
            };
            self.documents.insert(uri.to_owned(), state);
        }
        self.index.index_file_content(uri.to_owned(), text);
    }

    pub fn update_cursor(&mut self, uri: &str, cursor: Position) {
        self.touch_clock += 1;
        if let Some(doc) = self.documents.get_mut(uri) {
            doc.cursor = cursor;
            doc.last_touched = self.touch_clock;
        }
    }

    /// Record a viewport region the developer recently viewed (even without editing it).
    pub fn record_viewport(&mut self, uri: &str, start_line: usize, end_line: usize) {
        self.touch_clock += 1;
        let lines = self
            .documents
            .get(uri)
            .map(|d| &*d.lines)
            .or_else(|| self.index.file(uri).map(|f| &f.lines));
        let Some(lines) = lines else { return };
        if lines.is_empty() {
            return;
        }
        let s = start_line.min(lines.len() - 1);
        let e = end_line.max(s + 1).min(lines.len()).min(s + 30);
        let mut content = String::new();
        for (i, line) in lines[s..e].iter().enumerate() {
            content.push_str(&format!("{:>4} | {line}\n", s + i + 1));
        }
        self.recent_viewports.retain(|v| v.uri != uri);
        self.recent_viewports.push_back(ViewportSnapshot {
            uri: uri.to_owned(),
            start_line: s,
            end_line: e,
            content,
            touched: self.touch_clock,
        });
        while self.recent_viewports.len() > 8 {
            self.recent_viewports.pop_front();
        }
    }

    /// Record recently yanked/copied code for cross-file intent inference.
    pub fn record_yank(&mut self, uri: &str, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        self.touch_clock += 1;
        let truncated_lines: String = trimmed.lines().take(30).collect::<Vec<_>>().join("\n");
        let truncated: String = truncated_lines.chars().take(1_500).collect();
        self.recent_yank = Some((uri.to_owned(), truncated, self.touch_clock));
    }

    pub fn update_diagnostics(&mut self, uri: &str, diagnostics: Vec<Diagnostic>) {
        if let Some(doc) = self.documents.get_mut(uri) {
            doc.diagnostics = diagnostics;
        }
    }

    pub fn document(&self, uri: &str) -> Option<&DocumentState> {
        self.documents.get(uri)
    }

    /// Put other text into an open document, and return what was there. For a look at what a
    /// suggestion would lead to; put the old text back afterwards.
    pub(crate) fn swap_lines(&mut self, uri: &str, lines: Arc<Vec<String>>) -> Option<Arc<Vec<String>>> {
        Some(std::mem::replace(&mut self.documents.get_mut(uri)?.lines, lines))
    }

    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    /// Build a complete, prefix-cache-friendly `PredictionContext` for `uri` at `cursor`.
    /// Supports both open buffers and unopened files indexed on disk by `WorkspaceIndex`.
    pub fn build_context(
        &self,
        uri: &str,
        cursor: Position,
        trigger: TriggerKind,
        history: &EditHistory,
        config: &ContextConfig,
    ) -> Option<PredictionContext> {
        let owned_doc: DocumentState;
        let doc = if let Some(open) = self.documents.get(uri) {
            open
        } else {
            let indexed = self.index.file(uri)?;
            owned_doc = DocumentState {
                uri: uri.to_owned(),
                language_id: infer_language_from_uri(uri).to_owned(),
                lines: Arc::new(indexed.lines.clone()),
                version: 0,
                cursor,
                diagnostics: Vec::new(),
                last_touched: self.touch_clock,
            };
            &owned_doc
        };

        let total_lines = doc.lines.len().max(1);
        let clamped_line = cursor.line.min(total_lines - 1);
        let line_len = doc.lines.get(clamped_line).map_or(0, |l| l.chars().count());
        let clamped_cursor = Position::new(clamped_line, cursor.column.min(line_len));

        // 16-line block-quantized editable window for KV-cache prefix stability across keystrokes.
        let raw_start = clamped_line.saturating_sub(config.editable_lines_above);
        let mut editable_start = (raw_start / 16) * 16;
        let raw_end = (clamped_line + config.editable_lines_below + 1).min(doc.lines.len());
        let mut editable_end = (raw_end.div_ceil(16) * 16)
            .min(doc.lines.len())
            .max(editable_start + 1)
            .min(doc.lines.len());
        if config.scope_aware_window && !doc.lines.is_empty() {
            (editable_start, editable_end) = snap_editable_bounds(&doc.lines, editable_start, editable_end, 8);
        }

        let editable_lines = if doc.lines.is_empty() {
            vec![String::new()]
        } else {
            doc.lines[editable_start..editable_end].to_vec()
        };

        // Quantize prefix start down to a 32-line boundary.
        let prefix_start = (editable_start.saturating_sub(config.prefix_lines) / 32) * 32;
        let file_prefix = doc.lines[prefix_start..editable_start].join("\n");
        let suffix_end = (editable_end + config.suffix_lines).min(doc.lines.len());
        let file_suffix = doc.lines[editable_end..suffix_end].join("\n");

        let changed_symbols = history.recent_changed_symbols(config.history_hunks);
        let removed_symbols = history.recent_removed_symbols(config.history_hunks);
        let broken = Broken {
            names: history.recent_removed_declarations(config.history_hunks),
            breakages: history
                .recent_hunks(config.history_hunks)
                .into_iter()
                .filter_map(|hunk| Some(find_breakages(hunk, &self.documents.get(&hunk.uri)?.lines)))
                .flatten()
                .collect(),
        };
        // Adding a parameter called `id` changes no name long enough to search for, but it does
        // change every caller.
        let signature_changed = history.recent_hunks(1).last().is_some_and(|hunk| {
            // So does a new field, for everywhere a struct is built.
            hunk.uri == doc.uri
                && (hunk.new_lines.iter().any(|l| parse_declaration_name(l.trim()).is_some())
                    || is_in_type_with_fields(&doc.lines, hunk.start_line))
        });
        let local_symbols = extract_identifiers(&editable_lines);
        let imports = extract_import_tokens(&doc.lines);

        let (cross_file_snippets, jump_candidates) = self.gather_cross_file_signals(
            doc,
            clamped_cursor,
            editable_start,
            editable_end,
            &changed_symbols,
            &removed_symbols,
            &broken,
            signature_changed,
            &local_symbols,
            &imports,
            config,
        );

        let visible = prefix_start..suffix_end;
        let definitions = self.definitions_near(doc, clamped_cursor, visible, &cross_file_snippets, &imports);

        let mut diagnostics = Vec::new();
        for d in &doc.diagnostics {
            diagnostics.push((doc.uri.clone(), d.clone()));
        }
        let mut other_uris: Vec<&String> = self.documents.keys().filter(|u| u.as_str() != uri).collect();
        other_uris.sort();
        for other_uri in other_uris {
            if let Some(other) = self.documents.get(other_uri) {
                for d in &other.diagnostics {
                    if d.severity == DiagnosticSeverity::Error {
                        diagnostics.push((other.uri.clone(), d.clone()));
                    }
                }
            }
        }
        diagnostics.truncate(16);

        let recent_yank = self.recent_yank.as_ref().and_then(|(src, text, touched)| {
            if touched + 20 >= self.touch_clock {
                Some((src.clone(), text.clone()))
            } else {
                None
            }
        });

        Some(PredictionContext {
            uri: doc.uri.clone(),
            language_id: doc.language_id.clone(),
            document_version: doc.version,
            document: Arc::clone(&doc.lines),
            cursor: clamped_cursor,
            trigger,
            last_edit: history.recent_hunks(1).last().filter(|h| h.uri == doc.uri).map(|h| LastEdit {
                start_line: h.start_line,
                old_lines: h.old_lines.clone(),
                new_lines: h.new_lines.clone(),
            }),
            cross_file_snippets,
            definitions,
            turned_down: Vec::new(),
            prefix_start_line: prefix_start,
            file_prefix,
            editable_start_line: editable_start,
            editable_end_line: editable_end,
            editable_lines,
            cursor_in_editable: Position::new(clamped_line - editable_start, clamped_cursor.column),
            file_suffix,
            diagnostics,
            edit_trajectory: history.format_trajectory(config.history_hunks),
            recent_edits: history.recent_hunks(config.history_hunks).into_iter().cloned().collect(),
            jump_candidates,
            changed_symbols,
            refactor_signals: history.format_refactor_signals(config.history_hunks),
            recent_yank,
            git_diff_context: self.git_diff_context.clone(),
        })
    }

    /// Find what the names around the cursor stand for. `visible` lines of the file, and what is in
    /// `shown`, are in the prompt already.
    fn definitions_near(
        &self,
        active: &DocumentState,
        cursor: Position,
        visible: std::ops::Range<usize>,
        shown: &[ContextSnippet],
        imports: &BTreeSet<String>,
    ) -> Vec<ContextSnippet> {
        let mut found: Vec<ContextSnippet> = Vec::new();
        let mut budget = MAX_DEFINITION_CHARS;
        for name in names_near(&active.lines, cursor) {
            if found.len() >= MAX_DEFINITIONS {
                break;
            }
            // A name that many places declare, like `new`, says nothing without its type.
            let extension = |uri: &str| uri.rsplit('.').next().unwrap_or_default().to_owned();
            let is_near = |uri: &str| uri == active.uri || uri_matches_imports(uri, imports);
            let hits = self.index.declarations_of(&name);
            let same_language: Vec<_> =
                hits.iter().filter(|h| related(&extension(&h.uri), &extension(&active.uri))).collect();
            let near: Vec<_> = same_language.iter().copied().filter(|h| is_near(&h.uri)).collect();
            let candidates = if near.is_empty() { same_language } else { near };
            if candidates.len() > 2 {
                continue;
            }
            for hit in candidates {
                let open = self.documents.get(&hit.uri).map(|d| &*d.lines);
                let Some(lines) = open.or_else(|| self.index.file(&hit.uri).map(|f| &f.lines)) else { continue };
                if hit.uri == active.uri && visible.contains(&hit.line) {
                    continue;
                }
                let (start, end) = declaration_bounds(lines, hit.line);
                let covers = |s: &ContextSnippet| s.uri == hit.uri && s.start_line <= hit.line && end <= s.end_line;
                if shown.iter().chain(&found).any(covers) {
                    continue;
                }
                let reason = format!("defines `{name}`");
                let snippet = make_snippet(&hit.uri, lines, start..end, reason, 0);
                if let Some(left) = budget.checked_sub(snippet.content.len()) {
                    budget = left;
                    found.push(snippet);
                }
            }
        }
        found
    }

    #[allow(clippy::too_many_arguments, reason = "internal context gathering helper with explicit signals")]
    fn gather_cross_file_signals(
        &self,
        active: &DocumentState,
        cursor: Position,
        editable_start: usize,
        editable_end: usize,
        changed_symbols: &BTreeSet<String>,
        removed_symbols: &BTreeSet<String>,
        broken: &Broken,
        signature_changed: bool,
        local_symbols: &BTreeSet<String>,
        imports: &BTreeSet<String>,
        config: &ContextConfig,
    ) -> (Vec<ContextSnippet>, Vec<JumpCandidate>) {
        let mut raw_snippets: Vec<ContextSnippet> = Vec::new();
        let mut candidates: Vec<JumpCandidate> = Vec::new();

        // An error counts as the user's own doing when it, or its line, names something they edited.
        let enclosing_names = extract_enclosing_declaration_symbols(&active.lines, cursor.line);
        let is_broken_by_edit = |diag: &Diagnostic, line: Option<&String>| {
            let mentions = |text: &str| {
                first_matching_symbol(text, changed_symbols).is_some()
                    || (!changed_symbols.is_empty() && first_matching_symbol(text, &enclosing_names).is_some())
            };
            diag.severity == DiagnosticSeverity::Error
                && (mentions(&diag.message) || line.is_some_and(|l| mentions(l)))
        };

        // 1. Same-file jump candidates outside the editable window.
        for diag in &active.diagnostics {
            if diag.range.start.line < editable_start || diag.range.start.line >= editable_end {
                let preview = active.lines.get(diag.range.start.line).cloned();
                let score = if diag.severity == DiagnosticSeverity::Error { 120 } else { 60 };
                candidates.push(JumpCandidate {
                    target: JumpTarget {
                        uri: active.uri.clone(),
                        position: diag.range.start,
                        reason: Some(format!("diagnostic: {}", diag.message)),
                        preview,
                    },
                    score,
                    broken_by_edit: is_broken_by_edit(diag, active.lines.get(diag.range.start.line)),
                });
            }
        }
        if !changed_symbols.is_empty() || signature_changed || !broken.breakages.is_empty() {
            let enclosing_symbols = extract_enclosing_declaration_symbols(&active.lines, cursor.line);
            let mut same_file_query = changed_symbols.clone();
            same_file_query.extend(broken.breakages.iter().map(|b| b.name().to_owned()));
            for sym in &enclosing_symbols {
                same_file_query.insert(sym.clone());
            }
            for (idx, line) in active.lines.iter().enumerate() {
                if idx >= editable_start && idx < editable_end {
                    continue;
                }
                if let Some(sym) = first_matching_symbol(line, &same_file_query) {
                    let is_direct = changed_symbols.contains(&sym);
                    let dist = idx.abs_diff(cursor.line);
                    let proximity_bonus = 40u32.saturating_sub((dist / 10) as u32);
                    let base = if is_direct { 70 } else { 65 };
                    candidates.push(JumpCandidate {
                        target: JumpTarget {
                            uri: active.uri.clone(),
                            position: Position::new(idx, find_symbol_col(line, &sym)),
                            reason: Some(if is_direct {
                                format!("references recently edited symbol `{sym}`")
                            } else {
                                format!("same-file call site of modified `{sym}`")
                            }),
                            preview: Some(line.trim().to_owned()),
                        },
                        score: base + proximity_bonus,
                        broken_by_edit: broken.is_at(&sym, &active.lines, idx),
                    });
                }
            }
        }

        // 2. Recently viewed viewport snapshots in other files (Supermaven passive context).
        for vp in &self.recent_viewports {
            if vp.uri == active.uri {
                continue;
            }
            let recency_score = if vp.touched + 6 >= self.touch_clock { 65 } else { 40 };
            raw_snippets.push(ContextSnippet {
                uri: vp.uri.clone(),
                start_line: vp.start_line,
                end_line: vp.end_line,
                content: vp.content.clone(),
                reason: "recently viewed viewport".to_owned(),
                score: recency_score,
            });
        }

        // 3. Cross-file snippets & jump candidates across all other open buffers.
        let mut wanted = changed_symbols.clone();
        wanted.extend(broken.breakages.iter().map(|b| b.name().to_owned()));
        if signature_changed {
            wanted.extend(extract_enclosing_declaration_symbols(&active.lines, cursor.line));
        }
        let mut open_uris: BTreeSet<String> = BTreeSet::new();
        open_uris.insert(active.uri.clone());

        for (other_uri, other) in &self.documents {
            if other_uri == &active.uri {
                continue;
            }
            open_uris.insert(other_uri.clone());
            let import_boost = if uri_matches_imports(other_uri, imports) { 35 } else { 0 };
            let recency_boost = if other.last_touched + 10 >= self.touch_clock { 15 } else { 0 };

            for diag in &other.diagnostics {
                let sev_score = match diag.severity {
                    DiagnosticSeverity::Error => 140,
                    DiagnosticSeverity::Warning => 75,
                    _ => 30,
                };
                let score = sev_score + import_boost + recency_boost;
                let line = diag.range.start.line.min(other.lines.len().saturating_sub(1));
                candidates.push(JumpCandidate {
                    target: JumpTarget {
                        uri: other.uri.clone(),
                        position: diag.range.start,
                        reason: Some(format!("cross-file {}: {}", severity_label(diag.severity), diag.message)),
                        preview: other.lines.get(line).map(|l| l.trim().to_owned()),
                    },
                    score,
                    broken_by_edit: is_broken_by_edit(diag, other.lines.get(line)),
                });
                raw_snippets.push(make_window_snippet(
                    &other.uri,
                    &other.lines,
                    line,
                    4,
                    format!("diagnostic: {}", diag.message),
                    score,
                ));
            }

            let mut matched_lines: BTreeMap<usize, (String, u32)> = BTreeMap::new();
            for (idx, line) in other.lines.iter().enumerate() {
                if let Some(sym) = first_matching_symbol(line, &wanted) {
                    let removed_boost = if removed_symbols.contains(&sym) { 25 } else { 0 };
                    let score = 95 + import_boost + recency_boost + removed_boost;
                    matched_lines.entry(idx).or_insert((format!("uses changed symbol `{sym}`"), score));
                    candidates.push(JumpCandidate {
                        target: JumpTarget {
                            uri: other.uri.clone(),
                            position: Position::new(idx, find_symbol_col(line, &sym)),
                            reason: Some(format!("cross-file reference to `{sym}`")),
                            preview: Some(line.trim().to_owned()),
                        },
                        score,
                        broken_by_edit: broken.is_at(&sym, &other.lines, idx),
                    });
                } else if import_boost > 0
                    && let Some(sym) = first_matching_symbol(line, local_symbols)
                {
                    let score = 45 + import_boost + recency_boost;
                    matched_lines.entry(idx).or_insert((format!("imported symbol `{sym}`"), score));
                }
            }

            // One snippet for matches that are close together, up to a size.
            let mut windows: Vec<(usize, usize, String, u32)> = Vec::new();
            for (line, (reason, score)) in matched_lines {
                match windows.last_mut() {
                    Some((first, last, _, best)) if line <= *last + 8 && line - *first < 32 => {
                        *last = line;
                        *best = score.max(*best);
                    }
                    _ => windows.push((line, line, reason, score)),
                }
            }
            for (first, last, reason, score) in windows {
                let (center, radius) = (first.midpoint(last), (last - first).div_ceil(2) + 4);
                raw_snippets.push(make_window_snippet(&other.uri, &other.lines, center, radius, reason, score));
            }
        }

        // 4. Unopened workspace files on disk via `WorkspaceIndex`!
        if (!wanted.is_empty() || signature_changed) && self.index.file_count() > 0 {
            let enclosing_symbols = extract_enclosing_declaration_symbols(&active.lines, cursor.line);
            let mut query_symbols = wanted.clone();
            for sym in &enclosing_symbols {
                query_symbols.insert(sym.clone());
            }
            let disk_hits = self.index.find_symbol_hits(&query_symbols, &open_uris, 16);
            for (sym, hit) in disk_hits {
                let Some(indexed) = self.index.file(&hit.uri) else { continue };
                let import_boost = if uri_matches_imports(&hit.uri, imports) { 25 } else { 0 };
                let is_direct = changed_symbols.contains(&sym);
                let removed_boost = if removed_symbols.contains(&sym) { 25 } else { 0 };
                let base_score = if is_direct { 85 } else { 80 };
                let score = base_score + import_boost + removed_boost;
                let line_text = indexed.lines.get(hit.line).map(|l| l.as_str()).unwrap_or("");
                let reason = if is_direct {
                    format!("workspace file references edited symbol `{sym}`")
                } else {
                    format!("workspace file references enclosing declaration `{sym}`")
                };
                candidates.push(JumpCandidate {
                    target: JumpTarget {
                        uri: hit.uri.clone(),
                        position: Position::new(hit.line, find_symbol_col(line_text, &sym)),
                        reason: Some(reason),
                        preview: Some(line_text.trim().to_owned()),
                    },
                    score,
                    broken_by_edit: broken.is_at(&sym, &indexed.lines, hit.line),
                });
                raw_snippets.push(make_window_snippet(
                    &hit.uri,
                    &indexed.lines,
                    hit.line,
                    3,
                    if is_direct {
                        format!("unopened workspace file uses `{sym}`")
                    } else {
                        format!("unopened workspace file uses enclosing `{sym}`")
                    },
                    score,
                ));
            }
        }

        // 5. Compact outlines of unopened modules directly imported by the active file.
        if !imports.is_empty() && self.index.file_count() > 0 {
            let imported_outlines = self.index.find_imported_outlines(imports, &open_uris, 3);
            for (uri, outline) in imported_outlines {
                let end_line = outline.lines().count();
                raw_snippets.push(ContextSnippet {
                    uri,
                    start_line: 0,
                    end_line,
                    content: outline,
                    reason: "imported module outline".to_owned(),
                    score: 60,
                });
            }
        }

        // Select highest-scoring snippets within char budget, then sort deterministically
        // by `(uri, start_line)` so the prompt prefix stays KV-cache stable across keystrokes!
        raw_snippets.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.uri.cmp(&b.uri)));
        let mut chosen = Vec::new();
        let mut used_chars = 0usize;
        for snip in raw_snippets {
            if used_chars + snip.content.len() > config.cross_file_char_budget && !chosen.is_empty() {
                continue;
            }
            if chosen.iter().any(|c: &ContextSnippet| c.uri == snip.uri && c.start_line <= snip.end_line && snip.start_line <= c.end_line) {
                continue;
            }
            used_chars += snip.content.len();
            chosen.push(snip);
        }
        chosen.sort_by(|a, b| a.uri.cmp(&b.uri).then_with(|| a.start_line.cmp(&b.start_line)));

        // Deduplicate & rank jump candidates. The place that uses a name needs the follow-up, not
        // the import of it, unless the name itself is gone.
        for candidate in &mut candidates {
            if candidate.broken_by_edit {
                candidate.score += 30;
            }
            let preview = candidate.target.preview.as_deref().unwrap_or_default().trim_start();
            if !candidate.broken_by_edit && ["import ", "use ", "from ", "#include"].iter().any(|s| preview.starts_with(s)) {
                candidate.score = candidate.score.saturating_sub(40);
            }
        }
        candidates.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.target.uri.cmp(&b.target.uri)));
        let mut deduped: Vec<JumpCandidate> = Vec::new();
        for cand in candidates {
            if deduped.iter().any(|d| d.target.uri == cand.target.uri && d.target.position.line.abs_diff(cand.target.position.line) <= 2) {
                continue;
            }
            deduped.push(cand);
            if deduped.len() >= config.max_jump_candidates {
                break;
            }
        }

        (chosen, deduped)
    }
}

fn truncate_at_line_boundary(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_owned();
    }
    let mut out = String::with_capacity(max_chars);
    for line in text.lines() {
        if out.len() + line.len() + 1 > max_chars && !out.is_empty() {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Expand `[start, end)` by up to `max_expand` lines in each direction to align with
/// enclosing top-level/block boundaries (`fn`, `struct`, `impl`, `def`, `class`, `}`).
fn snap_editable_bounds(lines: &[String], start: usize, end: usize, max_expand: usize) -> (usize, usize) {
    let mut new_start = start;
    if start > 0 {
        let floor = start.saturating_sub(max_expand);
        for i in (floor..=start).rev() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with("pub fn ")
                || t.starts_with("fn ")
                || t.starts_with("def ")
                || t.starts_with("class ")
                || t.starts_with("struct ")
                || t.starts_with("pub struct ")
                || t.starts_with("impl ")
                || t.starts_with("function ")
                || t.starts_with("export ")
            {
                new_start = if t.is_empty() { (i + 1).min(start) } else { i };
                break;
            }
        }
    }

    let mut new_end = end;
    if end < lines.len() {
        let ceil = (end + max_expand).min(lines.len());
        for (offset, line) in lines[end..ceil].iter().enumerate() {
            let t = line.trim();
            if t == "}" || t == "};" || t.is_empty() {
                new_end = end + offset + 1;
                break;
            }
        }
    }

    (new_start, new_end)
}

/// Walk upward from `cursor_line` to find the enclosing declaration header
/// (struct/enum/trait/impl/fn/class/interface/function/def/func/type) and extract
/// its primary declared identifier(s) so unopened callers are discovered even when
/// only a field or body line changed.
fn extract_enclosing_declaration_symbols(lines: &[String], cursor_line: usize) -> BTreeSet<String> {
    let mut symbols = BTreeSet::new();
    if lines.is_empty() {
        return symbols;
    }
    let start = cursor_line.min(lines.len() - 1);
    let floor = start.saturating_sub(40);
    for i in (floor..=start).rev() {
        let raw = &lines[i];
        let t = raw.trim();
        // If we cross a top-level closing brace above our starting line, we exited the enclosing item.
        if i < start && raw.starts_with('}') {
            break;
        }
        if let Some(decl_name) = parse_declaration_name(t) {
            if decl_name.len() >= 3 {
                symbols.insert(decl_name);
            }
            break;
        }
    }
    symbols
}

/// Places that the user's own edits left broken.
struct Broken {
    /// Names that are gone. Every use of one is broken.
    names: BTreeSet<String>,
    breakages: Vec<Breakage>,
}

impl Broken {
    fn is_at(&self, symbol: &str, lines: &[String], line: usize) -> bool {
        self.names.contains(symbol) || self.breakages.iter().any(|b| b.name() == symbol && b.is_at(lines, line))
    }
}

/// The line that starts the declaration around `line`, if it isn't closed before that.
pub(crate) fn enclosing_declaration(lines: &[String], line: usize) -> Option<&String> {
    let above = &lines[..line.min(lines.len())];
    above
        .iter()
        .rev()
        .take(40)
        .take_while(|l| !l.starts_with('}'))
        .find(|l| parse_declaration_name(l.trim()).is_some())
}

/// Whether `line` is between the braces of a struct, enum, interface or object type.
fn is_in_type_with_fields(lines: &[String], line: usize) -> bool {
    enclosing_declaration(lines, line).is_some_and(|head| {
        head.split_whitespace().any(|word| ["struct", "enum", "interface", "type"].contains(&word))
    })
}

pub(crate) fn parse_declaration_name(trimmed: &str) -> Option<String> {
    let mut rest = trimmed;
    for prefix in [
        "export default ",
        "export ",
        "pub(crate) ",
        "pub(super) ",
        "pub ",
        "async ",
        "unsafe ",
        "abstract ",
        "default ",
    ] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            rest = stripped.trim_start();
        }
    }
    for kw in [
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "fn ",
        "class ",
        "interface ",
        "function ",
        "def ",
        "func ",
        "type ",
    ] {
        if let Some(after_kw) = rest.strip_prefix(kw) {
            let after_kw = after_kw.trim_start();
            // Skip generic params on `impl<T> Foo`
            let after_generics = if after_kw.starts_with('<') {
                let mut depth = 0usize;
                let mut end = 0usize;
                for (idx, ch) in after_kw.char_indices() {
                    if ch == '<' {
                        depth += 1;
                    } else if ch == '>' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            end = idx + 1;
                            break;
                        }
                    }
                }
                after_kw[end..].trim_start()
            } else {
                after_kw
            };
            let ident: String = after_generics
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                return Some(ident);
            }
        }
    }
    None
}

const MAX_DEFINITIONS: usize = 6;
const MAX_DEFINITION_CHARS: usize = 2_500;

/// The names in the code around `cursor`, those most likely to matter for the next edit first.
fn names_near(lines: &[String], cursor: Position) -> Vec<String> {
    let mut nearby: Vec<String> = Vec::new();
    if let Some(line) = lines.get(cursor.line) {
        // What is being typed right now comes first, then the line from right to left.
        nearby.push(line.chars().take(cursor.column).collect());
        nearby.push(line.chars().skip(cursor.column).collect());
    }
    nearby.extend(enclosing_declaration(lines, cursor.line).cloned());
    for distance in 1..=12 {
        nearby.extend(cursor.line.checked_sub(distance).and_then(|i| lines.get(i)).cloned());
        nearby.extend(lines.get(cursor.line + distance).filter(|_| distance <= 3).cloned());
    }
    let mut names: Vec<String> = Vec::new();
    for text in nearby {
        let words = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').rev();
        for word in words.filter(|w| w.len() >= 3 && !w.starts_with(|c: char| c.is_ascii_digit())) {
            if !names.iter().any(|known| known == word) {
                names.push(word.to_owned());
            }
        }
    }
    names
}

/// Whether code in files with these extensions can use each other's names.
fn related(a: &str, b: &str) -> bool {
    const FAMILIES: [&[&str]; 3] = [
        &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        &["c", "h", "cc", "cpp", "cxx", "hpp"],
        &["java", "kt"],
    ];
    a == b || FAMILIES.iter().any(|family| family.contains(&a) && family.contains(&b))
}

/// The lines worth showing of what is declared on line `at`: a type with its fields, but only the
/// signature of a function, and the comment above either.
fn declaration_bounds(lines: &[String], at: usize) -> (usize, usize) {
    const LONGEST: usize = 16;
    let is_comment = |line: &String| ["///", "//", "#", "*", "/**", "--"].iter().any(|c| line.trim().starts_with(c));
    let start = at - lines[..at].iter().rev().take(3).take_while(|l| is_comment(l)).count();
    let head = lines[at].trim();
    let has_word = |word: &str| head.split(|c: char| !c.is_alphanumeric()).any(|w| w == word);
    let is_function = ["fn", "function", "def", "func", "const", "static"].iter().any(|w| has_word(w));
    let indent = |line: &String| line.len() - line.trim_start().len();
    let limit = (at + LONGEST).min(lines.len());
    let mut depth = 0_i32;
    for (i, line) in lines[at..limit].iter().enumerate() {
        depth += line.matches(['(', '[']).count() as i32 - line.matches([')', ']']).count() as i32;
        if is_function && depth <= 0 {
            return (start, at + i + 1);
        }
        let is_closed = i > 0 && !line.trim().is_empty() && indent(line) <= indent(&lines[at]);
        if !is_function && depth <= 0 && (is_closed || (i == 0 && !line.trim_end().ends_with(['{', ':', '=', '(']))) {
            let is_bracket = line.trim_start().starts_with(['}', ')', ']']) || i == 0;
            return (start, at + i + usize::from(is_bracket));
        }
    }
    (start, limit)
}

/// Keep errors on the code they are about until the language server reports again.
fn move_diagnostics(diagnostics: &mut [Diagnostic], before: &[String], after: &[String]) {
    if diagnostics.is_empty() {
        return;
    }
    let Some(change) = compute_localized_hunk("", before, after, 0, 0) else { return };
    let old_end = change.start_line + change.old_lines.len();
    let last_line = after.len().saturating_sub(1);
    let moved = |line: usize| {
        if line < change.start_line {
            line
        } else if line >= old_end {
            line + change.new_lines.len() - change.old_lines.len()
        } else {
            line.min((change.start_line + change.new_lines.len()).saturating_sub(1)).max(change.start_line)
        }
    };
    for Diagnostic { range, .. } in diagnostics {
        range.start.line = moved(range.start.line).min(last_line);
        range.end.line = moved(range.end.line).min(last_line).max(range.start.line);
    }
}

fn make_window_snippet(
    uri: &str,
    lines: &[String],
    center: usize,
    radius: usize,
    reason: String,
    score: u32,
) -> ContextSnippet {
    let end = (center + radius + 1).min(lines.len());
    make_snippet(uri, lines, center.saturating_sub(radius)..end, reason, score)
}

fn make_snippet(
    uri: &str,
    lines: &[String],
    std::ops::Range { start, end }: std::ops::Range<usize>,
    reason: String,
    score: u32,
) -> ContextSnippet {
    let mut content = String::new();
    for (offset, line) in lines[start..end].iter().enumerate() {
        let ln = start + offset + 1;
        content.push_str(&format!("{ln:>4} | {line}\n"));
    }
    ContextSnippet {
        uri: uri.to_owned(),
        start_line: start,
        end_line: end,
        content,
        reason,
        score,
    }
}

fn first_matching_symbol(line: &str, symbols: &BTreeSet<String>) -> Option<String> {
    if symbols.is_empty() {
        return None;
    }
    let mut token = String::new();
    for ch in line.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
        } else {
            if symbols.contains(&token) {
                return Some(token);
            }
            token.clear();
        }
    }
    if symbols.contains(&token) {
        return Some(token);
    }
    None
}

fn find_symbol_col(line: &str, sym: &str) -> usize {
    line.find(sym).map_or(0, |byte_idx| line[..byte_idx].chars().count())
}

fn extract_import_tokens(lines: &[String]) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    for line in lines.iter().take(120) {
        let trimmed = line.trim();
        if trimmed.starts_with("use ")
            || trimmed.starts_with("mod ")
            || trimmed.starts_with("import ")
            || trimmed.starts_with("from ")
            || trimmed.starts_with("#include")
            || trimmed.contains("require(")
        {
            for part in trimmed.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                if part.len() >= 3 && !matches!(part, "use" | "mod" | "crate" | "super" | "import" | "from" | "include" | "require" | "std" | "pub") {
                    tokens.insert(part.to_ascii_lowercase());
                }
            }
        }
    }
    tokens
}

fn uri_matches_imports(uri: &str, imports: &BTreeSet<String>) -> bool {
    let stem = uri
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(uri)
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    !stem.is_empty() && imports.contains(&stem)
}

fn severity_label(sev: DiagnosticSeverity) -> &'static str {
    match sev {
        DiagnosticSeverity::Error => "error",
        DiagnosticSeverity::Warning => "warning",
        DiagnosticSeverity::Information => "info",
        DiagnosticSeverity::Hint => "hint",
    }
}

pub fn split_lines(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    if normalized.is_empty() {
        vec![String::new()]
    } else {
        normalized.split('\n').map(ToOwned::to_owned).collect()
    }
}

pub fn infer_language_from_uri(uri: &str) -> &'static str {
    let ext = uri.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "py" => "python",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "java" => "java",
        "lua" => "lua",
        "json" => "json",
        "toml" => "toml",
        "md" => "markdown",
        _ => "plaintext",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_file_symbol_and_diagnostic_propagation() {
        let mut ws = WorkspaceContext::default();
        let mut history = EditHistory::default();

        ws.open_document(
            "src/types.rs".into(),
            "rust".into(),
            "pub struct ButtonProps {\n    pub label: String,\n}\n",
            1,
        );
        ws.open_document(
            "src/button.rs".into(),
            "rust".into(),
            "use crate::types::ButtonProps;\n\npub fn make_button() -> ButtonProps {\n    ButtonProps {\n        label: \"Save\".into(),\n    }\n}\n",
            1,
        );

        ws.update_document(
            "src/types.rs",
            "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n",
            2,
            &mut history,
        );

        ws.update_diagnostics(
            "src/button.rs",
            vec![Diagnostic {
                range: crate::types::Range::new(Position::new(3, 4), Position::new(3, 15)),
                severity: DiagnosticSeverity::Error,
                message: "missing field `aria_label` in initializer of `ButtonProps`".into(),
                code: Some("E0063".into()),
            }],
        );

        let ctx = ws
            .build_context("src/types.rs", Position::new(2, 27), TriggerKind::Automatic, &history, &ContextConfig::default())
            .expect("context");

        assert!(!ctx.jump_candidates.is_empty());
        assert_eq!(ctx.jump_candidates[0].target.uri, "src/button.rs");
        assert_eq!(ctx.jump_candidates[0].target.position.line, 3);
        assert!(ctx.cross_file_snippets.iter().any(|s| s.uri == "src/button.rs"));
    }

    #[test]
    fn discovers_unopened_disk_files_and_recently_viewed_viewports() {
        let tmp = std::env::temp_dir().join(format!("pointer-ctx-idx-{}", std::process::id()));
        let _ = std::fs::create_dir_all(tmp.join("src"));
        std::fs::write(
            tmp.join("src/unopened.rs"),
            "pub fn use_config() {\n    let cfg = WidgetConfig { width: 10 };\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("src/docs.rs"),
            "pub const DEFAULT_HEIGHT: u32 = 42;\n",
        )
        .unwrap();

        let mut ws = WorkspaceContext::default();
        ws.index_workspace(&tmp);
        let mut history = EditHistory::default();

        ws.open_document(
            "src/config.rs".into(),
            "rust".into(),
            "pub struct WidgetConfig {\n    pub width: u32,\n}\n",
            1,
        );
        ws.record_viewport("src/docs.rs", 0, 5);
        ws.update_document(
            "src/config.rs",
            "pub struct WidgetConfig {\n    pub width: u32,\n    pub height: u32,\n}\n",
            2,
            &mut history,
        );

        let ctx = ws
            .build_context("src/config.rs", Position::new(2, 18), TriggerKind::Automatic, &history, &ContextConfig::default())
            .unwrap();

        assert!(ctx.cross_file_snippets.iter().any(|s| s.uri == "src/docs.rs" && s.reason == "recently viewed viewport"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_error_stays_on_its_code_while_the_user_types_above_it() {
        let lines = |text: &str| split_lines(text);
        let error = |line| Diagnostic {
            range: Range::new(Position::new(line, 0), Position::new(line, 3)),
            severity: DiagnosticSeverity::Error,
            message: "wrong".into(),
            code: None,
        };
        let mut errors = [error(0), error(1), error(3)];
        move_diagnostics(&mut errors, &lines("a\nb\nc\nd"), &lines("a\nb1\nb2\nb3\nc\nd"));
        assert_eq!(errors.map(|e| e.range.start.line), [0, 1, 5]);
        let mut errors = [error(1), error(3)];
        move_diagnostics(&mut errors, &lines("a\nb\nc\nd"), &lines("a\nd"));
        assert_eq!(errors.map(|e| e.range.start.line), [1, 1]);
    }

    #[test]
    fn the_git_diff_leaves_out_files_that_hold_secrets() {
        let root = std::env::temp_dir().join(format!("pointer-diff-{}", std::process::id()));
        std::fs::create_dir_all(root.join("app")).unwrap();
        let git = |args: &[&str]| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            assert!(std::process::Command::new("git").arg("-C").arg(&root).args(identity).args(args).output().unwrap().status.success());
        };
        let write = |text: &str| {
            for file in [".env", "app/.env.local", "app/main.py"] {
                std::fs::write(root.join(file), text).unwrap();
            }
        };
        write("old = 1\n");
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "first"]);
        write("secret = 2\n");
        let mut workspace = WorkspaceContext::default();
        workspace.index_workspace(&root);
        let diff = workspace.git_diff_context.unwrap();
        assert!(diff.contains("app/main.py") && !diff.contains(".env"), "{diff}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
