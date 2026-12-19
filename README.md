# Pointer

**Pointer** is an open, editor-agnostic, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine modeled after Cursor Tab, Supermaven, Zed Zeta, and the NEP/NES research literature.

It ships as a standalone Rust workspace containing `pointer_core`, pluggable backends (`pointer_backends`), an async JSON-RPC 2.0 daemon (`pointerd`), a model-tuning & evaluation CLI (`pointer-tune`), a **Neovim** plugin (`editors/nvim`), and a **VS Code / VSCodium** extension (`editors/vscode`).

> See [docs/pointer-architecture.md](docs/pointer-architecture.md) for the full research synthesis and algorithmic design.

## Key Capabilities

- **Incremental Diff, Rename Detection & Refactor Signals** (`crates/pointer_core/src/history.rs`): Coalesces overlapping keystroke edits into cohesive line-numbered NES diff hunks across files, detects identifier renames, filters primitive types, and surfaces explicit refactoring intent in prompts.
- **Cross-File Intent, Yank Signals & Unopened Workspace Index** (`crates/pointer_core/src/context.rs`, `workspace_index.rs`): Combines multi-file edit trajectories, enclosing-declaration lookup in an inverted on-disk symbol index for unopened callers, recent yank/clipboard intent (`pointer/didYank` / `TextYankPost`), passive viewport snapshots, scope-aware editable windows, and LSP/compiler diagnostics.
- **Block-Quantized KV-Cache Layout** (`crates/pointer_core/src/context.rs`, `prompt.rs`): Uses 16-line block-quantized editable windows, 32-line quantized prefixes, and strict stable→volatile prompt ordering (with `\n### Session Signals\n` cache splitting for Anthropic ephemeral prompt caching), sustaining `>75%` KV-cache prefix reuse across consecutive edits.
- **Multi-Hunk LCS Diff, Post-Hoc Rebasing & Auto-Prefetch** (`crates/pointer_core/src/speculative.rs`, `engine.rs`): Produces disjoint minimal hunks, supports word/line partial acceptance (`<M-Right>` / `<M-Down>`), rebases in-flight single- and multi-line insertions while typing at 120+ WPM (suppressing stale incompatible replacements), advances cached insertions in 0 ms when typing ahead, and prefetches `next_jump` targets (including unopened disk files) for instant `Tab → Tab → Tab` chains.
- **Lock-Free Async Daemon & Health Diagnostics** (`crates/pointer_daemon`): Runs backend HTTP/SDK calls on a single-flight latest-wins worker thread without holding the state mutex (never blocking `didChange`/`status`/`$/cancelRequest`), auto-saves online calibrator weights periodically and on shutdown, and provides `pointerd --doctor` / `:PointerDoctor` / `pointer.doctor`.
- **Online Adaptive Confidence Calibration** (`crates/pointer_core/src/calibration.rs`): Client-side logistic accept/reject gate updated via online SGD, distinguishing explicit `Rejected` from `Ignored` cursor moves, with disk persistence and live tuning.
- **Pluggable 2026 Model Backends** (`crates/pointer_backends`):
  - **GitHub Copilot SDK** (warm session-pooled stdio bridge in `tools/copilot-bridge/index.mjs`)
  - **Google Gemini** (`gemini-2.5-flash` / Pro / Neon with `thinkingBudget` & structured JSON mode)
  - **Anthropic Claude** (`claude-sonnet-4` with ephemeral prompt caching split at `\n### Session Signals\n`)
  - **OpenAI-compatible** (OpenAI, Fireworks, vLLM, llama.cpp, LM Studio, OpenRouter) with **Speculative Edits** (`prediction.content`), `reasoning_effort`, and `prompt_cache_key`
  - **Ollama** (local FIM & chat edit models such as `qwen2.5-coder:7b`, `deepseek-coder-v2`, `zeta`)
  - **Dual-Stage Decoupled Pipeline** (`dual_stage` pairing a fast localizer with a high-precision edit generator)
  - **Arbitrary External Command** (pipe `CompiledPrompt` JSON to any Python/MLX/custom script)
- **Model Tuning & 8-Scenario Benchmarks** (`crates/pointer_tune` / `pointer-tune` CLI):
  - Exports live trajectories into **SFT ChatML** (with `-keep` preservation balancing), **DPO/DAPO** preference pairs, **NEP tokens**, and **Zeta** JSONL
  - Generates runnable **Unsloth SFT/DPO**, **MLX-LM LoRA**, and **Ollama Modelfile** recipes
  - Evaluates any backend across 8 multi-language scenarios (inline completion, multi-hunk rename, cross-file jump, Python caller update, yank intent, diagnostic fix, unopened workspace jump, `-keep` preservation) on **EMR**, **ES**, **Position Accuracy**, **Keep Accuracy**, and **p50/p95 Latency**

## Quickstart

### 1. Build, Check Health & Run the E2E UX Suite

```sh
cargo test --workspace
cargo build --release --workspace
# Binaries: target/release/pointerd and target/release/pointer-tune

# Check configured backend readiness:
./target/release/pointerd --doctor

# Run Rust + Headless Neovim (12/12) + VS Code (10/10) + pointer-tune (8/8) + KV-cache scorecard:
node tests/e2e/run_all.mjs
```

### 2. Configure Backends

Copy `pointer.example.json` to `~/.config/pointer/config.json` (or `.pointer.json` in your repo root) and set `active_backend` (`copilot-sdk`, `gemini-flash`, `claude-sonnet`, `openai`, `ollama-qwen`, `llamacpp`, `fast-loc-copilot-edit`, or your own `command`).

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
      backend = "copilot-sdk", -- or "gemini-flash", "ollama-qwen", "openai", "llamacpp"
    })
  end,
}
```

Includes full UTF-8 multibyte safety, multi-hunk extmark rendering (`inline` on 0.10+, `overlay` fallback on 0.9), `TextYankPost` & `WinScrolled` context hooks, `<Tab>` / `<M-Right>` / `<M-Down>` acceptance, `require("pointer").statusline()`, `:PointerBackend` completion, `:PointerDoctor`, `:PointerExport`, and `:PointerTune`.

### 4. Use in VS Code / VSCodium

Load `editors/vscode` as an extension and set `pointer.daemonPath` to `/path/to/pointer/target/release/pointerd`. Includes multi-hunk `InlineCompletionItemProvider` apply, `pointer.acceptWord` / `pointer.acceptLine`, context keys (`pointer.hasPrediction`, `pointer.hasJumpOrMultiEdit`), in-editor jump decorations, QuickPick backend switching, and `pointer.doctor`.

### 5. Tune Your Own Models (`pointer-tune`)

```sh
pointer-tune export --input trajectories.jsonl --output train_sft.jsonl --format sft-chatml --keep-ratio 0.2
pointer-tune export --input trajectories.jsonl --output train_dpo.jsonl --format dpo
pointer-tune recipe --target unsloth-sft --base-model Qwen/Qwen2.5-Coder-7B-Instruct --dataset train_sft.jsonl --out-dir ./tune_run
pointer-tune recipe --target mlx-lora --base-model mlx-community/Qwen2.5-Coder-7B-Instruct-4bit --dataset train_sft.jsonl --out-dir ./tune_run
pointer-tune eval --backend copilot-sdk
```

## License

[Apache-2.0](LICENSE.txt)
