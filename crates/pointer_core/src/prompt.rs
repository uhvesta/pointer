//! Multi-Format Prompt Compiler & Response Parser.
//!
//! Compiles a `PredictionContext` into prefix-cache-aware prompts for any backend:
//! - `PromptFormat::EditRegion`: Cursor Tab / Zed Zeta editable-region rewrite format,
//!   including `speculative_draft` for Speculative Edits / Predicted Outputs.
//! - `PromptFormat::StructuredJson`: Works reliably with any general-purpose chat/instruct
//!   model (GPT, Claude, Gemini, Qwen-Instruct, Llama, GitHub Copilot SDK) and supports
//!   same-file edits, same-file cursor jumps, cross-file jumps, and explicit `keep`.
//! - `PromptFormat::EditSpan`: Any chat model, replying with only the changed lines (see `spans`).
//! - `PromptFormat::Zeta2_1`: The raw prompt Zed's Zeta 2.1 model was trained on.
//! - `PromptFormat::Fim`: Classic Fill-in-the-Middle for completion models (Codestral,
//!   Ollama FIM models, StarCoder).

use serde::Deserialize;

use crate::context::{ContextSnippet, PredictionContext, ToWrite, split_lines};
use crate::history::EditHunk;
use crate::noise::find_noise;
use crate::prose::{is_prose_file, writes_for_them};
use crate::spans::{self, SpanReply};
use crate::speculative::compute_region_edits;
use crate::types::{
    Cause, CompiledPrompt, DocumentUri, JumpTarget, Position, PredictionAction, PromptFormat, Range, TextEdit, TriggerKind,
};

pub const EDITABLE_REGION_START: &str = "<|editable_region_start|>";
pub const EDITABLE_REGION_END: &str = "<|editable_region_end|>";
pub const CURSOR_MARKER: &str = "<|user_cursor_is_here|>";
pub const KEEP_SENTINEL: &str = "<|keep|>";
const JUMP_TAG: &str = "<|jump_";
/// Goes with the number of a line in the same file.
const LINE_TAG: &str = "<|line_";

/// Zeta 2.1 is built on Seed-Coder, and uses its control tokens.
const SEED_SUFFIX: &str = "<[fim-suffix]>";
const SEED_PREFIX: &str = "<[fim-prefix]>";
const SEED_MIDDLE: &str = "<[fim-middle]>";
const SEED_FILE: &str = "<filename>";
const SEED_END: &str = "<[end▁of▁sentence]>";
/// Zeta 2.1 was trained on prompts of about 4,096 tokens, so related code gets what is left over.
const ZETA_RELATED_CHARS: usize = 6_000;

/// Enough for a full block plus a function's worth of new lines.
const SPAN_MAX_TOKENS: u32 = 640;
/// Enough for a whole new file.
const DRAFT_MAX_TOKENS: u32 = 3_000;

/// Compile `ctx` into a backend-ready `CompiledPrompt` in the requested `format`.
pub fn compile_prompt(ctx: &PredictionContext, format: PromptFormat) -> CompiledPrompt {
    match format {
        PromptFormat::EditRegion => compile_edit_region(ctx),
        PromptFormat::StructuredJson => compile_structured_json(ctx),
        PromptFormat::Fim => compile_fim(ctx),
        PromptFormat::EditSpan => compile_edit_span(ctx),
        PromptFormat::Zeta2_1 => compile_zeta(ctx),
    }
}

const EDIT_SPAN_SYSTEM: &str = "\
You predict a developer's next edit while they type. You see their recent edits, related code and \
the file they are in. The editable region is cut into blocks by tags like <|marker_1|>, and \
<|user_cursor|> shows where they are.

Work out what they are in the middle of doing and make the next small edit for them: finish the \
line or block they are writing, or carry a change they just made through the rest of the region.

Reply with only the lines that change, between the tags around them:
<|marker_2|>
the new lines of that block, complete, with their original indentation
<|marker_3|>

- Use as few blocks as possible. Copy the unchanged lines inside them exactly.
- Their latest edit is intentional. Never undo it, and never put back what they just removed.
- When they have just written a comment or a name that says what comes next, write that.
- Use the names, fields and parameters given under Definitions. Don't make any up.
- Match the surrounding style. Add no comments and nothing they gave no sign of wanting.
- If no edit is clearly needed, repeat one tag: <|marker_1|><|marker_1|>
- If the next edit belongs at a place listed under Other Places instead, reply with only its tag, \
such as <|jump_1|>. If their latest edit calls for a change on or just below a line that has a \
tag of its own, reply with that tag, such as <|line_120|>. Go there only for an edit that is clearly due.
- After an edit, you may add one such tag for a needed follow-up.
- No explanation and no code fences.";

/// The editable region without the empty last "line" that a trailing newline leaves, unless the
/// cursor is on it.
fn span_region(ctx: &PredictionContext) -> &[String] {
    let lines = &ctx.editable_lines;
    match lines.last() {
        Some(last) if last.is_empty() && lines.len() > 1 && ctx.cursor_in_editable.line + 1 < lines.len() => {
            &lines[..lines.len() - 1]
        }
        _ => lines,
    }
}

fn span_bounds(ctx: &PredictionContext, format: PromptFormat) -> Vec<usize> {
    match format {
        PromptFormat::Zeta2_1 => spans::block_bounds(span_region(ctx)),
        _ => spans::fine_bounds(span_region(ctx), ctx.cursor_in_editable.line),
    }
}

fn render_span_region(ctx: &PredictionContext, format: PromptFormat) -> String {
    let cursor = (ctx.cursor_in_editable.line, ctx.cursor_in_editable.column);
    spans::render(span_region(ctx), &span_bounds(ctx, format), cursor, format != PromptFormat::Zeta2_1)
}

