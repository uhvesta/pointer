//! Multi-Format Prompt Compiler & Response Parser.
//!
//! Compiles a `PredictionContext` into prefix-cache-aware prompts for any backend:
//! - `PromptFormat::EditRegion`: Cursor Tab / Zed Zeta editable-region rewrite format,
//!   including `speculative_draft` for Speculative Edits / Predicted Outputs.
//! - `PromptFormat::StructuredJson`: Works reliably with any general-purpose chat/instruct
//!   model (GPT, Claude, Gemini, Qwen-Instruct, Llama, GitHub Copilot SDK) and supports
//!   same-file edits, same-file cursor jumps, cross-file jumps, and explicit `keep`.
//! - `PromptFormat::Fim`: Classic Fill-in-the-Middle for completion models (Codestral,
//!   Ollama FIM models, StarCoder).

use serde::Deserialize;

use crate::context::{PredictionContext, split_lines};
use crate::speculative::compute_region_edits;
use crate::types::{CompiledPrompt, JumpTarget, Position, PredictionAction, PromptFormat, Range, TextEdit};

pub const EDITABLE_REGION_START: &str = "<|editable_region_start|>";
pub const EDITABLE_REGION_END: &str = "<|editable_region_end|>";
pub const CURSOR_MARKER: &str = "<|user_cursor_is_here|>";
pub const KEEP_SENTINEL: &str = "<|keep|>";

/// Compile `ctx` into a backend-ready `CompiledPrompt` in the requested `format`.
pub fn compile_prompt(ctx: &PredictionContext, format: PromptFormat) -> CompiledPrompt {
    match format {
        PromptFormat::EditRegion => compile_edit_region(ctx),
        PromptFormat::StructuredJson => compile_structured_json(ctx),
        PromptFormat::Fim => compile_fim(ctx),
    }
}

fn compile_edit_region(ctx: &PredictionContext) -> CompiledPrompt {
    let system = concat!(
        "You are Pointer, a low-latency Next Edit Prediction engine. ",
        "Given the developer's cross-file context, recent edit history, refactoring intent, diagnostics, and the current file ",
        "with an editable region bounded by <|editable_region_start|> and <|editable_region_end|>, ",
        "output ONLY the updated contents of the editable region (without the marker tags or cursor marker). ",
        "If no edit is needed, output <|keep|>."
    )
    .to_owned();

    let mut prompt = String::with_capacity(4096);
    append_stable_cross_file_section(&mut prompt, ctx);
    append_stable_active_file_context(&mut prompt, ctx);
    append_volatile_signals(&mut prompt, ctx);
    append_editable_region(&mut prompt, ctx, true);

    prompt.push_str("\n### Rewrite `<|editable_region_start|>` .. `<|editable_region_end|>`:\n");
    prompt.push_str(EDITABLE_REGION_START);
    prompt.push('\n');

    let speculative_draft = ctx.editable_lines.join("\n");

    CompiledPrompt {
        format: PromptFormat::EditRegion,
        system,
        prompt,
        suffix: None,
        speculative_draft: Some(speculative_draft),
        stop: vec![EDITABLE_REGION_END.to_owned()],
        max_tokens: 512,
    }
}

fn compile_structured_json(ctx: &PredictionContext) -> CompiledPrompt {
    let system = concat!(
        "You are Pointer, a Next Edit Prediction engine that infers developer intent within a file and across files.\n",
        "Respond with a single JSON object (no markdown fences) matching one of:\n",
        "1. Edit the editable region:\n",
        "   {\"action\":\"edit\",\"rewritten_region\":\"<full updated text of editable region>\",\"next_jump\":null | {\"uri\":\"...\",\"line\":0,\"column\":0,\"reason\":\"...\"}}\n",
        "2. Jump to another location (same file or another file) before editing:\n",
        "   {\"action\":\"jump\",\"uri\":\"...\",\"line\":0,\"column\":0,\"reason\":\"...\"}\n",
        "3. Do nothing when intent is unclear:\n",
        "   {\"action\":\"keep\"}\n",
        "Lines are 0-indexed. Prefer minimal, intent-aligned edits. Use `next_jump` when a follow-up edit is clearly needed elsewhere."
    )
    .to_owned();

    let mut prompt = String::with_capacity(4096);
    append_stable_cross_file_section(&mut prompt, ctx);
    append_stable_active_file_context(&mut prompt, ctx);
    append_volatile_signals(&mut prompt, ctx);
    append_editable_region(&mut prompt, ctx, true);

    CompiledPrompt {
        format: PromptFormat::StructuredJson,
        system,
        prompt,
        suffix: None,
        speculative_draft: None,
        stop: Vec::new(),
        max_tokens: 768,
    }
}

