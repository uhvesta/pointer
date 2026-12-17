# Pointer: Architecture & Research Synthesis

Pointer is an editor-agnostic, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine—originally built on a fork of [RSCode](https://github.com/rokartur/rscode) and engineered as a standalone Rust library + JSON-RPC daemon so it works natively in RSCode, Neovim, and any other editor.

---

## 1. Research Synthesis: How Cursor Tab & Modern NEP Systems Work

Pointer synthesizes the published engineering posts, acquisitions, and peer-reviewed papers behind modern predictive code editing:

### 1.1 Cursor Tab, Fusion, Speculative Edits & Online RL
- **Full-Region Rewrite over Raw Line-Number Diffs** (*Editing Files at 1000 Tokens per Second*, Cursor 2024): LLMs are significantly more accurate when rewriting an editable code window than emitting raw unified diffs with line numbers. Rewriting gives the model more forward passes per edit and stays in-distribution with pretraining data.
- **Speculative Edits** (*Instant Apply*, Cursor 2024): Because most lines in an editable window are unchanged, the existing code serves as a deterministic draft prior for speculative decoding, yielding 5–13× speedups. Pointer exposes this to any supporting backend (OpenAI Predicted Outputs, vLLM, Fireworks, llama.cpp) via a `speculative_draft` field containing the original editable window.
- **Cursor Jumps & "Cursor Flow" (Tab → Tab → Tab)** (*A New Tab Model / Fusion*, Jan 2025; *More Problems*, May 2024): Editing is not just inserting at the cursor; it is a sequence of low-entropy actions—editing a region, jumping to the next call site in the same file, or jumping to another file.
- **Online RL / Confidence Calibration** (*Improving Cursor Tab with Online RL*, Sep 2025): Showing low-confidence suggestions disrupts developer flow. Cursor optimizes a policy-gradient reward ($+0.75$ accept, $-0.25$ reject, $0$ abstain, corresponding to an acceptance threshold $\tau = 0.25$). For arbitrary off-the-shelf backends where we cannot retrain weights, Pointer implements an **online logistic acceptance calibrator** (combining Copilot's contextual filter features with Cursor's online accept/reject reward loop) that suppresses noisy suggestions per-user and per-language.
- **Prefix-Cache-Aware Prompt Layout**: Placing stable context first (system instructions, cross-file symbols, file prefix) and volatile context last (recent diffs, editable region, cursor marker) maximizes KV-cache reuse across consecutive keystrokes.

### 1.2 Supermaven Acquisition & Babble Architecture (Nov 2024)
- **Edit-History-as-Stream**: Supermaven modeled a coding session as a continuous chronological stream of file visits and diffs rather than a static single-file snapshot.
- **Zero-Latency Forward Stability**: When a user keeps typing characters that already match a cached prediction's prefix, the engine rebases the prediction locally in $<1\text{ ms}$ instead of discarding it and waiting for a new round-trip.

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

### 2.1 Incremental Diff & Instant Difference Merge (`pointer_core::history`)
For every document edit event `(uri, pre_lines, post_lines)`:
1. Compute the minimal changed line span `(start_line, old_lines, new_lines)`.
2. If an active hunk $\Delta_{\text{active}}$ exists for the same `uri` and its line span overlaps or lies within `merge_radius` lines (default `3`), **merge** the new post-state onto $\Delta_{\text{active}}$'s original pre-state (discarding intermediate keystrokes while preserving the true net diff).
3. If the new edit is in a different file or outside the merge radius, push $\Delta_{\text{active}}$ into the bounded ring buffer $\mathcal{H}$ (default capacity `7`, configurable) and start a new $\Delta_{\text{active}}$.
4. Format each hunk in **NES line-numbered diff format** and extract **changed identifiers** (added, removed, renamed symbols) to drive cross-file retrieval.

### 2.2 Cross-File Intent & Context Engine (`pointer_core::context`)
To infer developer intent across a file and across files without a proprietary cloud index:
1. **Multi-File Edit Trajectory**: Recent merged hunks across *all* edited files stay in chronological order. Editing a type or function signature in `types.rs` immediately informs edits in `handler.rs`.
2. **Changed-Symbol Propagation**: Extract identifiers added/removed/renamed in the last $k$ merged hunks. Scan open buffers and workspace files for references to those symbols (call sites, struct initializers, trait impls, imports).
3. **Dependency / Import Neighborhood**: Lightweight language-aware import extraction (Rust `use`/`mod`, TS/JS `import`, Python `import`/`from`, Go `import`, C/C++ `#include`) boosts files directly imported by or importing the active file.
4. **Diagnostic-Driven Intent**: Active LSP/compiler diagnostics (type errors, missing fields, arity mismatches, undefined identifiers) in both the active file and other open files are included and scored as high-priority jump targets.
5. **Deterministic Cross-File Jump Candidates**: Before even calling the LLM, the engine ranks candidate locations (same-file symbol usages, cross-file callers with diagnostics or changed-symbol hits) and supplies them in the prompt so any backend—even a small local 7B model—can accurately emit a `CrossFileJump` or `CursorJump`.
6. **Prefix-Cache-Aware Token Budgeting**: Context sections are ordered from most stable to most volatile:
   1. System instructions / task schema
   2. Stable cross-file symbol & dependency excerpts (sorted deterministically by path)
   3. Active file prefix above the editable window
   4. Active file suffix below the editable window
   5. Active diagnostics
   6. Recent merged edit trajectory $\mathcal{H}$ (3–5 hunks)
   7. Editable region around cursor with `<|cursor|>`

### 2.3 Speculative Prefix Reuse & Minimal Diff Extraction (`pointer_core::speculative`)
- When a backend returns a rewritten editable region, Pointer runs a line + character LCS/Myers diff against the current buffer to produce minimal `TextEdit` replacements (and detects no-ops as `KEEP`).
- Cached predictions are **rebased** on every subsequent keystroke: if the user types a prefix of the predicted insertion, the prediction advances immediately in $O(|\text{edit}|)$ time with 0ms latency.
- **Tab-Tab-Tab Chain**: Accepting an edit records the edit into history and immediately evaluates any predicted `next_jump` (same-file or cross-file) or pre-fetches the next prediction at the jump target.

### 2.4 Online Adaptive Confidence Gate (`pointer_core::calibration`)
- Extracts a compact feature vector $x \in \mathbb{R}^{10}$ per candidate prediction (trigger kind, edit size, whether diagnostics are present near the edit, symbol-overlap with recent edits, whether cursor is at end-of-line, recent accept rate EMA, jump vs. inline edit, etc.).
- Computes $p = \sigma(w^\top x + b)$ and suppresses low-confidence automatic suggestions when $p < \tau$ (default $\tau = 0.25$, bypassed on explicit trigger).
- On every `accept` ($y = 1$, reward $+0.75$) or `reject` ($y = 0$, reward $-0.25$), performs an online SGD update with L2 regularization so the gate adapts to each developer's backend and habits.

---

## 3. System Architecture

```
┌─────────────────────────────────────────────────────────────────────────┐
│                             Editors                                     │
│  ┌──────────────────────────┐    ┌───────────────────────────────────┐  │
│  │  RSCode (Forked Native)  │    │  Neovim (editors/nvim) / Any IDE  │  │
│  │  native/crates/app       │    │  JSON-RPC 2.0 over stdio / socket │  │
│  └────────────┬─────────────┘    └────────────────┬──────────────────┘  │
└───────────────┼───────────────────────────────────┼─────────────────────┘
                │ direct Rust API                   │ pointerd
                ▼                                   ▼
┌─────────────────────────────────────────────────────────────────────────┐
│                        pointer_core (Rust crate)                        │
│  • EditHistory (Alg 1: Incremental Diff + Instant Merge + NES format)   │
│  • ContextEngine (Cross-file symbols, imports, diagnostics, budgeting)  │
│  • PromptCompiler (EditRegion / StructuredJson / FIM / DualStage)       │
│  • SpeculativeCache (Forward stability, rebasing, Tab-Tab-Tab chains)   │
│  • OnlineCalibrator (Online logistic accept/reject confidence gate)     │
└───────────────────────────────────┬─────────────────────────────────────┘
                                    │ PredictionBackend trait
                                    ▼
┌─────────────────────────────────────────────────────────────────────────┐
│                      pointer_backends (Rust crate)                      │
│  • OpenAiCompatBackend (OpenAI, vLLM, llama.cpp, Fireworks, OpenRouter) │
│    └─ supports Speculative Edits (`prediction.content`)                 │
│  • OllamaBackend (local FIM & chat edit models: Qwen-Coder, Zeta, etc.) │
│  • CopilotSdkBackend (bridges to @github/copilot-sdk / Copilot CLI)     │
│  • CommandBackend (arbitrary user script / local MLX / custom SDK)      │
│  • MockBackend (deterministic testing & offline demos)                  │
└─────────────────────────────────────────────────────────────────────────┘
```

---

## 4. Workspace Layout

- `native/crates/pointer_core` — Core NEP algorithms, zero UI dependencies.
- `native/crates/pointer_backends` — Pluggable backend trait, registry, config loader, and built-in backends.
- `native/crates/pointer_daemon` — `pointerd` JSON-RPC 2.0 daemon (stdio + Unix socket) for Neovim and external editors.
- `native/crates/app/src/workbench/pointer.rs` — Native RSCode workbench integration (ghost text, multi-line inline edits, jump hints, Tab-chain commands).
- `editors/nvim/` — Neovim Lua plugin (`pointer.nvim`) with virtual-text ghost previews, inline diff rendering, and cross-file jump navigation.
- `tools/copilot-bridge/` — Lightweight Node/Bun bridge for `@github/copilot-sdk`.
