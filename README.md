# Pointer

**Pointer** is an open, editor-agnostic, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine modeled after Cursor Tab, Supermaven, Zed Zeta, and the NEP/NES research literature.

It ships as a lean Rust core (`pointer_core`), pluggable backends (`pointer_backends`), a standalone JSON-RPC 2.0 daemon (`pointerd`), a model-tuning & evaluation CLI (`pointer-tune`), a **Neovim** plugin (`editors/nvim`), and a **VS Code / RSCode / VSCodium** extension (`editors/vscode`).

> See [docs/pointer-architecture.md](docs/pointer-architecture.md) for the full research synthesis and algorithmic design.

## Key Capabilities

- **Incremental Diff & Instant Difference Merge** (`crates/pointer_core/src/history.rs`): Coalesces overlapping keystroke edits into cohesive line-numbered NES diff hunks across files and extracts changed identifiers (filtering primitive types).
- **Cross-File Intent & On-Disk Workspace Index** (`crates/pointer_core/src/context.rs`, `workspace_index.rs`): Combines multi-file edit trajectories, an inverted on-disk symbol index for unopened files, passive viewport snapshots, scope-aware editable windows, and LSP/compiler diagnostics to rank both same-file and cross-file jump targets in a KV-cache-friendly prompt order.
- **Multi-Hunk Surgical LCS Diff, Partial Accept & 0 ms Prefetch** (`crates/pointer_core/src/speculative.rs`): Produces disjoint minimal hunks inside an editable region, supports word/line partial acceptance, advances cached insertions in 0 ms when typing ahead, and prefetches `next_jump` targets for instant `Tab → Tab → Tab` chains.
- **Online Adaptive Confidence Calibration** (`crates/pointer_core/src/calibration.rs`): Client-side logistic accept/reject gate updated via online SGD, with disk persistence and live tuning.
- **Pluggable 2026 Model Backends** (`crates/pointer_backends`):
  - **GitHub Copilot SDK** (warm session-pooled stdio bridge in `tools/copilot-bridge/index.mjs`)
  - **Google Gemini** (`gemini-2.5-flash` / Pro / Neon with `thinkingBudget` & structured JSON mode)
  - **Anthropic Claude** (`claude-sonnet-4` with ephemeral prompt caching on system + cross-file prefix)
  - **OpenAI-compatible** (OpenAI, Fireworks, vLLM, llama.cpp, LM Studio, OpenRouter) with **Speculative Edits** (`prediction.content`), `reasoning_effort`, and `prompt_cache_key`
  - **Ollama** (local FIM & chat edit models such as `qwen2.5-coder:7b`, `deepseek-coder-v2`, `zeta`)
  - **Dual-Stage Decoupled Pipeline** (`dual_stage` pairing a fast localizer with a high-precision edit generator)
  - **Arbitrary External Command** (pipe `CompiledPrompt` JSON to any Python/MLX/custom script)
- **Model Tuning & Benchmarks** (`crates/pointer_tune` / `pointer-tune` CLI):
  - Exports live trajectories into **SFT ChatML** (with `-keep` preservation balancing), **DPO/DAPO** preference pairs, **NEP tokens**, and **Zeta** JSONL
  - Generates runnable **Unsloth SFT/DPO**, **MLX-LM LoRA**, and **Ollama Modelfile** recipes
  - Benchmarks any backend on **Exact Match Rate (EMR)**, **Edit Similarity (ES)**, **Jump/Position Accuracy**, **Keep Accuracy**, and **p50/p95 Latency**

## Quickstart

### 1. Build, Test & Run the E2E UX Suite

```sh
cargo test --workspace
cargo build --release --workspace
# Binaries: target/release/pointerd and target/release/pointer-tune

# Run live Rust + Headless Neovim + VS Code E2E UX Scorecard:
node tests/e2e/run_all.mjs
```

### 2. Configure Backends

Copy `pointer.example.json` to `~/.config/pointer/config.json` (or `.pointer.json` in your repo root) and set `active_backend` (`copilot-sdk`, `gemini-flash`, `claude-sonnet`, `openai`, `ollama-qwen`, `llamacpp`, `fast-loc-copilot-edit`, or your own `command`).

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
      cmd = { "/path/to/pointer/target/release/pointerd", "--stdio" },
      backend = "copilot-sdk", -- or "gemini-flash", "ollama-qwen", "openai", "llamacpp"
    })
  end,
}
```

### 4. Use in VS Code / RSCode / VSCodium

Load `editors/vscode` as an extension and set `pointer.daemonPath` to `/path/to/pointer/target/release/pointerd`.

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
