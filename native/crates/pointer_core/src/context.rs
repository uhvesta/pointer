//! Cross-File Intent & Context Engine.
//!
//! Combines:
//! 1. Multi-file open document snapshots & recent visit order (Supermaven stream model)
//! 2. Changed-symbol propagation from `EditHistory` across all open buffers
//! 3. Lightweight language-aware import/dependency neighborhood extraction
//! 4. Diagnostic-driven intent cues (type/arity/missing-field errors across files)
//! 5. Deterministic ranking of same-file and cross-file jump candidates
//! 6. Prefix-cache-aware token budgeting (stable context first, volatile context last)

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::history::{EditHistory, extract_identifiers};
use crate::types::{Diagnostic, DiagnosticSeverity, DocumentUri, JumpTarget, Position, TriggerKind};

/// Snapshot of an open document tracked by Pointer.
#[derive(Clone, Debug)]
pub struct DocumentState {
    pub uri: DocumentUri,
    pub language_id: String,
    pub lines: Vec<String>,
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
            lines: split_lines(text),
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
}

/// Parameters controlling editable window size and prompt token budget.
#[derive(Clone, Debug)]
pub struct ContextConfig {
    /// Lines above cursor included in the editable region.
    pub editable_lines_above: usize,
    /// Lines below cursor included in the editable region.
    pub editable_lines_below: usize,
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

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            editable_lines_above: 12,
            editable_lines_below: 16,
            prefix_lines: 60,
            suffix_lines: 40,
            history_hunks: 5,
            cross_file_char_budget: 6_000,
            max_jump_candidates: 6,
        }
    }
}

/// Fully assembled, prefix-cache-ordered context for a single prediction request.
#[derive(Clone, Debug)]
pub struct PredictionContext {
    pub uri: DocumentUri,
    pub language_id: String,
    pub document_version: u64,
    pub cursor: Position,
    pub trigger: TriggerKind,
    /// Stable cross-file snippets, deterministically sorted by `(uri, start_line)` for KV-cache hits.
    pub cross_file_snippets: Vec<ContextSnippet>,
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
    /// Ranked same-file and cross-file jump candidates.
    pub jump_candidates: Vec<JumpCandidate>,
    /// Changed identifiers from recent edits (used by online confidence calibrator).
    pub changed_symbols: BTreeSet<String>,
}

/// Maintains the live workspace state of open documents for cross-file intent inference.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceContext {
    documents: HashMap<DocumentUri, DocumentState>,
    touch_clock: u64,
}

