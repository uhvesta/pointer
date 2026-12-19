# Pointer: Architecture & Research Synthesis

Pointer is an editor-agnostic, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine engineered as a standalone Rust workspace + async JSON-RPC 2.0 daemon (`pointerd`) so it works natively in Neovim, VS Code / VSCodium, and any other editor.

---

## 1. Research Synthesis: How Cursor Tab & Modern NEP Systems Work

Pointer synthesizes the published engineering posts, acquisitions, and peer-reviewed papers behind modern predictive code editing:

### 1.1 Cursor Tab, Fusion, Speculative Edits & Online RL
- **Full-Region Rewrite over Raw Line-Number Diffs** (*Editing Files at 1000 Tokens per Second*, Cursor 2024): LLMs are significantly more accurate when rewriting an editable code window than emitting raw unified diffs with line numbers. Rewriting gives the model more forward passes per edit and stays in-distribution with pretraining data.
- **Speculative Edits** (*Instant Apply*, Cursor 2024): Because most lines in an editable window are unchanged, the existing code serves as a deterministic draft prior for speculative decoding, yielding 5–13× speedups. Pointer exposes this to any supporting backend (OpenAI Predicted Outputs, vLLM, Fireworks, llama.cpp) via a `speculative_draft` field containing the original editable window.
- **Cursor Jumps & "Cursor Flow" (Tab → Tab → Tab)** (*A New Tab Model / Fusion*, Jan 2025; *More Problems*, May 2024): Editing is not just inserting at the cursor; it is a sequence of low-entropy actions—editing a region, jumping to the next call site in the same file, or jumping to another file.
- **Online RL / Confidence Calibration** (*Improving Cursor Tab with Online RL*, Sep 2025): Showing low-confidence suggestions disrupts developer flow. Cursor optimizes a policy-gradient reward ($+0.75$ accept, $-0.25$ reject, $0$ abstain, corresponding to an acceptance threshold $\tau = 0.25$). For arbitrary off-the-shelf backends where we cannot retrain weights, Pointer implements an **online logistic acceptance calibrator** (combining Copilot's contextual filter features with Cursor's online accept/reject reward loop) that suppresses noisy suggestions per-user and per-language.
- **Prefix-Cache-Aware Prompt Layout**: Placing stable context first (system instructions, cross-file symbols, active file prefix/suffix) and volatile context last (session signals, diagnostics, recent diffs, editable region, cursor marker) maximizes KV-cache reuse across consecutive keystrokes.

### 1.2 Supermaven Acquisition & Babble Architecture (Nov 2024)
- **Edit-History-as-Stream**: Supermaven modeled a coding session as a continuous chronological stream of file visits and diffs rather than a static single-file snapshot.
- **Zero-Latency Forward Stability & Post-Hoc Rebasing**: When a user keeps typing characters that already match a cached or in-flight prediction's prefix (single- or multi-line), the engine rebases the prediction locally in $<1\text{ ms}$ instead of discarding it and waiting for a new round-trip.

### 1.3 Next Edit Prediction (NEP) (`arXiv:2508.10074`, Aug 2025)
- **Decoupling Where from What**: Empirical evaluation shows localization (*Where* to edit) and generation (*What* to write) are distinct capabilities. Pointer supports both single-call joint prediction and a decoupled dual-stage pipeline (`Location` → `Edit`) so users can pair a fast localizer with a stronger edit generator.

### 1.4 NES Dual-Model Framework (`arXiv:2508.02473`, Ant Group, Aug 2025)
- **Algorithm 1: Incremental Difference Detection & Instant Difference Merge**: Rather than diffing entire files on every keystroke or flooding prompts with character-by-character micro-diffs, overlapping or adjacent edits in the same file are merged into a single cohesive active hunk ($\Delta_{\text{active}}$) and only flushed to history ($\mathcal{H}$) when the developer moves to a disjoint region or another file.
- **High-Density Line-Numbered Diffs**: Prefixing diff lines with absolute line numbers (`12-| old`, `12+| new`, `13 | ctx`) dramatically improves both localization and edit accuracy.
- **Optimal History Window**: Ablations show **3–5 merged hunks** is optimal for location prediction and **3–7 merged hunks** for edit generation; shorter histories lose refactoring intent, while longer histories add noise.
- **Explicit Preservation (`KEEP`)**: Models must be explicitly allowed to abstain when no next edit is inferable.