fn compile_fim(ctx: &PredictionContext) -> CompiledPrompt {
    let mut prefix = String::with_capacity(4096);
    // Prefix-cache-friendly comments with cross-file context & recent diffs.
    if !ctx.cross_file_snippets.is_empty() {
        prefix.push_str("// Cross-file context:\n");
        for snip in &ctx.cross_file_snippets {
            prefix.push_str(&format!("// {} ({})\n", snip.uri, snip.reason));
            for line in snip.content.lines() {
                prefix.push_str("// ");
                prefix.push_str(line);
                prefix.push('\n');
            }
        }
    }
    if !ctx.refactor_signals.is_empty() {
        prefix.push_str("// Refactoring intent:\n");
        for line in ctx.refactor_signals.lines() {
            prefix.push_str("// ");
            prefix.push_str(line);
            prefix.push('\n');
        }
    }
    if !ctx.edit_trajectory.is_empty() {
        prefix.push_str("// Recent edits:\n");
        for line in ctx.edit_trajectory.lines() {
            prefix.push_str("// ");
            prefix.push_str(line);
            prefix.push('\n');
        }
    }
    if !ctx.file_prefix.is_empty() {
        prefix.push_str(&ctx.file_prefix);
        prefix.push('\n');
    }

    let cursor_line = ctx.cursor_in_editable.line;
    let cursor_col = ctx.cursor_in_editable.column;
    for (idx, line) in ctx.editable_lines.iter().enumerate() {
        if idx < cursor_line {
            prefix.push_str(line);
            prefix.push('\n');
        } else if idx == cursor_line {
            let before: String = line.chars().take(cursor_col).collect();
            prefix.push_str(&before);
            break;
        }
    }

    let mut suffix = String::with_capacity(2048);
    if let Some(line) = ctx.editable_lines.get(cursor_line) {
        let after: String = line.chars().skip(cursor_col).collect();
        suffix.push_str(&after);
    }
    for line in ctx.editable_lines.iter().skip(cursor_line + 1) {
        suffix.push('\n');
        suffix.push_str(line);
    }
    if !ctx.file_suffix.is_empty() {
        suffix.push('\n');
        suffix.push_str(&ctx.file_suffix);
    }

    CompiledPrompt {
        format: PromptFormat::Fim,
        system: String::new(),
        prompt: prefix,
        suffix: Some(suffix),
        speculative_draft: None,
        stop: vec!["\n\n\n".to_owned()],
        max_tokens: 256,
    }
}

fn append_stable_cross_file_section(out: &mut String, ctx: &PredictionContext) {
    if let Some(diff) = &ctx.git_diff_context
        && !diff.is_empty()
    {
        out.push_str("### Uncommitted Git Diff (Workspace)\n```diff\n");
        out.push_str(diff);
        if !diff.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("```\n");
    }
    if ctx.cross_file_snippets.is_empty() {
        return;
    }
    out.push_str("### Related Cross-File Context\n");
    for snip in &ctx.cross_file_snippets {
        out.push_str(&format!(
            "File: {} (lines {}-{}, {})\n```\n{}```\n",
            snip.uri,
            snip.start_line + 1,
            snip.end_line,
            snip.reason,
            snip.content
        ));
    }
}

fn append_stable_active_file_context(out: &mut String, ctx: &PredictionContext) {
    // Keep header free of volatile line ranges so KV-cache prefixes stay identical across keystrokes.
    out.push_str(&format!(
        "\n### Active File: {} (language: {})\n",
        ctx.uri, ctx.language_id
    ));
    if !ctx.file_prefix.is_empty() {
        out.push_str("### File Prefix (read-only)\n");
        out.push_str(&ctx.file_prefix);
        out.push('\n');
    }
    if !ctx.file_suffix.is_empty() {
        out.push_str("### File Suffix (read-only)\n");
        out.push_str(&ctx.file_suffix);
        out.push('\n');
    }
}