fn compile_edit_span(ctx: &PredictionContext) -> CompiledPrompt {
    let mut prompt = String::with_capacity(4096);
    append_stable_cross_file_section(&mut prompt, ctx);
    append_stable_active_file_context(&mut prompt, ctx, JumpList::Tagged);
    append_volatile_signals(&mut prompt, ctx, JumpList::Tagged);
    if ctx.trigger == TriggerKind::Explicit {
        prompt.push_str("\nThey have just asked for a suggestion, so make your best guess.\n");
    }
    prompt.push_str("\n### Editable Region\n");
    prompt.push_str(&render_span_region(ctx, PromptFormat::EditSpan));

    // The likeliest reply is the cursor's block with a small change.
    let region = span_region(ctx);
    let bounds = span_bounds(ctx, PromptFormat::EditSpan);
    let block = spans::block_of(&bounds, ctx.cursor_in_editable.line);
    let draft = format!(
        "{}\n{}\n{}",
        spans::tag(block),
        region[bounds[block - 1]..bounds[block]].join("\n"),
        spans::tag(block + 1)
    );

    CompiledPrompt {
        format: PromptFormat::EditSpan,
        system: EDIT_SPAN_SYSTEM.to_owned(),
        prompt,
        suffix: None,
        speculative_draft: Some(draft),
        stop: Vec::new(),
        max_tokens: max_tokens(ctx, SPAN_MAX_TOKENS),
        alternates: Vec::new(),
    }
}

/// Zeta 2.1's layout: what follows the region, then related files, the edit history, and the file
/// up to and including the region. See `crates/zeta_prompt` in Zed's repository.
fn compile_zeta(ctx: &PredictionContext) -> CompiledPrompt {
    let mut prompt = String::with_capacity(8192);
    prompt.push_str(SEED_SUFFIX);
    push_with_newline(&mut prompt, &ctx.file_suffix);
    prompt.push_str(SEED_PREFIX);

    if let Some(goal) = &ctx.goal {
        prompt.push_str(&format!("{SEED_FILE}goal\n{goal}\n"));
    }
    if let Some(manifest) = &ctx.manifest {
        prompt.push_str(&format!("{SEED_FILE}project\n{manifest}\n"));
    }
    for (_, uri, code) in ctx.to_write.iter().flat_map(describe_users) {
        prompt.push_str(&format!("{SEED_FILE}{uri}\n"));
        push_with_newline(&mut prompt, code);
        prompt.push('\n');
    }
    let mut budget = ZETA_RELATED_CHARS;
    let mut previous = None;
    for snippet in ctx.cross_file_snippets.iter().chain(&ctx.definitions) {
        let code = strip_line_numbers(&snippet.content);
        let Some(left) = budget.checked_sub(code.len()) else { continue };
        budget = left;
        if previous == Some(&snippet.uri) {
            prompt.push_str("...\n");
        } else {
            if previous.is_some() {
                prompt.push('\n');
            }
            prompt.push_str(&format!("{SEED_FILE}{}\n", snippet.uri));
        }
        push_with_newline(&mut prompt, &code);
        previous = Some(&snippet.uri);
    }
    if previous.is_some() {
        prompt.push('\n');
    }

    if !ctx.recent_edits.is_empty() {
        prompt.push_str(&format!("{SEED_FILE}edit_history\n"));
        for hunk in &ctx.recent_edits {
            push_unified_diff(&mut prompt, hunk);
        }
        prompt.push('\n');
    }

    prompt.push_str(&format!("{SEED_FILE}{}\n", ctx.uri));
    if !ctx.file_prefix.is_empty() {
        push_with_newline(&mut prompt, &ctx.file_prefix);
    }
    prompt.push_str(&render_span_region(ctx, PromptFormat::Zeta2_1));
    prompt.push_str(SEED_MIDDLE);

    CompiledPrompt {
        format: PromptFormat::Zeta2_1,
        system: String::new(),
        prompt,
        suffix: None,
        speculative_draft: None,
        stop: vec![SEED_END.to_owned()],
        max_tokens: max_tokens(ctx, SPAN_MAX_TOKENS),
        alternates: Vec::new(),
    }
}

fn push_with_newline(out: &mut String, text: &str) {
    out.push_str(text);
    if !text.ends_with('\n') {
        out.push('\n');
    }
}

/// Undo the `"  12 | code"` numbering that snippets carry for chat models.
fn strip_line_numbers(content: &str) -> String {
    content
        .lines()
        .map(|line| match line.split_once(" | ") {
            Some((number, code)) if number.trim().parse::<usize>().is_ok() => code,
            _ => line.strip_suffix(" |").unwrap_or(line),
        })
        .flat_map(|line| [line, "\n"])
        .collect()
}