### 1.5 Zed Zeta (2025)
- **Editable Region Markers**: Marking `<|editable_region_start|>`, `<|user_cursor_is_here|>`, and `<|editable_region_end|>` inside an excerpt around the cursor cleanly separates read-only context from the rewrite target.

---

## 2. Core Algorithms in Pointer

### 2.1 Incremental Diff, Rename Detection & Instant Difference Merge (`pointer_core::history`)
For every document edit event `(uri, pre_lines, post_lines)`:
1. Compute the minimal changed line span `(start_line, old_lines, new_lines)`.
2. If an active hunk $\Delta_{\text{active}}$ exists for the same `uri` and its line span overlaps or lies within `merge_radius` lines (default `3`), **merge** the new post-state onto $\Delta_{\text{active}}$'s original pre-state (discarding intermediate keystrokes while preserving the true net diff).
3. If the new edit is in a different file or outside the merge radius, push $\Delta_{\text{active}}$ into the bounded ring buffer $\mathcal{H}$ (default capacity `7`, configurable) and start a new $\Delta_{\text{active}}$.
4. Format each hunk in **NES line-numbered diff format**, detect deterministic identifier renames (`EditHunk::detect_renames`), and extract added/removed symbols (filtering language keywords and primitive types) to drive cross-file retrieval and refactoring intent signals.

### 2.2 Cross-File Intent, Yank Signals & Block-Quantized Context (`pointer_core::context`)
To infer developer intent across a file and across files without a proprietary cloud index:
1. **Multi-File Edit Trajectory**: Recent merged hunks across *all* edited files stay in chronological order. Editing a type or function signature in `types.rs` immediately informs edits in `handler.rs`.
2. **Changed-Symbol & Enclosing-Declaration Propagation**: Extract identifiers added/removed/renamed in the last $k$ merged hunks, plus the **enclosing declaration symbol** (e.g. `ButtonProps` when adding a field `aria_label` inside `pub struct ButtonProps`). Scan open buffers and the inverted on-disk `WorkspaceIndex` so even **unopened** callers are discovered and prefetched.
3. **Yank / Clipboard Intent (`pointer/didYank`)**: Recent yanks (`TextYankPost` in Neovim) are surfaced inside `### Recent Yank / Clipboard` so struct-to-DTO and copy-adapt edits are inferred naturally.
4. **Dependency / Import Neighborhood**: Lightweight language-aware import extraction (Rust `use`/`mod`, TS/JS `import`, Python `import`/`from`, Go `import`, C/C++ `#include`) boosts files directly imported by or importing the active file.
5. **Diagnostic-Driven Intent**: Active LSP/compiler diagnostics (type errors, missing fields, arity mismatches, undefined identifiers) in both the active file and other open files are included and scored as high-priority jump targets.
6. **16-Line Block-Quantized KV-Cache Layout**: Editable bounds snap to 16-line blocks and `prefix_start` snaps down to 32-line boundaries. Context sections are ordered strictly **stable → volatile**, splitting at `\n### Session Signals\n` (used by Anthropic ephemeral prompt caching):
   1. System instructions / task schema
   2. Stable cross-file symbol & dependency excerpts (sorted deterministically by `(uri, start_line)`)
   3. Active file header (no volatile line numbers) + read-only prefix & suffix
   4. `### Session Signals` — Inferred Refactoring Intent, Recent Yank / Clipboard, Active Diagnostics, Recent Edit History ($\mathcal{H}$), Candidate Next-Edit Locations
   5. Editable region around cursor with `<|user_cursor_is_here|>`

### 2.3 Speculative Prefix Reuse, Post-Hoc In-Flight Rebasing & Auto-Prefetch (`pointer_core::speculative`, `engine`)
- When a backend returns a rewritten editable region, Pointer runs a line + character LCS diff against the current buffer to produce **multiple minimal disjoint `TextEdit` hunks** (and detects no-ops as `KEEP`).
- **Post-Hoc In-Flight Rebasing**: Predictions execute in 3 stages (`try_fast_predict` → lock-free `PreparedPrediction::execute()` → `finalize_prediction`). If the user kept typing at 120+ WPM while an LLM call was in flight, pure single- or multi-line insertions are rebased onto the latest buffer/cursor position, while stale incompatible replacements are cleanly suppressed.
- **Zero-Latency Forward Stability & Auto-Prefetch**: Typing ahead against a cached prediction advances locally in 0 ms. Whenever `pointerd`'s worker thread is idle, it speculatively prefetches the active `next_jump` target (including unopened disk files via `WorkspaceIndex`), turning `Tab → Tab → Tab` jumps into instant 0 ms hits.

