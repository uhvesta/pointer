# Pointer

**Pointer** is an open, editor-agnostic, multi-backend **Next Edit Prediction (NEP)** and **Cross-File Intent Inference** engine modeled after Cursor Tab, Supermaven, Zed Zeta, and the NEP/NES research literature.

It ships as a standalone Rust workspace containing `pointer_core`, pluggable resilient backends (`pointer_backends`), an async JSON-RPC 2.0 daemon (`pointerd`), a model-tuning & evaluation CLI (`pointer-tune`), a **Neovim** plugin (`editors/nvim`), and a **VS Code / VSCodium** extension (`editors/vscode`).

> **Is it better than Cursor?** [docs/quality-bar.md](docs/quality-bar.md) says what that has to mean, what has been measured, and what hasn't.
>
> See [docs/pointer-architecture.md](docs/pointer-architecture.md) for the full research synthesis and algorithmic design.

## Key Capabilities

- **Incremental Diff, Rename Detection & Refactor Signals** (`crates/pointer_core/src/history.rs`): Coalesces overlapping keystroke edits into cohesive line-numbered NES diff hunks across files, detects identifier renames, filters primitive types, and surfaces explicit refactoring intent in prompts.
- **Cross-File Intent, Git Diff, Yank Signals & Incremental Workspace Index** (`crates/pointer_core/src/context.rs`, `workspace_index.rs`): Combines multi-file edit trajectories, enclosing-declaration caller discovery (both same-file distant call sites and unopened workspace files), compact outlines of unopened imported modules, the declarations of what the code near the cursor uses, also from the editor's language server, the branch name, suggestions you turned down and text you just deleted, uncommitted `git diff` session seeding, $O(k)$ incremental re-indexing on `pointer/didSave`, recent yank/clipboard intent (`pointer/didYank` / `TextYankPost`), passive viewport snapshots, scope-aware editable windows, and LSP/compiler diagnostics.
- **Block-Quantized KV-Cache Layout** (`crates/pointer_core/src/context.rs`, `prompt.rs`): Uses 16-line block-quantized editable windows, 32-line quantized prefixes, and strict stable→volatile prompt ordering (with `\n### Session Signals\n` cache splitting for Anthropic ephemeral prompt caching), sustaining `>75%` KV-cache prefix reuse across consecutive edits.
- **Production Guardrails & Balanced Parsing** (`crates/pointer_core/src/prompt.rs`, `engine.rs`): Brace-balanced string-aware JSON extraction (immune to trailing prose with `{}`), closing-delimiter suffix deduplication (`strip_overlapping_suffix` preventing `foo(x))`), hallucinated truncation guard on automatic edits, and jump target URI/line clamping against known workspace files.
- **Multi-Hunk LCS Diff, Post-Hoc Rebasing & Auto-Prefetch** (`crates/pointer_core/src/speculative.rs`, `engine.rs`): Produces disjoint minimal hunks, supports word/line partial acceptance (`<M-Right>` / `<M-Down>`), rebases in-flight single- and multi-line insertions while typing at 120+ WPM (suppressing stale incompatible replacements), advances cached insertions in 0 ms when typing ahead, and prefetches `next_jump` targets (including unopened disk files) for instant `Tab → Tab → Tab` chains.
- **Suggestions while you type** (`crates/pointer_daemon/src/dispatch.rs`, `pointer_core/src/rebase.rs`): Up to two model requests run at once, the oldest and the newest. Whichever comes back first with something that still fits what you have typed since is shown, so typing on doesn't throw away the wait so far. Cancelled requests are answered at once and stopped shortly after. No model call holds up anything else.
- **Broken-by-your-edit jumps** (`crates/pointer_core/src/breakage.rs`): Finds calls that no longer match a function's parameters, values missing a field that was just added, and uses of a renamed declaration, in open and unopened files, without a language server or a model.
- **Telemetry & Health Diagnostics** (`crates/pointer_daemon`): Auto-saves online calibrator weights periodically and on shutdown, and provides `pointerd --init`, `pointerd --test`, `pointerd --doctor`, `:checkhealth pointer`, `:PointerDoctor`, `:PointerStats`, `pointer.doctor`, and `pointer.stats`. The doctor says when a configured model has been retired.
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

