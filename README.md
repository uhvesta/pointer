# Pointer

**Pointer** is an open, editor-agnostic, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine modeled after Cursor Tab, Supermaven, Zed Zeta, and the NEP/NES research literature.

It ships as a standalone Rust workspace containing `pointer_core`, pluggable resilient backends (`pointer_backends`), an async JSON-RPC 2.0 daemon (`pointerd`), a model-tuning & evaluation CLI (`pointer-tune`), a **Neovim** plugin (`editors/nvim`), and a **VS Code / VSCodium** extension (`editors/vscode`).

> See [docs/pointer-architecture.md](docs/pointer-architecture.md) for the full research synthesis and algorithmic design.

## Key Capabilities

- **Incremental Diff, Rename Detection & Refactor Signals** (`crates/pointer_core/src/history.rs`): Coalesces overlapping keystroke edits into cohesive line-numbered NES diff hunks across files, detects identifier renames, filters primitive types, and surfaces explicit refactoring intent in prompts.
- **Cross-File Intent, Git Diff, Yank Signals & Incremental Workspace Index** (`crates/pointer_core/src/context.rs`, `workspace_index.rs`): Combines multi-file edit trajectories, enclosing-declaration caller discovery (both same-file distant call sites and unopened workspace files), compact outlines of unopened imported modules, uncommitted `git diff` session seeding, $O(k)$ incremental re-indexing on `pointer/didSave`, recent yank/clipboard intent (`pointer/didYank` / `TextYankPost`), passive viewport snapshots, scope-aware editable windows, and LSP/compiler diagnostics.
- **Block-Quantized KV-Cache Layout** (`crates/pointer_core/src/context.rs`, `prompt.rs`): Uses 16-line block-quantized editable windows, 32-line quantized prefixes, and strict stable→volatile prompt ordering (with `\n### Session Signals\n` cache splitting for Anthropic ephemeral prompt caching), sustaining `>75%` KV-cache prefix reuse across consecutive edits.
- **Production Guardrails & Balanced Parsing** (`crates/pointer_core/src/prompt.rs`, `engine.rs`): Brace-balanced string-aware JSON extraction (immune to trailing prose with `{}`), closing-delimiter suffix deduplication (`strip_overlapping_suffix` preventing `foo(x))`), hallucinated truncation guard on automatic edits, and jump target URI/line clamping against known workspace files.
- **Multi-Hunk LCS Diff, Post-Hoc Rebasing & Auto-Prefetch** (`crates/pointer_core/src/speculative.rs`, `engine.rs`): Produces disjoint minimal hunks, supports word/line partial acceptance (`<M-Right>` / `<M-Down>`), rebases in-flight single- and multi-line insertions while typing at 120+ WPM (suppressing stale incompatible replacements), advances cached insertions in 0 ms when typing ahead, and prefetches `next_jump` targets (including unopened disk files) for instant `Tab → Tab → Tab` chains.
- **SSE Streaming Cancellation, Telemetry & Health Diagnostics** (`crates/pointer_daemon`): Runs backend HTTP/SSE/SDK calls on a single-flight latest-wins worker thread without holding the state mutex, aborts in-flight SSE streams immediately on `$/cancelRequest`, auto-saves online calibrator weights periodically and on shutdown, and provides `pointerd --init`, `pointerd --doctor`, `:PointerDoctor`, `:PointerStats`, `pointer.doctor`, and `pointer.stats`.
- **Per-Language & Per-Backend Online Calibration** (`crates/pointer_core/src/calibration.rs`): Client-side logistic accept/reject gate updated via online SGD with independent per-language and per-backend biases, a 3-rejection cooldown threshold bump (`+0.15`, bypassed on explicit triggers), `Rejected` vs `Ignored` distinction, disk persistence, and live tuning.
- **Pluggable & Resilient 2026 Model Backends** (`crates/pointer_backends`):
  - **GitHub Copilot SDK** (pre-warmed single-turn session pool with `availableTools: []` and `{cancel: id}` abort in `tools/copilot-bridge/index.mjs`)
  - **Google Gemini** (`gemini-2.5-flash` / Pro / Neon with `thinkingBudget` & structured JSON mode)
  - **Anthropic Claude** (`claude-sonnet-4` with ephemeral prompt caching split at `\n### Session Signals\n`)
  - **OpenAI-compatible** (OpenAI, Fireworks, vLLM, llama.cpp, LM Studio, OpenRouter) with **Speculative Edits** (`prediction.content`), **SSE streaming cancellation** (`streaming: true`) with stop-sequence early cutoff, `reasoning_effort`, and `prompt_cache_key`
  - **Ollama** (local FIM & chat edit models such as `qwen2.5-coder:7b`, `deepseek-coder-v2`, `zeta`)
  - **Fallback Circuit-Breaker** (`fallback`) — priority-ordered failover chain that trips open after consecutive non-cancelled failures and probes again after cooldown
  - **Smart Complexity Router** (`router`) — dispatches simple inline edits to a fast backend and escalates complex/diagnostic/refactor/cross-file prompts to a deep backend with cross-fallback
  - **Dual-Stage Decoupled Pipeline** (`dual_stage` pairing a fast localizer with a high-precision edit generator)
  - **Arbitrary External Command** (pipe `CompiledPrompt` JSON to any Python/MLX/custom script)