### 2.4 Online Adaptive Confidence Gate (`pointer_core::calibration`)
- Extracts a compact feature vector $x \in \mathbb{R}^{10}$ per candidate prediction (trigger kind, edit size, diagnostics proximity, symbol overlap, end-of-line position, recent accept rate EMA, jump vs. inline edit, etc.).
- Computes $p = \sigma(w^\top x + b)$ and suppresses low-confidence automatic suggestions when $p < \tau$ (default $\tau = 0.25$, bypassed on explicit trigger).
- Distinguishes explicit `Rejected` from `Ignored` (moving away in Normal mode), performs online SGD updates with L2 regularization, and auto-saves calibrator weights periodically (every 25 feedback events) and on shutdown.

---

## 3. System Architecture

```
┌─────────────────────────────────────────────────────────────────────────┐
│                             Editors                                     │
│  ┌──────────────────────────┐    ┌───────────────────────────────────┐  │
│  │  Neovim (editors/nvim)   │    │  VS Code / VSCodium               │  │
│  │  0.9+ overlay / 0.10+    │    │  editors/vscode                   │  │
│  │  UTF-8, Yank, Statusline │    │  InlineCompletion, QuickPick      │  │
│  └────────────┬─────────────┘    └────────────────┬──────────────────┘  │
└───────────────┼───────────────────────────────────┼─────────────────────┘
                │ JSON-RPC 2.0 (stdio / Unix socket)│
                ▼                                   ▼
┌─────────────────────────────────────────────────────────────────────────┐
│                     pointerd (crates/pointer_daemon)                    │
│  • Single-flight latest-wins async worker (lock-free backend execution) │
│  • $/cancelRequest, pointer/didYank, pointer/doctor, idle auto-prefetch │
└───────────────────────────────────┬─────────────────────────────────────┘
                                    │
                                    ▼
┌─────────────────────────────────────────────────────────────────────────┐
│                        pointer_core (Rust crate)                        │
│  • EditHistory (Alg 1: Incremental Diff + Instant Merge + Renames)      │
│  • WorkspaceIndex + ContextEngine (cross-file, enclosing decls, yank)   │
│  • PromptCompiler (EditRegion / StructuredJson / FIM, cache-ordered)    │
│  • SpeculativeCache (LCS multi-hunk, rebasing, partial accept, prefetch)│
│  • OnlineCalibrator (online logistic accept/reject gate + persistence)  │
└───────────────────────────────────┬─────────────────────────────────────┘
                                    │ PredictionBackend trait
                                    ▼
┌─────────────────────────────────────────────────────────────────────────┐
│                      pointer_backends (Rust crate)                      │
│  • CopilotSdkBackend (warm session-pooled tools/copilot-bridge)         │
│  • GeminiBackend / AnthropicBackend (ephemeral cache split)             │
│  • OpenAiCompatBackend (Speculative Edits `prediction.content`)         │
│  • OllamaBackend / DualStageBackend / CommandBackend / MockBackend      │
└─────────────────────────────────────────────────────────────────────────┘
```

---

## 4. Workspace Layout

- `crates/pointer_core` — Core NEP algorithms, zero UI dependencies.
- `crates/pointer_backends` — Pluggable backend trait, registry, config loader, and built-in backends.
- `crates/pointer_daemon` — `pointerd` async JSON-RPC 2.0 daemon (stdio + Unix socket) and `--doctor` health diagnostics.
- `crates/pointer_tune` — `pointer-tune` CLI for SFT/DPO/NEP/Zeta export, LoRA/MLX/Ollama recipes, and the 8-scenario NEP evaluator.
- `editors/nvim/` — Neovim Lua plugin (`pointer.nvim`) with UTF-8 extmarks, multi-hunk diff previews, partial acceptance, yank intent, statusline, and `:PointerDoctor`.
- `editors/vscode/` — VS Code extension with multi-hunk `InlineCompletionItemProvider`, partial acceptance, context keys, jump decorations, QuickPick switching, and `pointer.doctor`.
- `tools/copilot-bridge/` — Lightweight session-pooled Node/Bun bridge for `@github/copilot-sdk`.
- `tests/e2e/` — Copilot SDK & Gemini Neon simulators plus unified Rust/Neovim/VS Code/`pointer-tune`/KV-cache E2E harness (`run_all.mjs`).
