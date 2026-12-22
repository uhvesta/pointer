# Pointer

**Pointer** is an open, editor-agnostic, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine modeled after Cursor Tab, Supermaven, Zed Zeta, and the NEP/NES research literature.

It ships as a standalone Rust workspace containing `pointer_core`, pluggable resilient backends (`pointer_backends`), an async JSON-RPC 2.0 daemon (`pointerd`), a model-tuning & evaluation CLI (`pointer-tune`), a **Neovim** plugin (`editors/nvim`), and a **VS Code / VSCodium** extension (`editors/vscode`).

> **Is it better than Cursor?** [docs/quality-bar.md](docs/quality-bar.md) says what that has to mean, what has been measured, and what hasn't.
>
> See [docs/pointer-architecture.md](docs/pointer-architecture.md) for the full research synthesis and algorithmic design.

## Key Capabilities

- **Incremental Diff, Rename Detection & Refactor Signals** (`crates/pointer_core/src/history.rs`): Coalesces overlapping keystroke edits into cohesive line-numbered NES diff hunks across files, detects identifier renames, filters primitive types, and surfaces explicit refactoring intent in prompts.
- **Cross-File Intent, Git Diff, Yank Signals & Incremental Workspace Index** (`crates/pointer_core/src/context.rs`, `workspace_index.rs`): Combines multi-file edit trajectories, enclosing-declaration caller discovery (both same-file distant call sites and unopened workspace files), compact outlines of unopened imported modules, uncommitted `git diff` session seeding, $O(k)$ incremental re-indexing on `pointer/didSave`, recent yank/clipboard intent (`pointer/didYank` / `TextYankPost`), passive viewport snapshots, scope-aware editable windows, and LSP/compiler diagnostics.
- **Block-Quantized KV-Cache Layout** (`crates/pointer_core/src/context.rs`, `prompt.rs`): Uses 16-line block-quantized editable windows, 32-line quantized prefixes, and strict stable→volatile prompt ordering (with `\n### Session Signals\n` cache splitting for Anthropic ephemeral prompt caching), sustaining `>75%` KV-cache prefix reuse across consecutive edits.
- **Production Guardrails & Balanced Parsing** (`crates/pointer_core/src/prompt.rs`, `engine.rs`): Brace-balanced string-aware JSON extraction (immune to trailing prose with `{}`), closing-delimiter suffix deduplication (`strip_overlapping_suffix` preventing `foo(x))`), hallucinated truncation guard on automatic edits, and jump target URI/line clamping against known workspace files.
- **Multi-Hunk LCS Diff, Post-Hoc Rebasing & Auto-Prefetch** (`crates/pointer_core/src/speculative.rs`, `engine.rs`): Produces disjoint minimal hunks, supports word/line partial acceptance (`<M-Right>` / `<M-Down>`), rebases in-flight single- and multi-line insertions while typing at 120+ WPM (suppressing stale incompatible replacements), advances cached insertions in 0 ms when typing ahead, and prefetches `next_jump` targets (including unopened disk files) for instant `Tab → Tab → Tab` chains.
- **Suggestions while you type** (`crates/pointer_daemon/src/dispatch.rs`, `pointer_core/src/rebase.rs`): Up to two model requests run at once, the oldest and the newest. Whichever comes back first with something that still fits what you have typed since is shown, so typing on doesn't throw away the wait so far. Cancelled requests are answered at once and stopped shortly after. No model call holds up anything else.
- **Broken-by-your-edit jumps** (`crates/pointer_core/src/breakage.rs`): Finds calls that no longer match a function's parameters, values missing a field that was just added, and uses of a renamed declaration, in open and unopened files, without a language server or a model.
- **Telemetry & Health Diagnostics** (`crates/pointer_daemon`): Auto-saves online calibrator weights periodically and on shutdown, and provides `pointerd --init`, `pointerd --doctor`, `:PointerDoctor`, `:PointerStats`, `pointer.doctor`, and `pointer.stats`. The doctor says when a configured model has been retired.
- **Per-Language & Per-Backend Online Calibration** (`crates/pointer_core/src/calibration.rs`): Client-side logistic accept/reject gate updated via online SGD with independent per-language and per-backend biases, a 3-rejection cooldown threshold bump (`+0.15`, bypassed on explicit triggers), `Rejected` vs `Ignored` distinction, a slow way back after a bad spell, disk persistence, and live tuning.
- **Pluggable & Resilient Model Backends** (`crates/pointer_backends`), all streaming and cancellable:
  - **Zed's Zeta 2.1** on your own GPU, through vLLM, llama.cpp or Ollama (`prompt_format: "zeta2_1"`), an open model trained for exactly this
  - **Anthropic Claude** (`claude-haiku-5-5` by default) with prompt caching
  - **OpenAI-compatible** (OpenAI, Fireworks, vLLM, llama.cpp, LM Studio, OpenRouter, DeepSeek), with predicted outputs where the model takes them, `reasoning_effort`, and `prompt_cache_key`
  - **Google Gemini** (`gemini-3.5-flash-lite` by default)
  - **GitHub Copilot SDK** (pre-warmed single-turn session pool in `tools/copilot-bridge/index.mjs`)
  - **Ollama** (local fill-in-the-middle and chat models such as `qwen2.5-coder:7b`)
  - **Fallback Circuit-Breaker** (`fallback`) — priority-ordered failover chain that trips open after consecutive non-cancelled failures and probes again after cooldown. Members can want different prompt formats, so a local Zeta can fall back to a hosted chat model
  - **Smart Complexity Router** (`router`) — dispatches simple inline edits to a fast backend and escalates complex/diagnostic/refactor/cross-file prompts to a deep backend with cross-fallback
  - **Dual-Stage Decoupled Pipeline** (`dual_stage` pairing a fast localizer with a high-precision edit generator)
  - **Arbitrary External Command** (pipe `CompiledPrompt` JSON to any Python/MLX/custom script)
