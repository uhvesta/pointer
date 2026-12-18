# Pointer

**Pointer** is an open, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine modeled after Cursor Tab, Supermaven, Zed Zeta, and the NES/NEP research literature.

Built as a fork of [RSCode](https://github.com/rokartur/rscode) (Visual Studio Code rebuilt in Rust on GPUI) with a 100% editor-agnostic Rust core (`pointer_core`), pluggable backends (`pointer_backends`), a standalone JSON-RPC 2.0 daemon (`pointerd`), and a first-class Neovim plugin (`editors/nvim`).

> See [docs/pointer-architecture.md](docs/pointer-architecture.md) for the full research synthesis and algorithmic design.

## Key Algorithms

- **Incremental Diff & Instant Difference Merge** (`native/crates/pointer_core/src/history.rs`): Coalesces overlapping keystroke edits into cohesive line-numbered NES diff hunks across files and extracts changed identifiers.
- **Cross-File Intent & Context Engine** (`native/crates/pointer_core/src/context.rs`): Combines multi-file edit trajectories, changed-symbol propagation, import/dependency neighborhoods, and LSP/compiler diagnostics to rank both same-file and cross-file jump targets in a KV-cache-friendly prompt layout.
- **Speculative Prefix Reuse & Minimal Diffs** (`native/crates/pointer_core/src/speculative.rs`): Zero-latency forward stability when typing matches a cached prediction, plus `Tab → Tab → Tab` chained edit-and-jump workflows.
- **Online Adaptive Confidence Calibration** (`native/crates/pointer_core/src/calibration.rs`): Client-side online logistic accept/reject gate inspired by Cursor's Online RL reward calibration ($+0.75 / -0.25$) and Copilot's contextual filter.
- **Pluggable Backends** (`native/crates/pointer_backends`):
  - **GitHub Copilot SDK** (warm session-pooled stdio bridge in `tools/copilot-bridge/index.mjs`)
  - **Google Gemini** (`gemini-2.5-flash` / Pro / Neon with `thinkingBudget` & structured JSON mode)
  - **Anthropic Claude** (`claude-sonnet-4` with ephemeral prompt caching on system + cross-file prefix)
  - **OpenAI-compatible** (OpenAI, Fireworks, vLLM, llama.cpp, LM Studio, OpenRouter) with **Speculative Edits** (`prediction.content`), `reasoning_effort`, and `prompt_cache_key`
  - **Ollama** (local FIM & chat edit models such as `qwen2.5-coder:7b`, `deepseek-coder-v2`, `zeta`)
  - **Dual-Stage Decoupled Pipeline** (`dual_stage` pairing a fast localizer with a high-precision edit generator)
  - **Arbitrary External Command** (pipe `CompiledPrompt` JSON to any Python/MLX/custom script)
- **Model Tuning & Benchmarks** (`native/crates/pointer_tune` / `pointer-tune` CLI):
  - Captures live trajectories and exports **SFT ChatML** (with `-keep` preservation balancing), **DPO/DAPO** preference pairs, **NEP tokens**, and **Zeta** datasets
  - Generates ready-to-run **Unsloth SFT/DPO**, **MLX-LM LoRA**, and **Ollama Modelfile** recipes
  - Benchmarks any backend on **Exact Match Rate (EMR)**, **Edit Similarity (ES)**, **Jump/Position Accuracy**, **Keep Accuracy**, and **p50/p95 Latency**

## Quickstart

### 1. Build, Test & Run the 3-Editor E2E UX Suite

```sh
cd native
cargo test -p pointer_core -p pointer_backends -p pointer_daemon -p pointer_tune
cargo build --release -p pointer_daemon -p pointer_tune
# Run live RSCode + Headless Neovim + VS Code E2E UX Scorecard:
node tests/e2e/run_all.mjs
```

### 2. Tune Your Own Models (`pointer-tune`)

```sh
# Export trajectories captured by pointerd into SFT or DPO/DAPO JSONL
pointer-tune export --input trajectories.jsonl --output train_sft.jsonl --format sft-chatml --keep-ratio 0.2
pointer-tune export --input trajectories.jsonl --output train_dpo.jsonl --format dpo

# Generate Unsloth, MLX-LM (Apple Silicon), or Ollama Modelfile recipes
pointer-tune recipe --target unsloth-sft --base-model Qwen/Qwen2.5-Coder-7B-Instruct --dataset train_sft.jsonl --out-dir ./tune_run
pointer-tune recipe --target mlx-lora --base-model mlx-community/Qwen2.5-Coder-7B-Instruct-4bit --dataset train_sft.jsonl --out-dir ./tune_run

# Benchmark any configured backend
pointer-tune eval --backend copilot-sdk
```

### 2. Configure Backends

Copy `pointer.example.json` to `~/.config/pointer/config.json` (or `.pointer.json` in your repo root) and set `active_backend` to any configured provider (`ollama-qwen`, `llamacpp`, `openai`, `copilot-sdk`, or your own `command`).

For the **GitHub Copilot SDK** backend:
```sh
cd tools/copilot-bridge && npm install
```

### 3. Use in Neovim

Add `editors/nvim` to your Neovim runtimepath (e.g. with `lazy.nvim`):

```lua
{
  dir = "/path/to/pointer/editors/nvim",
  config = function()
    require("pointer").setup({
      cmd = { "/path/to/pointer/native/target/release/pointerd", "--stdio" },
      backend = "ollama-qwen", -- or "copilot-sdk", "openai", "llamacpp"
    })
  end,
}
```

Commands: `:PointerTrigger`, `:PointerBackend <name>`, `:PointerStatus`, `:PointerToggle`.

### 4. Use Natively in RSCode (Forked Editor)

Pointer is wired directly into RSCode's `Workbench` (`native/crates/app/src/workbench/pointer.rs`), exposing:
- `pointer.trigger`
- `pointer.acceptOrJump`
- `pointer.dismiss`
- `pointer.toggle`
- `pointer.switchBackend`
- `pointer.status`

## License

Apache-2.0 (preserving RSCode's Apache-2.0 and VS Code's MIT notices in `NOTICE.txt`).