fn append_volatile_signals(out: &mut String, ctx: &PredictionContext) {
    out.push_str("\n### Session Signals\n");
    if !ctx.refactor_signals.is_empty() {
        out.push_str("### Inferred Refactoring Intent\n");
        out.push_str(&ctx.refactor_signals);
    }
    if let Some((src_uri, yank_text)) = &ctx.recent_yank {
        out.push_str(&format!("### Recent Yank / Clipboard (from {src_uri})\n```\n{yank_text}\n```\n"));
    }
    if !ctx.diagnostics.is_empty() {
        out.push_str("\n### Active Diagnostics\n");
        for (uri, diag) in &ctx.diagnostics {
            out.push_str(&format!(
                "- {}:{}:{} [{:?}] {}\n",
                uri,
                diag.range.start.line + 1,
                diag.range.start.column + 1,
                diag.severity,
                diag.message
            ));
        }
    }
    if !ctx.edit_trajectory.is_empty() {
        out.push_str("\n### Recent Edit History (oldest -> newest)\n");
        out.push_str(&ctx.edit_trajectory);
    }
    if !ctx.jump_candidates.is_empty() {
        out.push_str("\n### Candidate Next-Edit Locations\n");
        for cand in &ctx.jump_candidates {
            out.push_str(&format!(
                "- {}:{} (0-indexed line {}, col {}) — {}\n",
                cand.target.uri,
                cand.target.position.line + 1,
                cand.target.position.line,
                cand.target.position.column,
                cand.target.reason.as_deref().unwrap_or("related location")
            ));
        }
    }
}