impl WorkspaceContext {
    pub fn open_document(&mut self, uri: DocumentUri, language_id: String, text: &str, version: u64) {
        self.touch_clock += 1;
        let state = DocumentState::from_text(uri.clone(), language_id, text, version, self.touch_clock);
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
            doc.lines = new_lines;
            doc.version = version;
            doc.last_touched = self.touch_clock;
        } else {
            let state = DocumentState {
                uri: uri.to_owned(),
                language_id: infer_language_from_uri(uri).to_owned(),
                lines: new_lines,
                version,
                cursor: Position::default(),
                diagnostics: Vec::new(),
                last_touched: self.touch_clock,
            };
            self.documents.insert(uri.to_owned(), state);
        }
    }

    pub fn update_cursor(&mut self, uri: &str, cursor: Position) {
        self.touch_clock += 1;
        if let Some(doc) = self.documents.get_mut(uri) {
            doc.cursor = cursor;
            doc.last_touched = self.touch_clock;
        }
    }

    pub fn update_diagnostics(&mut self, uri: &str, diagnostics: Vec<Diagnostic>) {
        if let Some(doc) = self.documents.get_mut(uri) {
            doc.diagnostics = diagnostics;
        }
    }

    pub fn document(&self, uri: &str) -> Option<&DocumentState> {
        self.documents.get(uri)
    }

    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    /// Build a complete, prefix-cache-friendly `PredictionContext` for `uri` at `cursor`.
    pub fn build_context(
        &self,
        uri: &str,
        cursor: Position,
        trigger: TriggerKind,
        history: &EditHistory,
        config: &ContextConfig,
    ) -> Option<PredictionContext> {
        let doc = self.documents.get(uri)?;
        let total_lines = doc.lines.len().max(1);
        let clamped_line = cursor.line.min(total_lines - 1);
        let line_len = doc.lines.get(clamped_line).map_or(0, |l| l.chars().count());
        let clamped_cursor = Position::new(clamped_line, cursor.column.min(line_len));

        let editable_start = clamped_line.saturating_sub(config.editable_lines_above);
        let editable_end = (clamped_line + config.editable_lines_below + 1).min(doc.lines.len());
        let editable_lines = if doc.lines.is_empty() {
            vec![String::new()]
        } else {
            doc.lines[editable_start..editable_end].to_vec()
        };

        let prefix_start = editable_start.saturating_sub(config.prefix_lines);
        let file_prefix = doc.lines[prefix_start..editable_start].join("\n");
        let suffix_end = (editable_end + config.suffix_lines).min(doc.lines.len());
        let file_suffix = doc.lines[editable_end..suffix_end].join("\n");

        let changed_symbols = history.recent_changed_symbols(config.history_hunks);
        let local_symbols = extract_identifiers(&editable_lines);
        let imports = extract_import_tokens(&doc.lines);

        // Gather cross-file snippets & jump candidates driven by changed symbols, imports, and diagnostics.
        let (cross_file_snippets, jump_candidates) = self.gather_cross_file_signals(
            doc,
            clamped_cursor,
            editable_start,
            editable_end,
            &changed_symbols,
            &local_symbols,
            &imports,
            config,
        );

        let mut diagnostics = Vec::new();
        for d in &doc.diagnostics {
            diagnostics.push((doc.uri.clone(), d.clone()));
        }
        // Include high-severity cross-file errors (e.g. broken call sites after a signature change).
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

        Some(PredictionContext {
            uri: doc.uri.clone(),
            language_id: doc.language_id.clone(),
            document_version: doc.version,
            cursor: clamped_cursor,
            trigger,
            cross_file_snippets,
            prefix_start_line: prefix_start,
            file_prefix,
            editable_start_line: editable_start,
            editable_end_line: editable_end,
            editable_lines,
            cursor_in_editable: Position::new(clamped_line - editable_start, clamped_cursor.column),
            file_suffix,
            diagnostics,
            edit_trajectory: history.format_trajectory(config.history_hunks),
            jump_candidates,
            changed_symbols,
        })
    }

    #[allow(clippy::too_many_arguments, reason = "internal context gathering helper with explicit signals")]
    fn gather_cross_file_signals(
        &self,
        active: &DocumentState,
        cursor: Position,
        editable_start: usize,
        editable_end: usize,
        changed_symbols: &BTreeSet<String>,
        local_symbols: &BTreeSet<String>,
        imports: &BTreeSet<String>,
        config: &ContextConfig,
    ) -> (Vec<ContextSnippet>, Vec<JumpCandidate>) {
        let mut raw_snippets: Vec<ContextSnippet> = Vec::new();
        let mut candidates: Vec<JumpCandidate> = Vec::new();

        // 1. Same-file jump candidates outside the editable window (diagnostics & changed-symbol usages).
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
                });
            }
        }
        if !changed_symbols.is_empty() {
            for (idx, line) in active.lines.iter().enumerate() {
                if idx >= editable_start && idx < editable_end {
                    continue;
                }
                if let Some(sym) = first_matching_symbol(line, changed_symbols) {
                    let dist = idx.abs_diff(cursor.line);
                    let proximity_bonus = 40u32.saturating_sub((dist / 10) as u32);
                    candidates.push(JumpCandidate {
                        target: JumpTarget {
                            uri: active.uri.clone(),
                            position: Position::new(idx, find_symbol_col(line, &sym)),
                            reason: Some(format!("references recently edited symbol `{sym}`")),
                            preview: Some(line.trim().to_owned()),
                        },
                        score: 70 + proximity_bonus,
                    });
                }
            }
        }

        // 2. Cross-file snippets & jump candidates across all other open buffers.
        for (other_uri, other) in &self.documents {
            if other_uri == &active.uri {
                continue;
            }
            let import_boost = if uri_matches_imports(other_uri, imports) { 35 } else { 0 };
            let recency_boost = if other.last_touched + 10 >= self.touch_clock { 15 } else { 0 };

            // Diagnostics in other files (strongest cross-file refactor signal!).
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
                });
                raw_snippets.push(make_window_snippet(
                    other,
                    line,
                    4,
                    format!("diagnostic: {}", diag.message),
                    score,
                ));
            }

            // Changed-symbol and local-symbol matches in other files.
            let mut matched_lines: BTreeMap<usize, (String, u32)> = BTreeMap::new();
            for (idx, line) in other.lines.iter().enumerate() {
                if let Some(sym) = first_matching_symbol(line, changed_symbols) {
                    let score = 95 + import_boost + recency_boost;
                    matched_lines.entry(idx).or_insert((format!("uses changed symbol `{sym}`"), score));
                    candidates.push(JumpCandidate {
                        target: JumpTarget {
                            uri: other.uri.clone(),
                            position: Position::new(idx, find_symbol_col(line, &sym)),
                            reason: Some(format!("cross-file reference to `{sym}`")),
                            preview: Some(line.trim().to_owned()),
                        },
                        score,
                    });
                } else if import_boost > 0
                    && let Some(sym) = first_matching_symbol(line, local_symbols)
                {
                    let score = 45 + import_boost + recency_boost;
                    matched_lines.entry(idx).or_insert((format!("imported symbol `{sym}`"), score));
                }
            }

            // Coalesce nearby matched lines into clean non-overlapping windows.
            let mut last_end = 0usize;
            for (line_idx, (reason, score)) in matched_lines {
                if line_idx < last_end {
                    continue;
                }
                let snip = make_window_snippet(other, line_idx, 4, reason, score);
                last_end = snip.end_line + 1;
                raw_snippets.push(snip);
            }
        }

        // Select highest-scoring snippets within the char budget, then sort deterministically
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

        // Deduplicate & rank jump candidates.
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