fn push_unified_diff(out: &mut String, hunk: &EditHunk) {
    let context = hunk.context_before.len() + hunk.context_after.len();
    let start = hunk.start_line + 1 - hunk.context_before.len();
    out.push_str(&format!("--- a/{0}\n+++ b/{0}\n", hunk.uri));
    out.push_str(&format!(
        "@@ -{start},{} +{start},{} @@\n",
        context + hunk.old_lines.len(),
        context + hunk.new_lines.len()
    ));
    let sections =
        [(' ', &hunk.context_before), ('-', &hunk.old_lines), ('+', &hunk.new_lines), (' ', &hunk.context_after)];
    for (sign, lines) in sections {
        for line in lines {
            out.push_str(&format!("{sign}{line}\n"));
        }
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
    append_stable_active_file_context(&mut prompt, ctx, JumpList::Coordinates);
    append_volatile_signals(&mut prompt, ctx, JumpList::Coordinates);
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
        max_tokens: max_tokens(ctx, 512),
        alternates: Vec::new(),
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
    append_stable_active_file_context(&mut prompt, ctx, JumpList::Coordinates);
    append_volatile_signals(&mut prompt, ctx, JumpList::Coordinates);
    append_editable_region(&mut prompt, ctx, true);

    CompiledPrompt {
        format: PromptFormat::StructuredJson,
        system,
        prompt,
        suffix: None,
        speculative_draft: None,
        stop: Vec::new(),
        max_tokens: max_tokens(ctx, 768),
        alternates: Vec::new(),
    }
}

/// A goal is the whole piece of work, and what comes next is one step of it.
const GOAL_NOTE: &str = "\
What they said they are working on, in their own words. It tells you where their code is heading and what to choose \
where several things would fit. Suggest only the step that comes next right here, not more of the goal, and nothing \
when this place has no part in it. Where their code or their latest edits say otherwise, those are right.";

fn compile_fim(ctx: &PredictionContext) -> CompiledPrompt {
    let mut prefix = String::with_capacity(4096);
    // Whatever else the model should know goes in comments, stable parts first for the prefix cache.
    let comment = line_comment(&ctx.language_id);
    let mut note = |heading: &str, text: &str| {
        prefix.push_str(&format!("{comment} {heading}\n"));
        for line in text.lines() {
            prefix.push_str(&format!("{comment} {line}\n"));
        }
    };
    if let Some(goal) = &ctx.goal {
        note("Goal:", goal);
    }
    if let Some(manifest) = &ctx.manifest {
        note("Project:", manifest);
    }
    for (what, uri, code) in ctx.to_write.iter().flat_map(describe_users) {
        note(&format!("{uri} ({what})"), code);
    }
    for snippet in ctx.cross_file_snippets.iter().chain(&ctx.definitions) {
        note(&format!("{} ({})", snippet.uri, snippet.reason), &strip_line_numbers(&snippet.content));
    }
    if !ctx.refactor_signals.is_empty() {
        note("Refactoring intent:", &ctx.refactor_signals);
    }
    if !ctx.edit_trajectory.is_empty() {
        note("Recent edits:", &ctx.edit_trajectory);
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
        max_tokens: max_tokens(ctx, 256),
        alternates: Vec::new(),
    }
}

fn line_comment(language: &str) -> &'static str {
    match language {
        "python" | "ruby" | "shellscript" | "yaml" | "toml" | "makefile" | "dockerfile" | "perl" | "r" | "elixir" => "#",
        "lua" | "sql" | "haskell" => "--",
        _ => "//",
    }
}