You need [Rust](https://rustup.rs), plus Node.js for VS Code.

### VS Code and VSCodium (1.100 or later)

```sh
cd editors/vscode
npm run package                             # builds pointerd and puts it in the extension
code --install-extension pointer-*.vsix
```

GitHub Actions also keeps a ready-made `.vsix` for Linux, Macs and Windows under each run on `main`.

Then click **Pointer** in the status bar and choose a model. Pointer asks for an API key if that model needs one, keeps it in your system's password store, and tries the model at once.

| Key | What it does |
| --- | --- |
| `Tab` | Take the suggestion, or go to the next place that needs a change |
| `Alt+→`, `Alt+↓` | Take only the next word or line |
| `Esc` | Turn the suggestion down |
| `Alt+\` | Ask for a suggestion, or for a different one |

When an edit breaks code elsewhere, such as a new field that two callers don't set, `Tab` goes to each place in turn and offers the repair there. In text for people, such as a README, Pointer carries a rename through and completes code and tables, but it leaves your sentences to you unless you ask with `Alt+\`.

Say what you're building first, and every suggestion goes by it. Click Pointer in VS Code's status bar and choose **Goal**. Anything longer is edited as text, with **Pointer: Edit the Goal as Text**. In Neovim use `:PointerGoal` followed by the goal, `:PointerGoal` alone to see and change it, and `:PointerGoal!` to clear it. A sentence or two is enough, such as "a todo server in Go, with SQLite in dev and PostgreSQL in prod". Then type, or make an empty file such as `main.go` and press `Tab`: pointer writes a first version of it for your goal. That one is short and calls the pieces that it needs, and `Tab` then goes to each of them.

What your code and your latest edits say wins over the goal, so an old one does little harm. A goal belongs to the branch that you are on, and a new branch from there takes it along. After a week pointer asks whether it still holds (in VS Code). Goals are kept in `~/.config/pointer/goals.json`, never in your project, and nothing in a project can set one. Like your code, the goal is sent to the model that you chose.

Not sure yet what exactly you want? Choose **Work out the goal in a chat** from the same menu, or `:PointerChat` in Neovim. A model asks what is unclear, one or two things at a time, and writes the goal down as you go. You can change it by hand at any time, and suggestions go by it only once you say so. They see that short goal and never the talk. Open the chat again later and it goes on from the goal that you have. The model gets your messages, the names of your files, the start of the files that you have open, and the first part of notes such as `AGENTS.md` and `README.md`, without the files that you left out. It can be another model than the one that writes your suggestions: a bigger one can take its time here. Pick it in the chat, or with `chat_backend` in Neovim and in your own config. Models that only complete code, such as Zeta, can't talk.

You can write from the top down as well. Write `main.go` first, with calls to a config, a store and an API that don't exist yet, and `Tab` leads from one missing piece to the next. The hint names the file first, such as `Tab -> new file store/store.go`. The first `Tab` creates it and drafts what your code needs from it, the second takes the draft, and the next one goes on to the next piece. Functions that `main.go` itself lacks are written below it, one for each `Tab`. Undo takes back the draft and then the file, and closing a new file that is still empty removes it. Escape means not now: the offers come back when your code needs something more, or when you follow another one. The command **Pointer: Write What's Missing**, or `:PointerMissing` in Neovim, goes to the next missing piece at any time. Pointer finds missing files in Go, TypeScript, JavaScript, Python, Rust, Java, Kotlin, Ruby and C, and leaves alone what looks like it comes from a library.

A suggestion takes one step at a time. While you are in the middle of a line, `Tab` finishes that line, with its block if it starts one, and the lines below it come with the next `Tab`. They are there already, so you don't wait for them. Ask for a suggestion yourself, and you see all of it at once.

The status bar item is also where you change or test the model, and turn Pointer off everywhere or for one language.

You can also leave code out while you write, and `Tab` leads back to it: a body with nothing in it but a `TODO` comment or a "not implemented" error, or `todo!()` in Rust. This is for what you have just left out. An older one is offered only when you ask, with **Pointer: Write What's Missing** or `:PointerMissing`, and a TODO next to code that works is taken as a note to yourself.

### Neovim (0.9 or later)

```sh
cargo build --release --workspace
```

Then add `editors/nvim`, for example with `lazy.nvim`:

```lua
{
  dir = "/path/to/pointer/editors/nvim",
  config = function()
    require("pointer").setup({
      -- backend = "copilot/gpt-6-luna", -- any name that `pointerd --models` prints; by default your config's active_backend
    })
  end,
}
```

It finds the `pointerd` in the same checkout, or else on your `PATH`. Set the API key in the shell that starts Neovim. Then run `:checkhealth pointer`: it tries the model and says what is missing.

A file belongs to the project around it, wherever you started Neovim: the folder that you are in if it holds a repository or a file such as `go.mod`, or else the nearest one above the file that does. Work on a file from another project, and pointer turns to that one, with its own goal and settings. In VS Code each folder of a window is a project in the same way.

The keys are `<Tab>`, `<M-Right>`, `<M-Down>`, `<C-]>` to turn a suggestion down and `<M-\>` to ask for one, or for a different one. In Neovim a new file is only a buffer until you write it. `:PointerToggle` turns suggestions on and off, `:PointerBackend` changes the model, and `disabled_filetypes` leaves whole languages out. `require("pointer").statusline()` is there for your status line.

### Choose a model

| Model | You need | Your code goes to |
| --- | --- | --- |
| Zeta 2.1, made for exactly this | a GPU with about 16 GB, and `vllm serve zed-industries/zeta-2.1 --max-model-len 8192` | nobody |
| Any model of Anthropic, OpenAI or Google, such as Claude Haiku, GPT-6 Luna or Gemini Flash-Lite | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or `GEMINI_API_KEY` | that provider |
| Any model in Ollama, such as Qwen 2.5 Coder, which only fills in text at the cursor | Ollama | nobody |
| Any model of your GitHub Copilot plan | `npm install` in `tools/copilot-bridge`, and to be signed in with `gh auth login` | GitHub |

You don't have to list them anywhere. The menu asks each provider that you have a key, a plan or a server for what it has now, so a new model is there as soon as they add it, and one that your plan leaves out isn't. That goes for the suggestions and for the chat that writes the goal: in Neovim `:PointerBackend` and `:PointerChatModel` show the same list. `pointerd --models` prints it. Each model has a name such as `copilot/gpt-6-luna`, `openai/gpt-6-luna` or `ollama/qwen3:8b`, which works everywhere that a backend's name does: `pointer.backend` in VS Code, `backend` in Neovim, and `active_backend` or a fallback chain in your own config. Small, quick models suit completion best. A model that thinks is asked to do as little of that as it can.

If suggestions don't come, `pointerd --test` tries the model and says why in plain words. `pointerd --doctor` checks every model in your config.

Files that tend to hold secrets, such as `.env` and `*.pem`, are never sent, and neither is unopened code of yours that `.gitignore` leaves out. Of libraries, only the declarations of what you use are. `pointer.disabledFiles` in VS Code and `disabled_files` in Neovim hold the list.

### Your own config

`pointerd --init` writes a `.pointer.json` that uses whatever it found, a local model first, and falls back to the next when one is down. Or copy `pointer.example.json` to `~/.config/pointer/config.json` and set `active_backend` to any backend in it.

A `.pointer.json` can name programs to run and servers to send your code and keys to, so one that you didn't write with `--init` is used only after you agree to it: press the button in VS Code, or run `:PointerTrust` in Neovim or `pointerd --trust` in the project. If the file changes, pointer asks again.

`prompt_format` decides what the model is asked for:

| Format | For | The model writes |
| --- | --- | --- |
| `edit_span` | any chat model | only the lines that change |
| `zeta2_1` | Zeta 2.1 | only the blocks that change |
| `fim` | fill-in-the-middle models such as Qwen-Coder | the text at the cursor |
| `edit_region`, `structured_json` | configs from before `edit_span`, and models tuned on them | the whole region again, which is slow |

A `fim` model behind a server that takes no `suffix` field (vLLM, for one) also needs its layout, for example `"fim_template": "<|fim_prefix|>{prefix}<|fim_suffix|>{suffix}<|fim_middle|>"` for Qwen-Coder.

### Work on pointer itself

```sh
cargo test --workspace
node tests/e2e/run_all.mjs           # Rust, headless Neovim and the VS Code extension against stand-in models
node tests/bench/typing.mjs          # do suggestions come in time while someone types?

# The packaged extension in VS Code itself, driven with real keys. Needs Node 24 and Google Chrome.
(cd editors/vscode && npm run package) && cd tests/real-editor && npm ci && npm test
pointer-tune bench --context         # does the prompt hold what each edit depends on? Needs no model
```

### Benchmark, tune and replay models (`pointer-tune`)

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