- **Model Benchmark, Tuning & Replay** (`crates/pointer_tune` / `pointer-tune` CLI):
  - Measures how many suggestions are right, and how fast, on realistic edits (`bench`)
  - Exports live trajectories into **SFT ChatML** (with `-keep` preservation balancing), **DPO/DAPO** preference pairs, **NEP tokens**, and **Zeta** JSONL
  - Generates runnable **Unsloth SFT/DPO**, **MLX-LM LoRA**, and **Ollama Modelfile** recipes
  - Checks the plumbing on 12 scenarios that the test simulators also know (`eval`, `compare`), and replays recorded trajectories against new prompts or fine-tuned LoRAs (`replay`).

## Quickstart

### 1. Auto-Configure, Check Health & Run the E2E UX Suite

```sh
cargo build --release --workspace
# Binaries: target/release/pointerd and target/release/pointer-tune

# Auto-detect keys, local servers, and Copilot SDK to generate .pointer.json:
./target/release/pointerd --init

# Check configured backend readiness:
./target/release/pointerd --doctor

# Run every end-to-end suite: Rust, headless Neovim, the VS Code extension, and the KV-cache check:
node tests/e2e/run_all.mjs
```

### 2. Configure Backends

**On your own GPU** (quickest, free to run, and your code stays on your machine):

```sh
vllm serve zed-industries/zeta-2.1 --max-model-len 8192   # 8B parameters, so about 16 GB of weights unquantized
```

**Hosted:** set `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or `GEMINI_API_KEY`.

Then run `pointerd --init`. It writes a `.pointer.json` that uses whatever it found, a local model first, and falls back to the next when one is down. Or copy `pointer.example.json` to `~/.config/pointer/config.json` (or `.pointer.json` in your repo root) and set `active_backend` to any backend in it.

A `.pointer.json` can name programs to run and servers to send your code and keys to, so one that you didn't write with `--init` is used only after you agree to it: press the button in VS Code, or run `:PointerTrust` in Neovim or `pointerd --trust` in the project. If the file changes, pointer asks again.

`prompt_format` decides what the model is asked for:

| Format | For | The model writes |
| --- | --- | --- |
| `edit_span` | any chat model | only the lines that change |
| `zeta2_1` | Zeta 2.1 | only the blocks that change |
| `fim` | fill-in-the-middle models such as Qwen-Coder | the text at the cursor |
| `edit_region`, `structured_json` | configs from before `edit_span`, and models tuned on them | the whole region again, which is slow |

A `fim` model behind a server that takes no `suffix` field (vLLM, for one) also needs its layout, for example `"fim_template": "<|fim_prefix|>{prefix}<|fim_suffix|>{suffix}<|fim_middle|>"` for Qwen-Coder.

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
      -- backend = "claude-haiku", -- any backend in your config; its active_backend by default
    })
  end,
}
```

Includes full UTF-8 multibyte safety, multi-hunk extmark rendering (`inline` on 0.10+, `overlay` fallback on 0.9), `BufWritePost` `didSave`, `TextYankPost` & `WinScrolled` context hooks, `<Tab>` / `<M-Right>` / `<M-Down>` acceptance, `require("pointer").statusline()`, `:PointerBackend` completion, `:PointerDoctor`, `:PointerStats`, `:PointerExport`, and `:PointerTune`.

### 4. Use in VS Code / VSCodium

Needs VS Code 1.100 or later. Load `editors/vscode` as an extension (`code --extensionDevelopmentPath=/path/to/pointer/editors/vscode` to try it) and set `pointer.daemonPath` to `/path/to/pointer/target/release/pointerd`. Includes `CancellationToken`-wired multi-hunk `InlineCompletionItemProvider`, `onDidSaveTextDocument` & `onDidChangeTextEditorVisibleRanges` hooks, `pointer.acceptWord` / `pointer.acceptLine`, context keys (`pointer.hasPrediction`, `pointer.hasJumpOrMultiEdit`), in-editor jump decorations, QuickPick backend switching, `pointer.doctor`, `pointer.stats`, and `pointer.didYank`.

### 5. Benchmark, Tune & Replay Models (`pointer-tune`)

```sh
pointer-tune bench --backends claude-haiku,openai --show
pointer-tune export --input trajectories.jsonl --output train_sft.jsonl --format sft-chatml --keep-ratio 0.2
pointer-tune export --input trajectories.jsonl --output train_dpo.jsonl --format dpo
pointer-tune recipe --target unsloth-sft --base-model Qwen/Qwen2.5-Coder-7B-Instruct --dataset train_sft.jsonl --out-dir ./tune_run
pointer-tune recipe --target mlx-lora --base-model mlx-community/Qwen2.5-Coder-7B-Instruct-4bit --dataset train_sft.jsonl --out-dir ./tune_run
pointer-tune replay --trajectories trajectories.jsonl --backend gemini-flash
```

## License

[Apache-2.0](LICENSE.txt)