fn append_stable_cross_file_section(out: &mut String, ctx: &PredictionContext) {
    // First, because it changes least.
    if let Some(goal) = &ctx.goal {
        out.push_str(&format!("### Goal\n{GOAL_NOTE}\n<goal>\n{goal}\n</goal>\n"));
    }
    if let Some(branch) = &ctx.git.branch {
        out.push_str(&format!("### Git Branch: {branch}\n"));
    }
    if let Some(manifest) = &ctx.manifest {
        out.push_str(&format!("### Project: {manifest}"));
    }
    if let Some(diff) = &ctx.git.diff {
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

fn append_stable_active_file_context(out: &mut String, ctx: &PredictionContext, jumps: JumpList) {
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
    append_lines(out, "Outline of This File", ctx, &ctx.far_lines.outline, jumps);
}

fn append_lines(out: &mut String, heading: &str, ctx: &PredictionContext, lines: &[(usize, String)], jumps: JumpList) {
    if lines.is_empty() {
        return;
    }
    out.push_str(&format!("\n### {heading}\n"));
    for (line, text) in lines {
        out.push_str(&match jumps {
            JumpList::Coordinates => format!("- {}:{} (0-indexed line {line}): {text}\n", ctx.uri, line + 1),
            JumpList::Tagged => format!("{LINE_TAG}{}|> {text}\n", line + 1),
        });
    }
}

/// How a prompt lists other places that may need an edit.
#[derive(Clone, Copy)]
enum JumpList {
    /// With line and column numbers, which the model copies into its reply.
    Coordinates,
    /// With a short tag for the model to repeat.
    Tagged,
}

fn append_volatile_signals(out: &mut String, ctx: &PredictionContext, jumps: JumpList) {
    if let Some(to_write) = &ctx.to_write {
        out.push_str(&describe_draft(to_write, &ctx.uri));
        for (what, uri, code) in describe_users(to_write) {
            out.push_str(&format!("File: {uri} ({what})\n```\n{code}\n```\n"));
        }
    }
    if let Some(blank) = &ctx.blank {
        let inside = blank.name.as_ref().map(|name| format!(" in `{name}`")).unwrap_or_default();
        out.push_str(&format!(
            "\n### To Fill In\nOn the line of the cursor{inside} they left code out until now, and now they want it. \
             Write what belongs there in place of the marker, so that it works with the code around it, and leave \
             other blanks alone.\n"
        ));
    }
    if !ctx.definitions.is_empty() {
        out.push_str("\n### Definitions\n");
        for ContextSnippet { uri, start_line, content, .. } in &ctx.definitions {
            out.push_str(&format!("{uri}:{}\n{}", start_line + 1, strip_line_numbers(content)));
        }
    }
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
    if !ctx.turned_down.is_empty() {
        out.push_str("\n### Turned Down\nThey dismissed these here, so they mean something else:\n");
        for code in &ctx.turned_down {
            out.push_str(&format!("```\n{code}\n```\n"));
        }
    }
    if is_prose_file(&ctx.uri) && ctx.trigger != TriggerKind::Explicit {
        out.push_str(
            "\n### Prose\nThis is text for people, not code. Leave their sentences to them: don't finish or add any. \
             Carry a rename or correction through, and complete code, tables and lists of names.\n",
        );
    }
    append_lines(out, "Elsewhere in This File, With Names They Just Edited", ctx, &ctx.far_lines.mentions, jumps);
    if ctx.jump_candidates.is_empty() {
        return;
    }
    out.push_str(match jumps {
        JumpList::Coordinates => "\n### Candidate Next-Edit Locations\n",
        JumpList::Tagged => "\n### Other Places\n",
    });
    for (i, cand) in ctx.jump_candidates.iter().enumerate() {
        let JumpTarget { uri, position, reason, preview, is_new, .. } = &cand.target;
        let reason = reason.as_deref().unwrap_or("related location");
        out.push_str(&match jumps {
            _ if *is_new => match jumps {
                JumpList::Coordinates => format!("- {uri}:1 (0-indexed line 0, col 0, a new file) — {reason}\n"),
                JumpList::Tagged => format!("{JUMP_TAG}{}|> {uri} (a new file: {reason})\n", i + 1),
            },
            JumpList::Coordinates => format!(
                "- {uri}:{} (0-indexed line {}, col {}) — {reason}\n",
                position.line + 1,
                position.line,
                position.column,
            ),
            JumpList::Tagged => format!(
                "{JUMP_TAG}{}|> {uri}:{} ({reason}): {}\n",
                i + 1,
                position.line + 1,
                preview.as_deref().unwrap_or("").trim()
            ),
        });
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

/// Take text off the end of `insertion` that repeats what already follows `cursor_col` on `line`, as
/// in `foo(x))` or `bar];]`. The `)` of `bar()` inserted into `foo(|)` is no repeat, so brackets go
/// only when the line would end up with too many of them.
pub fn strip_overlapping_suffix(line: &str, cursor_col: usize, insertion: &str) -> String {
    let after: String = line.chars().skip(cursor_col).collect();
    let rest = after.trim_end();
    let repeats_the_rest = insertion.ends_with(rest) && !rest.chars().all(|c| "()[]{}".contains(c));
    match closers_repeated(line, cursor_col, insertion) {
        0 if repeats_the_rest => insertion[..insertion.len() - rest.len()].to_owned(),
        extra => insertion[..insertion.len() - extra].to_owned(),
    }
}

/// How many bytes at the end of `insertion` close something that the text after it closes as well.
fn closers_repeated(line: &str, cursor_col: usize, insertion: &str) -> usize {
    let split = line.char_indices().nth(cursor_col).map_or(line.len(), |(i, _)| i);
    let (before, after) = line.split_at(split);
    let extended = format!("{before}{insertion}{after}");
    let open = |text: &str| text.chars().map(|c| match c {
        '(' | '[' | '{' => 1,
        ')' | ']' | '}' => -1,
        _ => 0,
    }).sum::<i32>();
    let is_quote_open = |text: &str| text.matches('"').count() % 2 == 1;
    let has_too_many = open(&extended) < open(line).min(0) || (is_quote_open(&extended) && !is_quote_open(line));
    if !has_too_many {
        return 0;
    }
    let mut ends = after.char_indices().map(|(i, c)| i + c.len_utf8()).rev();
    ends.find(|&end| insertion.ends_with(&after[..end])).unwrap_or(0)
}

fn drop_repeated_closers(ctx: &PredictionContext, mut edits: Vec<TextEdit>) -> Vec<TextEdit> {
    for edit in edits.iter_mut().filter(|e| e.is_pure_insertion() && !e.new_text.contains('\n')) {
        if let Some(line) = ctx.document.get(edit.range.start.line) {
            let extra = closers_repeated(line, edit.range.start.column, &edit.new_text);
            edit.new_text.truncate(edit.new_text.len() - extra);
        }
    }
    edits.retain(|e| !e.is_noop());
    edits
}

fn is_suspicious_truncation(ctx: &PredictionContext, new_lines: &[String]) -> bool {
    matches!(ctx.trigger, crate::types::TriggerKind::Automatic)
        && ctx.editable_lines.len() >= 10
        && new_lines.len() * 2 < ctx.editable_lines.len()
        && (ctx.editable_lines.len() - new_lines.len()) >= 6
}

/// Parse a raw backend completion string into a normalized `PredictionAction`.
pub fn parse_completion(ctx: &PredictionContext, format: PromptFormat, raw: &str) -> PredictionAction {
    parse_reply(ctx, format, raw, false)
}

/// Like `parse_completion`, for a reply that may have hit the model's output limit (`truncated`).
pub fn parse_reply(
    ctx: &PredictionContext,
    format: PromptFormat,
    raw: &str,
    truncated: bool,
) -> PredictionAction {
    let mut action = parse_any(ctx, format, raw, truncated);
    if let PredictionAction::Edit { edits, .. } = &mut action
        && ctx.trigger != TriggerKind::Explicit
        && is_prose_file(&ctx.uri)
    {
        edits.retain(|edit| !writes_for_them(&ctx.document, ctx.cursor.line, edit));
        if edits.is_empty() {
            return idle_jump(ctx).map_or(PredictionAction::Keep, |target| PredictionAction::Jump { target });
        }
    }
    action
}

fn parse_any(ctx: &PredictionContext, format: PromptFormat, raw: &str, truncated: bool) -> PredictionAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == KEEP_SENTINEL {
        // Nothing to change here, but there may be somewhere to go.
        return idle_jump(ctx).map_or(PredictionAction::Keep, |target| PredictionAction::Jump { target });
    }

    match format {
        PromptFormat::Fim => parse_fim(ctx, raw, truncated),
        PromptFormat::EditSpan | PromptFormat::Zeta2_1 => parse_spans(ctx, format, raw),
        // The missing end of a full-region reply would read as deleted lines.
        PromptFormat::EditRegion | PromptFormat::StructuredJson if truncated => PredictionAction::Keep,
        PromptFormat::EditRegion => {
            let new_lines = split_lines(&strip_region_markers(raw));
            action_from_rewrite(ctx, &new_lines, None)
        }
        PromptFormat::StructuredJson => parse_structured_json(ctx, trimmed),
    }
}

fn parse_fim(ctx: &PredictionContext, raw: &str, truncated: bool) -> PredictionAction {
    // Keep whole lines only when the last one was cut off.
    let raw = match raw.rfind('\n') {
        Some(end) if truncated => &raw[..end],
        _ => raw,
    };
    let line = ctx.editable_lines.get(ctx.cursor_in_editable.line).map_or("", String::as_str);
    let inserted = strip_overlapping_suffix(line, ctx.cursor.column, raw);
    if inserted.trim().is_empty() {
        return PredictionAction::Keep;
    }
    PredictionAction::Edit {
        uri: ctx.uri.clone(),
        edits: vec![TextEdit::new(Range::empty_at(ctx.cursor), inserted)],
        next_jump: broken_place(ctx).or_else(|| is_draft(ctx).then(|| missing_place(ctx)).flatten()),
    }
}

fn parse_spans(ctx: &PredictionContext, format: PromptFormat, raw: &str) -> PredictionAction {
    let chosen = chosen_jump(ctx, raw);
    let jump_or_keep = |target: Option<JumpTarget>| match target {
        Some(target) => PredictionAction::Jump { target },
        None => PredictionAction::Keep,
    };
    match spans::parse_reply(raw, format != PromptFormat::Zeta2_1) {
        SpanReply::Unusable => jump_or_keep(chosen),
        SpanReply::NoEdit => jump_or_keep(chosen.or_else(|| idle_jump(ctx))),
        SpanReply::Replace(spans) => {
            let region = span_region(ctx);
            let bounds = span_bounds(ctx, format);
            let Some(mut rewritten) = spans::apply_replace(region, &bounds, spans) else {
                return PredictionAction::Keep;
            };
            rewritten.extend_from_slice(&ctx.editable_lines[region.len()..]);
            action_from_rewrite(ctx, &rewritten, chosen)
        }
    }
}

/// The listed place whose tag the model repeated.
fn chosen_jump(ctx: &PredictionContext, raw: &str) -> Option<JumpTarget> {
    let number_after = |tag: &str| raw.split_once(tag)?.1.split_once("|>")?.0.parse::<usize>().ok()?.checked_sub(1);
    if let Some(line) = number_after(LINE_TAG) {
        let text = ctx.document.get(line).filter(|_| !(ctx.editable_start_line..ctx.editable_end_line).contains(&line))?;
        return Some(JumpTarget {
            uri: ctx.uri.clone(),
            position: Position::new(line, text.chars().take_while(|c| c.is_whitespace()).count()),
            reason: Some("goes with your last change".to_owned()),
            preview: Some(text.trim().to_owned()),
            is_new: false,
            cause: Cause::Guess,
        });
    }
    let number = number_after(JUMP_TAG)?;
    Some(ctx.jump_candidates.get(number)?.target.clone())
}

/// The best place that the user's own edit left broken.
fn broken_place(ctx: &PredictionContext) -> Option<JumpTarget> {
    ctx.jump_candidates.iter().find(|c| c.broken_by_edit).map(|c| c.target.clone())
}

/// A jump to offer when nothing is needed here. Halfway through a word every other use of the old
/// name looks broken, so wait until the word is finished.
pub(crate) fn idle_jump(ctx: &PredictionContext) -> Option<JumpTarget> {
    let line = ctx.editable_lines.get(ctx.cursor_in_editable.line)?;
    let before = ctx.cursor_in_editable.column.checked_sub(1).and_then(|i| line.chars().nth(i));
    let mid_word = before.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let is_typing_here = ctx.recent_edits.last().is_some_and(|hunk| {
        hunk.uri == ctx.uri && (hunk.start_line..hunk.post_end_line()).contains(&ctx.cursor.line)
    });
    if matches!(ctx.trigger, TriggerKind::Automatic | TriggerKind::Diagnostics) && mid_word && is_typing_here && !ctx.is_saved {
        return None;
    }
    broken_place(ctx).or_else(|| missing_place(ctx))
}

/// The first place where something that the user's code uses is yet to be written.
pub(crate) fn missing_place(ctx: &PredictionContext) -> Option<JumpTarget> {
    ctx.jump_candidates.iter().find(|c| c.is_missing).map(|c| c.target.clone())
}

fn is_draft(ctx: &PredictionContext) -> bool {
    ctx.to_write.as_ref().is_some_and(|to_write| to_write.is_here)
}

fn max_tokens(ctx: &PredictionContext, usual: u32) -> u32 {
    if is_draft(ctx) { usual.max(DRAFT_MAX_TOKENS) } else { usual }
}

/// What to write here, going by the code that uses it.
fn describe_draft(to_write: &ToWrite, uri: &str) -> String {
    let names = to_write.names.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ");
    let mut out = String::from("\n### To Write\n");
    if to_write.names.is_empty() {
        out.push_str(&format!(
            "{uri} is new and empty, and nothing uses it yet. They write from the top down: this file first, and then \
             the pieces that it calls, one at a time. Write a first version of this file for them to go through, not \
             a small edit: what their goal needs from a file with this name, and no more. Keep it short, so that it \
             reads as an outline of what happens: what comes in, the steps in their order, and what goes out. Give \
             each real piece of work a good name and call it as if it were there, with the arguments, the results \
             and the error handling that it should have. Don't write those pieces, not even as stubs: nobody has \
             written them yet, and they go there next. A piece can be a function that this file still lacks. Import \
             it from a file of its own only where the names and the settings of the project tell how. If all of it \
             fits into about 20 lines, just write it out.\n"
        ));
        return out;
    }
    if to_write.is_blank {
        out.push_str(&format!(
            "{uri} is new and empty. They write from the top down: their code already uses {names} from this file, \
             and now they want the file itself. Write all of it, not a small edit"
        ));
    } else {
        out.push_str(&format!(
            "Their code already uses {names}, which nobody has written yet. It belongs in {uri}, {}. Write all of it, \
             not a small edit",
            if to_write.is_here { "at the cursor" } else { "when they get to it" }
        ));
        if !to_write.later.is_empty() {
            let later = to_write.later.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ");
            out.push_str(&format!(" and nothing else yet: they write one piece at a time, and {later} come after it"));
        }
    }
    out.push_str(
        ", so that the code that uses it works as it stands: the same names, arguments, results and error handling, \
         and the methods and fields that it uses on those results. Really do what it is for, and leave out what \
         nothing asks for.\n",
    );
    out
}

fn describe_users(to_write: &ToWrite) -> impl Iterator<Item = (&'static str, &DocumentUri, &String)> {
    let users = to_write.users.iter().map(|(uri, code)| ("uses it", uri, code));
    users.chain(to_write.beside.iter().map(|(uri, code)| ("next to it", uri, code)))
}

/// Turn a rewritten region into edits, or into a jump when it changes nothing worth showing.
/// `chosen` is the place the model itself asked to go to next.
fn action_from_rewrite(
    ctx: &PredictionContext,
    rewritten: &[String],
    chosen: Option<JumpTarget>,
) -> PredictionAction {
    if is_suspicious_truncation(ctx, rewritten) {
        return PredictionAction::Keep;
    }
    let noise = find_noise(ctx.editable_start_line, &ctx.editable_lines, rewritten, ctx.last_edit.as_ref());
    let mut edits = Vec::new();
    let is_new_file = is_draft(ctx) && ctx.to_write.as_ref().is_some_and(|to_write| to_write.is_blank);
    if noise.is_none() || is_new_file || (ctx.trigger == TriggerKind::Explicit && rewritten != ctx.editable_lines) {
        let is_file_end = ctx.editable_end_line >= ctx.document.len();
        let all = compute_region_edits(ctx.editable_start_line, &ctx.editable_lines, rewritten, is_file_end);
        edits = drop_repeated_closers(ctx, all);
        for edit in &mut edits {
            anchor_to_cursor(ctx, edit);
        }
        if let ([edit], true) = (edits.as_mut_slice(), is_new_file)
            && !edit.new_text.ends_with('\n')
        {
            edit.new_text.push('\n');
        }
    }
    if !edits.is_empty() {
        let after_draft = || is_draft(ctx).then(|| missing_place(ctx)).flatten();
        let next_jump = chosen.or_else(|| broken_place(ctx)).or_else(after_draft);
        return PredictionAction::Edit { uri: ctx.uri.clone(), edits, next_jump };
    }
    match chosen.or_else(|| idle_jump(ctx)) {
        Some(target) => PredictionAction::Jump { target },
        None => PredictionAction::Keep,
    }
}

/// Restate "insert whole lines next to the cursor" as "insert at the cursor". The result is the
/// same, but editors only draw ghost text at the cursor, and only typing at the cursor can use it up.
fn anchor_to_cursor(ctx: &PredictionContext, edit: &mut TextEdit) {
    let at = edit.range.start;
    if !edit.is_pure_insertion() || at.column != 0 || !edit.new_text.ends_with('\n') {
        return;
    }
    let Some(line) = ctx.document.get(ctx.cursor.line) else { return };
    let text = &edit.new_text[..edit.new_text.len() - 1];
    if at.line == ctx.cursor.line + 1 && ctx.cursor.column == line.chars().count() {
        *edit = TextEdit::new(Range::empty_at(ctx.cursor), format!("\n{text}"));
    } else if at.line == ctx.cursor.line
        && line.trim().is_empty()
        && ctx.cursor.column == line.chars().count()
        && let Some(rest) = text.strip_prefix(line.as_str())
    {
        *edit = TextEdit::new(Range::empty_at(ctx.cursor), format!("{rest}\n{line}"));
    } else if let Some((line, above)) = at.line.checked_sub(1).and_then(|n| Some((n, ctx.document.get(n)?))) {
        // Further away, editors draw it after the line it follows, not in front of the next one.
        *edit = TextEdit::new(Range::empty_at(Position::new(line, above.chars().count())), format!("\n{text}"));
    }
}

fn parse_structured_json(ctx: &PredictionContext, raw: &str) -> PredictionAction {
    let json_slice = extract_balanced_json_object(raw).unwrap_or(raw);
    let Ok(parsed) = serde_json::from_str::<StructuredResponse>(json_slice) else {
        // JSON that does not parse is a broken reply, not code to insert.
        if raw.starts_with('{') && raw.contains("\"action\"") {
            return PredictionAction::Keep;
        }
        // Fallback: if a model returned plain code instead of JSON, treat it as EditRegion.
        return parse_completion(ctx, PromptFormat::EditRegion, raw);
    };
    // A file that is not there is one to create only if we said so.
    let is_new = |uri: &String| ctx.jump_candidates.iter().any(|c| c.target.is_new && c.target.uri == *uri);
    let to_target = |uri: String, line, column, reason| JumpTarget {
        position: Position::new(line, column),
        reason,
        preview: None,
        is_new: is_new(&uri),
        cause: Cause::Other,
        uri,
    };
    match parsed {
        StructuredResponse::Keep => {
            idle_jump(ctx).map_or(PredictionAction::Keep, |target| PredictionAction::Jump { target })
        }
        StructuredResponse::Jump { uri, line, column, reason } => {
            PredictionAction::Jump { target: to_target(uri, line, column, reason) }
        }
        StructuredResponse::Edit { rewritten_region, next_jump } => {
            let new_lines = split_lines(&strip_region_markers(&rewritten_region));
            let next_jump = next_jump.map(|j| to_target(j.uri, j.line, j.column, j.reason));
            action_from_rewrite(ctx, &new_lines, next_jump)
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

    /// Open `before`, change it to `after` with the cursor at `|`, and build the context for that.
    fn context_at(before: &str, after: &str, trigger: TriggerKind) -> PredictionContext {
        let mut ws = WorkspaceContext::default();
        let mut history = EditHistory::default();
        let head = &after[..after.find('|').unwrap()];
        let cursor = Position::new(
            head.matches('\n').count(),
            head.rsplit('\n').next().unwrap().chars().count(),
        );
        ws.open_document("src/a.rs".into(), "rust".into(), before, 1);
        ws.update_document("src/a.rs", &after.replace('|', ""), 2, &mut history);
        ws.build_context("src/a.rs", cursor, trigger, &history, &ContextConfig::default()).unwrap()
    }

    fn typed(after: &str) -> PredictionContext {
        context_at("", after, TriggerKind::Automatic)
    }

    #[test]
    fn span_reply_becomes_ghost_text_at_the_cursor() {
        let ctx = typed("fn f() {|\n}\n");
        let reply = "<|marker_1|>\nfn f() {\n    g();\n    h();\n}\n<|marker_2|>";
        let PredictionAction::Edit { edits, .. } = parse_completion(&ctx, PromptFormat::EditSpan, reply) else {
            panic!("expected an edit");
        };
        assert_eq!(edits, [TextEdit::new(Range::empty_at(Position::new(0, 8)), "\n    g();\n    h();")]);
    }

    #[test]
    fn whole_lines_inserted_at_a_blank_indented_cursor_start_at_the_cursor() {
        let ctx = typed("fn f() {\n    |\n    end()\n}");
        let reply = "<|marker_1|>\nfn f() {\n    g();\n    \n    end()\n}\n<|marker_2|>";
        let PredictionAction::Edit { edits, .. } = parse_completion(&ctx, PromptFormat::EditSpan, reply) else {
            panic!("expected an edit");
        };
        assert_eq!(edits, [TextEdit::new(Range::empty_at(Position::new(1, 4)), "g();\n    ")]);
    }

    #[test]
    fn lines_that_changed_or_were_added_away_from_the_cursor_are_easy_to_draw() {
        let ctx = typed("|\nlet one = a;\nlet two = a;\nend();\n");
        let reply = "\nlet one = b;\nlet two = b;\nmore();\nend();\n";
        let PredictionAction::Edit { edits, .. } = parse_completion(&ctx, PromptFormat::EditRegion, reply) else {
            panic!("expected an edit");
        };
        assert!(edits.iter().all(|edit| edit.range.start.line == edit.range.end.line), "{edits:?}");
        let ctx = typed("|\none();\nend();\n");
        let reply = "\none();\nmore();\nend();\n";
        let PredictionAction::Edit { edits, .. } = parse_completion(&ctx, PromptFormat::EditRegion, reply) else {
            panic!("expected an edit");
        };
        assert_eq!(edits, [TextEdit::new(Range::empty_at(Position::new(1, 6)), "\nmore();")]);
    }

    /// The file after `reply`, given for the text and cursor in `after`.
    fn applied(after: &str, format: PromptFormat, reply: &str) -> String {
        let ctx = typed(after);
        match parse_completion(&ctx, format, reply) {
            PredictionAction::Edit { edits, .. } => crate::rebase::apply_all(&ctx.document, &edits).join("\n"),
            other => panic!("expected an edit, got {other:?}"),
        }
    }

    #[test]
    fn a_rewritten_line_is_taken_as_written() {
        for (line, wanted) in [("    let x = foo(|)", "    let x = foo(bar());"), ("let x = v[|];", "let x = v[idx[0]];")] {
            let reply = format!("<|marker_1|>\n{wanted}\n<|marker_2|>");
            assert_eq!(applied(line, PromptFormat::EditSpan, &reply), wanted);
        }
        assert_eq!(applied("foo(|);", PromptFormat::EditSpan, "<|marker_1|>\nfoo(a););\n<|marker_2|>"), "foo(a);");
    }

    #[test]
    fn edits_at_the_end_of_the_file_or_of_the_region_land_in_the_right_place() {
        let end = "<|marker_2|>\nb\nc\n<|marker_3|>";
        assert_eq!(applied("a|\nb", PromptFormat::EditSpan, end), "a\nb\nc");
        assert_eq!(applied("a|\nbbb", PromptFormat::EditSpan, "<|marker_2|>\n<|marker_3|>"), "a");

        let text: String = (0..120).map(|i| format!("line{};{i}\n", if i == 40 { "|" } else { "" })).collect();
        let ctx = typed(&text);
        assert!(ctx.editable_end_line < 120);
        let next = ctx.document[ctx.editable_end_line].clone();
        let mut region = ctx.editable_lines.clone();
        region.push("added();".into());
        let after = applied(&text, PromptFormat::EditRegion, &region.join("\n"));
        assert!(after.contains(&format!("\nadded();\n{next}\n")), "{after}");
    }

    #[test]
    fn a_reply_cut_off_by_the_output_limit_never_deletes_code() {
        let ctx = typed("a();\nb();|\nc();\nd();");
        for format in [PromptFormat::EditRegion, PromptFormat::StructuredJson] {
            assert_eq!(parse_reply(&ctx, format, "a();\nb(1);\nc();", true), PredictionAction::Keep);
        }
        let cut = "<|marker_1|>\na();\nb(1);";
        assert_eq!(parse_reply(&ctx, PromptFormat::EditSpan, cut, true), PredictionAction::Keep);
        let PredictionAction::Edit { edits, .. } = parse_reply(&ctx, PromptFormat::Fim, "x();\ny(", true) else {
            panic!("expected the complete line to survive");
        };
        assert_eq!(edits[0].new_text, "x();");
    }

    #[test]
    fn undoing_the_users_edit_is_dropped_unless_they_ask() {
        let undo = "<|marker_1|>\nlet retries = 3;\nrun();\n<|marker_2|>";
        let parse = |trigger| {
            let ctx = context_at("let retries = 3;\nrun();", "let retries = 5;|\nrun();", trigger);
            parse_completion(&ctx, PromptFormat::EditSpan, undo)
        };
        assert_eq!(parse(TriggerKind::Automatic), PredictionAction::Keep);
        assert!(matches!(parse(TriggerKind::Explicit), PredictionAction::Edit { .. }));
    }

    #[test]
    fn a_jump_is_offered_only_to_places_the_edit_broke() {
        let filler = "\nfn filler() {}".repeat(60);
        let file = |name: &str| format!("fn {name}|() {{}}{filler}\nfn main() {{ load(); }}");
        let jump = |after: &str, trigger| {
            let ctx = context_at(&file("load").replace('|', ""), after, trigger);
            parse_completion(&ctx, PromptFormat::Zeta2_1, "<|marker_1|><|marker_1|>")
        };
        // Still in the middle of the new name.
        assert_eq!(jump(&file("fetch"), TriggerKind::Automatic), PredictionAction::Keep);
        let renamed = file("fetch").replacen("|()", "()|", 1);
        let PredictionAction::Jump { target } = jump(&renamed, TriggerKind::Automatic) else {
            panic!("expected a jump to the caller");
        };
        assert_eq!(target.position.line, 61);
        // Uses of a name that merely appears in the edit are not broken.
        let mentioned = format!("fn load() {{ load() }}|{filler}\nfn main() {{ load(); }}");
        assert_eq!(jump(&mentioned, TriggerKind::Automatic), PredictionAction::Keep);
    }

    #[test]
    fn a_model_can_pick_a_listed_place() {
        let filler = "\nfn filler() {}".repeat(60);
        let ctx = context_at(
            &format!("fn load(a: u8) {{}}{filler}\nfn main() {{ load(1); }}"),
            &format!("fn load(a: u8, b: u8|) {{}}{filler}\nfn main() {{ load(1); }}"),
            TriggerKind::Automatic,
        );
        let prompt = compile_prompt(&ctx, PromptFormat::EditSpan).prompt;
        assert!(prompt.contains("<|jump_1|> src/a.rs:62 (references recently edited symbol `load`): fn main() { load(1); }"), "{prompt}");
        let PredictionAction::Jump { target } = parse_completion(&ctx, PromptFormat::EditSpan, "<|jump_1|>") else {
            panic!("expected a jump");
        };
        assert_eq!(target.position.line, 61);
        assert_eq!(parse_completion(&ctx, PromptFormat::EditSpan, "<|jump_9|>"), PredictionAction::Keep);
    }

    #[test]
    fn zeta_prompt_follows_the_layout_the_model_was_trained_on() {
        let ctx = context_at("fn a() {\n}\n", "fn a() {\n    b|\n}\n", TriggerKind::Automatic);
        let compiled = compile_prompt(&ctx, PromptFormat::Zeta2_1);
        assert_eq!(
            compiled.prompt,
            "<[fim-suffix]>\n<[fim-prefix]><filename>edit_history\n\
             --- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,3 @@\n fn a() {\n+    b\n }\n\n\
             <filename>src/a.rs\n<|marker_1|>fn a() {\n    b<|user_cursor|>\n}\n<|marker_2|>\n<[fim-middle]>"
        );
        assert!(compiled.system.is_empty());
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
        assert_eq!(strip_overlapping_suffix("let x = ;", 8, "a();"), "a()");
        assert_eq!(strip_overlapping_suffix("print(\"\")", 7, "hi\""), "hi");
        assert_eq!(strip_overlapping_suffix("fn f() {}", 8, "\n    a();\n}"), "\n    a();\n");
        // These brackets belong to what is inserted.
        assert_eq!(strip_overlapping_suffix("let x = foo();", 12, "bar()"), "bar()");
        assert_eq!(strip_overlapping_suffix("let x = v[];", 10, "i[0]"), "i[0]");
        assert_eq!(strip_overlapping_suffix("f((a);", 4, " + b)"), " + b)");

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