fn make_window_snippet(doc: &DocumentState, center: usize, radius: usize, reason: String, score: u32) -> ContextSnippet {
    let start = center.saturating_sub(radius);
    let end = (center + radius + 1).min(doc.lines.len());
    let mut content = String::new();
    for (offset, line) in doc.lines[start..end].iter().enumerate() {
        let ln = start + offset + 1;
        content.push_str(&format!("{ln:>4} | {line}\n"));
    }
    ContextSnippet {
        uri: doc.uri.clone(),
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

/// Extract file/module names mentioned in import/use/include statements.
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

        // Developer adds `aria_label` to ButtonProps in types.rs
        ws.update_document(
            "src/types.rs",
            "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n",
            2,
            &mut history,
        );

        // Compiler reports missing field error in button.rs
        ws.update_diagnostics(
            "src/button.rs",
            vec![Diagnostic {
                range: crate::types::Range::new(Position::new(3, 4), Position::new(3, 15)),
                severity: DiagnosticSeverity::Error,
                message: "missing field `aria_label` in initializer of `ButtonProps`".into(),
                code: Some("E0063".into()),
            }],
        );

        // Now build context while still in types.rs -> should discover button.rs as top cross-file jump candidate!
        let ctx = ws
            .build_context("src/types.rs", Position::new(2, 27), TriggerKind::Automatic, &history, &ContextConfig::default())
            .expect("context");

        assert!(!ctx.jump_candidates.is_empty());
        assert_eq!(ctx.jump_candidates[0].target.uri, "src/button.rs");
        assert_eq!(ctx.jump_candidates[0].target.position.line, 3);
        assert!(ctx.cross_file_snippets.iter().any(|s| s.uri == "src/button.rs"));
    }
}