- **Model Tuning, 12-Scenario Eval, Compare & Replay** (`crates/pointer_tune` / `pointer-tune` CLI):
  - Exports live trajectories into **SFT ChatML** (with `-keep` preservation balancing), **DPO/DAPO** preference pairs, **NEP tokens**, and **Zeta** JSONL
  - Generates runnable **Unsloth SFT/DPO**, **MLX-LM LoRA**, and **Ollama Modelfile** recipes
  - Evaluates any backend across 12 multi-language scenarios (`eval`), runs head-to-head comparisons (`compare`), and replays recorded trajectories against new prompts or fine-tuned LoRAs (`replay`).

## Quickstart

### 1. Auto-Configure, Check Health & Run the E2E UX Suite

```sh
cargo build --release --workspace
# Binaries: target/release/pointerd and target/release/pointer-tune

# Auto-detect keys, local servers, and Copilot SDK to generate .pointer.json:
./target/release/pointerd --init

# Check configured backend readiness:
./target/release/pointerd --doctor

# Run Rust (14/14) + Headless Neovim (14/14) + VS Code (12/12) + pointer-tune (12/12) + KV-cache scorecard:
node tests/e2e/run_all.mjs
```

### 2. Configure Backends

Run `pointerd --init` or copy `pointer.example.json` to `~/.config/pointer/config.json` (or `.pointer.json` in your repo root) and set `active_backend` (`copilot-sdk`, `gemini-flash`, `claude-sonnet`, `openai`, `ollama-qwen`, `llamacpp`, `resilient-auto`, `smart-router`, `fast-loc-copilot-edit`, or your own `command`).

For the **GitHub Copilot SDK** backend:
```sh
cd tools/copilot-bridge && npm install
```

### 3. Use in Neovim (0.9+ & 0.10+)

Add `editors/nvim` to your Neovim runtimepath (e.g. with `lazy.nvim`):

```lua
{
  dir = "/path/to/pointer/editors/nvim",
  config = function()
    require("pointer").setup({
      cmd = { "/path/to/pointer/target/release/pointerd", "--stdio" },
      backend = "copilot-sdk", -- or "resilient-auto", "smart-router", "gemini-flash", "ollama-qwen"
    })
  end,
}
```

Includes full UTF-8 multibyte safety, multi-hunk extmark rendering (`inline` on 0.10+, `overlay` fallback on 0.9), live `$/cancelRequest` cancellation on trigger/edit, `BufWritePost` `didSave`, `TextYankPost` & `WinScrolled` context hooks, `<Tab>` / `<M-Right>` / `<M-Down>` acceptance, `require("pointer").statusline()`, `:PointerBackend` completion, `:PointerDoctor`, `:PointerStats`, `:PointerExport`, and `:PointerTune`.

### 4. Use in VS Code / VSCodium

Load `editors/vscode` as an extension and set `pointer.daemonPath` to `/path/to/pointer/target/release/pointerd`. Includes `CancellationToken`-wired multi-hunk `InlineCompletionItemProvider`, `onDidSaveTextDocument` & `onDidChangeTextEditorVisibleRanges` hooks, `pointer.acceptWord` / `pointer.acceptLine`, context keys (`pointer.hasPrediction`, `pointer.hasJumpOrMultiEdit`), in-editor jump decorations, QuickPick backend switching, `pointer.doctor`, `pointer.stats`, and `pointer.didYank`.

### 5. Tune, Compare & Replay Models (`pointer-tune`)

```sh
pointer-tune export --input trajectories.jsonl --output train_sft.jsonl --format sft-chatml --keep-ratio 0.2
pointer-tune export --input trajectories.jsonl --output train_dpo.jsonl --format dpo
pointer-tune recipe --target unsloth-sft --base-model Qwen/Qwen2.5-Coder-7B-Instruct --dataset train_sft.jsonl --out-dir ./tune_run
pointer-tune recipe --target mlx-lora --base-model mlx-community/Qwen2.5-Coder-7B-Instruct-4bit --dataset train_sft.jsonl --out-dir ./tune_run
pointer-tune eval --backend copilot-sdk
pointer-tune compare --backends copilot-sdk,gemini-flash,ollama-qwen
pointer-tune replay --trajectories trajectories.jsonl --backend gemini-flash
```

## License

[Apache-2.0](LICENSE.txt)
