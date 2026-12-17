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
  - **OpenAI-compatible** (OpenAI, Fireworks, vLLM, llama.cpp, LM Studio, OpenRouter) with **Speculative Edits** (`prediction.content`)
  - **Ollama** (local FIM & chat edit models such as `qwen2.5-coder:7b`, `deepseek-coder-v2`, `zeta`)
  - **GitHub Copilot SDK** (persistent stdio bridge in `tools/copilot-bridge/index.mjs`)
  - **Arbitrary External Command** (pipe `CompiledPrompt` JSON to any Python/MLX/custom script)

## Quickstart

### 1. Build & Test the Core Engine and Daemon

```sh
cd native
cargo test -p pointer_core -p pointer_backends -p pointer_daemon
cargo build --release -p pointer_daemon
# Binary: native/target/release/pointerd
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