fn append_editable_region(out: &mut String, ctx: &PredictionContext, include_cursor: bool) {
    out.push_str(&format!(
        "\n### Editable Region (lines {}-{})\n",
        ctx.editable_start_line + 1,
        ctx.editable_end_line
    ));
    out.push_str(EDITABLE_REGION_START);
    out.push('\n');
    for (idx, line) in ctx.editable_lines.iter().enumerate() {
        if include_cursor && idx == ctx.cursor_in_editable.line {
            let col = ctx.cursor_in_editable.column;
            let before: String = line.chars().take(col).collect();
            let after: String = line.chars().skip(col).collect();
            out.push_str(&before);
            out.push_str(CURSOR_MARKER);
            out.push_str(&after);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out.push_str(EDITABLE_REGION_END);
    out.push('\n');
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum StructuredResponse {
    Edit {
        rewritten_region: String,
        #[serde(default)]
        next_jump: Option<RawJump>,
    },
    Jump {
        uri: String,
        line: usize,
        #[serde(default)]
        column: usize,
        #[serde(default)]
        reason: Option<String>,
    },
    Keep,
}

#[derive(Deserialize)]
struct RawJump {
    uri: String,
    line: usize,
    #[serde(default)]
    column: usize,
    #[serde(default)]
    reason: Option<String>,
}

/// Strip trailing characters from a single-line `insertion` that duplicate text already
/// sitting immediately after `cursor_col` on `line` (prevents `foo(x))` / `bar];]`).
pub fn strip_overlapping_suffix(line: &str, cursor_col: usize, insertion: &str) -> String {
    if insertion.is_empty() || insertion.contains('\n') {
        return insertion.to_owned();
    }
    let after: Vec<char> = line.chars().skip(cursor_col).collect();
    if after.is_empty() {
        return insertion.to_owned();
    }
    let ins: Vec<char> = insertion.chars().collect();
    let max_k = ins.len().min(after.len());
    for k in (1..=max_k).rev() {
        if ins[ins.len() - k..] == after[..k] {
            return ins[..ins.len() - k].iter().collect();
        }
    }
    insertion.to_owned()
}

fn dedup_edit_suffixes(ctx: &PredictionContext, edits: Vec<TextEdit>) -> Vec<TextEdit> {
    let mut out = Vec::with_capacity(edits.len());
    for mut edit in edits {
        if edit.is_pure_insertion()
            && !edit.new_text.contains('\n')
            && let Some(rel) = edit.range.start.line.checked_sub(ctx.editable_start_line)
            && let Some(line) = ctx.editable_lines.get(rel)
        {
            let trimmed = strip_overlapping_suffix(line, edit.range.start.column, &edit.new_text);
            if trimmed.is_empty() {
                continue;
            }
            edit.new_text = trimmed;
        }
        out.push(edit);
    }
    out
}

fn is_suspicious_truncation(ctx: &PredictionContext, new_lines: &[String]) -> bool {
    matches!(ctx.trigger, crate::types::TriggerKind::Automatic)
        && ctx.editable_lines.len() >= 10
        && new_lines.len() * 2 < ctx.editable_lines.len()
        && (ctx.editable_lines.len() - new_lines.len()) >= 6
}

/// Parse a raw backend completion string into a normalized `PredictionAction`.
pub fn parse_completion(ctx: &PredictionContext, format: PromptFormat, raw: &str) -> PredictionAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == KEEP_SENTINEL {
        return PredictionAction::Keep;
    }

    match format {
        PromptFormat::Fim => {
            if raw.is_empty() {
                return PredictionAction::Keep;
            }
            let deduped = ctx
                .cursor
                .line
                .checked_sub(ctx.editable_start_line)
                .and_then(|rel| ctx.editable_lines.get(rel))
                .map_or_else(
                    || raw.to_owned(),
                    |line| strip_overlapping_suffix(line, ctx.cursor.column, raw),
                );
            if deduped.is_empty() {
                return PredictionAction::Keep;
            }
            PredictionAction::Edit {
                uri: ctx.uri.clone(),
                edits: vec![TextEdit::new(Range::empty_at(ctx.cursor), deduped)],
                next_jump: ctx.jump_candidates.first().map(|c| c.target.clone()),
            }
        }
        PromptFormat::EditRegion => {
            let cleaned = strip_region_markers(raw);
            let new_lines = split_lines(&cleaned);
            if is_suspicious_truncation(ctx, &new_lines) {
                return PredictionAction::Keep;
            }
            let edits = dedup_edit_suffixes(
                ctx,
                compute_region_edits(ctx.editable_start_line, &ctx.editable_lines, &new_lines),
            );
            if edits.is_empty() {
                // No local edit -> if there is a high-confidence jump candidate, offer a jump!
                if let Some(top) = ctx.jump_candidates.first().filter(|c| c.score >= 100) {
                    return PredictionAction::Jump { target: top.target.clone() };
                }
                return PredictionAction::Keep;
            }
            let next_jump = ctx.jump_candidates.first().filter(|c| c.score >= 95).map(|c| c.target.clone());
            PredictionAction::Edit {
                uri: ctx.uri.clone(),
                edits,
                next_jump,
            }
        }
        PromptFormat::StructuredJson => parse_structured_json(ctx, trimmed),
    }
}

fn parse_structured_json(ctx: &PredictionContext, raw: &str) -> PredictionAction {
    let json_slice = extract_balanced_json_object(raw).unwrap_or(raw);
    let Ok(parsed) = serde_json::from_str::<StructuredResponse>(json_slice) else {
        // Fallback: if a model returned plain code instead of JSON, treat it as EditRegion.
        return parse_completion(ctx, PromptFormat::EditRegion, raw);
    };
    match parsed {
        StructuredResponse::Keep => PredictionAction::Keep,
        StructuredResponse::Jump { uri, line, column, reason } => PredictionAction::Jump {
            target: JumpTarget {
                uri,
                position: Position::new(line, column),
                reason,
                preview: None,
            },
        },
        StructuredResponse::Edit { rewritten_region, next_jump } => {
            let cleaned = strip_region_markers(&rewritten_region);
            let new_lines = split_lines(&cleaned);
            if is_suspicious_truncation(ctx, &new_lines) {
                return PredictionAction::Keep;
            }
            let edits = dedup_edit_suffixes(
                ctx,
                compute_region_edits(ctx.editable_start_line, &ctx.editable_lines, &new_lines),
            );
            if edits.is_empty() {
                return match next_jump {
                    Some(j) => PredictionAction::Jump {
                        target: JumpTarget {
                            uri: j.uri,
                            position: Position::new(j.line, j.column),
                            reason: j.reason,
                            preview: None,
                        },
                    },
                    None => PredictionAction::Keep,
                };
            }
            PredictionAction::Edit {
                uri: ctx.uri.clone(),
                edits,
                next_jump: next_jump.map(|j| JumpTarget {
                    uri: j.uri,
                    position: Position::new(j.line, j.column),
                    reason: j.reason,
                    preview: None,
                }),
            }
        }
    }
}

fn strip_region_markers(raw: &str) -> String {
    let mut text = raw.replace("\r\n", "\n");
    if let Some(stripped) = text.strip_prefix("```") {
        if let Some((_, rest)) = stripped.split_once('\n') {
            text = rest.to_owned();
        }
        if let Some(before_end) = text.strip_suffix("```") {
            text = before_end.trim_end_matches('\n').to_owned();
        }
    }
    if let Some(idx) = text.find(EDITABLE_REGION_START) {
        let after = &text[idx + EDITABLE_REGION_START.len()..];
        text = after.strip_prefix('\n').unwrap_or(after).to_owned();
    }
    if let Some(idx) = text.find(EDITABLE_REGION_END) {
        text = text[..idx].strip_suffix('\n').unwrap_or(&text[..idx]).to_owned();
    }
    text.replace(CURSOR_MARKER, "")
}

/// Extract the first brace-balanced JSON object slice, safely ignoring strings,
/// escaped quotes, and any trailing prose containing braces.
fn extract_balanced_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for (offset, ch) in raw[start..].char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&raw[start..=start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ContextConfig, WorkspaceContext};
    use crate::history::EditHistory;
    use crate::types::TriggerKind;

    #[test]
    fn compiles_and_parses_structured_json_edit_with_cross_file_jump() {
        let mut ws = WorkspaceContext::default();
        let history = EditHistory::default();
        ws.open_document("a.rs".into(), "rust".into(), "fn add(a: i32) -> i32 {\n    a + 1\n}", 1);
        let ctx = ws
            .build_context("a.rs", Position::new(0, 13), TriggerKind::Explicit, &history, &ContextConfig::default())
            .unwrap();

        let compiled = compile_prompt(&ctx, PromptFormat::StructuredJson);
        assert!(compiled.prompt.contains(CURSOR_MARKER));

        let raw = r#"{"action":"edit","rewritten_region":"fn add(a: i32, b: i32) -> i32 {\n    a + b\n}","next_jump":{"uri":"b.rs","line":10,"column":4,"reason":"update caller"}}"#;
        let action = parse_completion(&ctx, PromptFormat::StructuredJson, raw);
        match action {
            PredictionAction::Edit { uri, edits, next_jump } => {
                assert_eq!(uri, "a.rs");
                assert!(!edits.is_empty());
                let jump = next_jump.expect("next_jump");
                assert_eq!(jump.uri, "b.rs");
                assert_eq!(jump.position, Position::new(10, 4));
            }
            other => panic!("expected Edit, got {other:?}"),
        }
    }

    #[test]
    fn extracts_balanced_json_ignoring_trailing_braces() {
        let raw = r#"Here is the prediction:
{"action":"jump","uri":"src/foo.rs","line":4,"column":2,"reason":"fix {brace}"}
Note: this ignores trailing {noise} text!"#;
        let slice = extract_balanced_json_object(raw).expect("balanced json");
        assert!(slice.ends_with(r#""reason":"fix {brace}"}"#));
        assert!(!slice.contains("{noise}"));
    }

    #[test]
    fn strips_overlapping_closing_delimiters_on_inline_insert() {
        assert_eq!(strip_overlapping_suffix("render(title);", 12, ", count);"), ", count");
        assert_eq!(strip_overlapping_suffix("items[0]", 7, ", 1]"), ", 1");
        assert_eq!(strip_overlapping_suffix("let x = 1", 9, ";"), ";");

        let mut ws = WorkspaceContext::default();
        let history = EditHistory::default();
        ws.open_document("src/view.ts".into(), "typescript".into(), "render(title);", 1);
        let ctx = ws
            .build_context("src/view.ts", Position::new(0, 12), TriggerKind::Explicit, &history, &ContextConfig::default())
            .unwrap();
        let action = parse_completion(&ctx, PromptFormat::Fim, ", count);");
        match action {
            PredictionAction::Edit { edits, .. } => {
                assert_eq!(edits[0].new_text, ", count");
            }
            other => panic!("expected Edit, got {other:?}"),
        }
    }

    #[test]
    fn guards_against_automatic_hallucinated_truncation() {
        let mut ws = WorkspaceContext::default();
        let history = EditHistory::default();
        let body: String = (0..14).map(|i| format!("let v{i} = {i};")).collect::<Vec<_>>().join("\n");
        ws.open_document("src/long.rs".into(), "rust".into(), &body, 1);
        let ctx = ws
            .build_context("src/long.rs", Position::new(0, 5), TriggerKind::Automatic, &history, &ContextConfig::default())
            .unwrap();
        let truncated = "let v0 = 99;\nlet v1 = 1;";
        let action = parse_completion(&ctx, PromptFormat::EditRegion, truncated);
        assert_eq!(action, PredictionAction::Keep);
    }
}
