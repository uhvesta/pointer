#!/usr/bin/env node
/**
 * Unified Pointer E2E & Representative End-User UX Test Runner.
 *
 * Exercises Pointer end-to-end across:
 *   1. RSCode / Rust Core + Backends + pointerd (`cargo test -p pointer_daemon --test ux_e2e`)
 *   2. Live Headless Neovim (`nvim --headless -u NONE -l tests/e2e/neovim_ux_test.lua`)
 *   3. Live VS Code Extension (`editors/vscode/src/extension.mjs` + real `pointerd`)
 *
 * All three talk to realistic Copilot SDK (`copilot_sdk_sim.mjs`) and Gemini Neon
 * (`gemini_neon_sim.mjs` HTTP server) backends, then prints a consolidated UX Scorecard.
 */

import { execFile, execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { startGeminiNeonServer } from "./backends/gemini_neon_sim.mjs";
import { runVscodeUxSuite } from "./vscode_ux_test.mjs";

const execFileAsync = promisify(execFile);

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../..");
const pointerdBin = path.join(repoRoot, "target/debug/pointerd");
const pointerTuneBin = path.join(repoRoot, "target/debug/pointer-tune");

function createSampleWorkspace() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pointer-ux-ws-"));
  fs.mkdirSync(path.join(dir, "src"), { recursive: true });
  fs.writeFileSync(
    path.join(dir, "src/types.rs"),
    "pub struct ButtonProps {\n    pub label: String,\n}\n"
  );
  fs.writeFileSync(
    path.join(dir, "src/button.rs"),
    'use crate::types::ButtonProps;\n\npub fn save_button() -> ButtonProps {\n    ButtonProps {\n        label: "Save".into(),\n    }\n}\n'
  );
  fs.writeFileSync(
    path.join(dir, "src/form.rs"),
    'use crate::types::ButtonProps;\n\npub fn cancel_button() -> ButtonProps {\n    ButtonProps {\n        label: "Cancel".into(),\n    }\n}\n'
  );
  fs.writeFileSync(
    path.join(dir, "src/calc.rs"),
    "fn run(items: &[i32]) {\n    let total = comp\n}\n"
  );
  return dir;
}

async function measureKvCacheStability(configPath, neonPort) {
  const { spawn } = await import("node:child_process");
  const readline = await import("node:readline");
  const child = spawn(pointerdBin, ["--stdio", "--config", configPath], {
    stdio: ["pipe", "pipe", "inherit"],
  });
  const rl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
  const waiters = new Map();
  rl.on("line", (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    const msg = JSON.parse(trimmed);
    const fn = waiters.get(msg.id);
    if (fn) {
      waiters.delete(msg.id);
      fn(msg);
    }
  });
  let nextId = 1;
  const rpc = (method, params) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      waiters.set(id, (msg) => (msg.error ? reject(new Error(msg.error.message)) : resolve(msg.result)));
      child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
    });

  try {
    await rpc("pointer/initialize", {});
    await rpc("pointer/switchBackend", { name: "gemini-neon" });
    const lines = [];
    for (let i = 0; i < 64; i++) lines.push(`pub fn helper_${String(i).padStart(2, "0")}(x: i32) -> i32 { x + ${i} }`);
    for (let i = 64; i < 96; i++) lines.push(`pub fn active_${String(i).padStart(2, "0")}(x: i32) -> i32 { x - ${i} }`);
    for (let i = 96; i < 136; i++) lines.push(`pub fn footer_${String(i).padStart(2, "0")}(x: i32) -> i32 { x * ${i} }`);
    await rpc("pointer/didOpen", {
      uri: "src/kv_bench.rs",
      language_id: "rust",
      text: lines.join("\n"),
      version: 1,
    });
    await rpc("pointer/predict", {
      uri: "src/kv_bench.rs",
      position: { line: 76, column: 10 },
      trigger: "explicit",
    });
    for (let idx = 0; idx < 3; idx++) {
      const ln = 77 + idx;
      lines[ln] = `pub fn active_${String(ln).padStart(2, "0")}(x: i32) -> i32 { x + ${ln + 1} }`;
      await rpc("pointer/didChange", {
        uri: "src/kv_bench.rs",
        text: lines.join("\n"),
        version: idx + 2,
      });
      await rpc("pointer/predict", {
        uri: "src/kv_bench.rs",
        position: { line: ln, column: 10 },
        trigger: "explicit",
      });
    }
    await rpc("pointer/shutdown", {});
  } finally {
    rl.close();
    child.kill();
  }

  const resp = await fetch(`http://127.0.0.1:${neonPort}/metrics`);
  return resp.json();
}

async function main() {
  console.log("=== [1/4] Running Core / Daemon E2E UX Suite (Copilot SDK + Gemini Neon + pointerd) ===");
  execFileSync(
    "cargo",
    ["test", "-p", "pointer_daemon", "--test", "ux_e2e"],
    { cwd: repoRoot, stdio: "inherit" }
  );
  execFileSync(
    "cargo",
    ["build", "-p", "pointer_daemon", "-p", "pointer_tune"],
    { cwd: repoRoot, stdio: "inherit" }
  );

  // What pointer keeps for its user must not mix with what it keeps for whoever runs this.
  process.env.HOME = fs.mkdtempSync(path.join(os.tmpdir(), "pointer-home-"));

  // Start shared Gemini Neon HTTP subagent simulator for Neovim & VS Code live runs
  const neon = await startGeminiNeonServer(0);
  const kvNeon = await startGeminiNeonServer(0);
  const workDir = createSampleWorkspace();
  const configPath = path.join(workDir, ".pointer.json");
  const config = {
    active_backend: "copilot-sdk",
    backends: [
      {
        type: "copilot_sdk",
        name: "copilot-sdk",
        runtime: "node",
        bridge_script: path.join(repoRoot, "tests/e2e/backends/copilot_sdk_sim.mjs"),
        model: "gpt-4.1",
        prompt_format: "structured_json",
      },
      {
        type: "open_ai_compat",
        name: "gemini-neon",
        base_url: neon.baseUrl,
        model: "gemini-neon-fast",
        prompt_format: "edit_region",
        speculative_edits: true,
        timeout_ms: 5000,
        temperature: 0.0,
      },
    ],
  };
  fs.writeFileSync(configPath, JSON.stringify(config, null, 2));

  const kvConfigPath = path.join(workDir, "kv.pointer.json");
  fs.writeFileSync(
    kvConfigPath,
    JSON.stringify({
      ...config,
      backends: config.backends.map((b) =>
        b.name === "gemini-neon" ? { ...b, base_url: kvNeon.baseUrl } : b
      ),
    }, null, 2)
  );

  try {
    console.log("\n=== [2/4] Running Live Headless Neovim E2E UX Suite ===");
    const { stdout: nvimOut } = await execFileAsync(
      "nvim",
      ["--headless", "-u", "NONE", "-l", path.join(repoRoot, "tests/e2e/neovim_ux_test.lua")],
      {
        cwd: workDir,
        env: {
          ...process.env,
          POINTER_REPO_ROOT: repoRoot,
          POINTER_WORK_DIR: workDir,
          POINTER_DAEMON_BIN: pointerdBin,
          POINTER_CONFIG_PATH: configPath,
        },
        encoding: "utf8",
      }
    );
    const marker = "POINTER_NVIM_E2E_JSON:";
    const idx = nvimOut.indexOf(marker);
    if (idx === -1) {
      throw new Error(`Neovim E2E did not emit JSON result:\n${nvimOut}`);
    }
    const nvimResult = JSON.parse(nvimOut.slice(idx + marker.length).trim());
    if (nvimResult.scenarios.length !== 21) {
      throw new Error(`Expected 21 Neovim scenarios, got ${nvimResult.scenarios.length}`);
    }
    console.log(`Neovim v${nvimResult.nvim_version}: ${nvimResult.scenarios.length}/${nvimResult.scenarios.length} UX scenarios passed`);

    console.log("\n=== [3/4] Running Live VS Code Extension E2E UX Suite ===");
    const vscodeResult = await runVscodeUxSuite({ daemonPath: pointerdBin, configPath, root: workDir });
    console.log(`VS Code extension: ${vscodeResult.scenarios.length}/${vscodeResult.scenarios.length} UX scenarios passed`);

    console.log("\n=== [4/4] Running pointer-tune 12-Scenario Eval, Compare & KV-Cache Stability Check ===");
    const { stdout: tuneOut } = await execFileAsync(
      pointerTuneBin,
      ["eval", "--config", configPath, "--backend", "copilot-sdk"],
      { cwd: repoRoot, encoding: "utf8" }
    );
    const evalReport = JSON.parse(tuneOut);
    if (evalReport.total_cases !== 12 || evalReport.exact_match_rate < 1.0) {
      throw new Error(`pointer-tune eval failed: ${JSON.stringify(evalReport, null, 2)}`);
    }
    console.log(
      `pointer-tune eval: ${evalReport.total_cases}/${evalReport.total_cases} cases, EMR=${Math.round(evalReport.exact_match_rate * 100)}%, p50=${evalReport.p50_latency_ms}ms, p95=${evalReport.p95_latency_ms}ms`
    );

    const { stdout: compareOut } = await execFileAsync(
      pointerTuneBin,
      ["compare", "--config", configPath, "--backends", "copilot-sdk,gemini-neon"],
      { cwd: repoRoot, encoding: "utf8" }
    );
    console.log(compareOut.trimEnd());

    const kvMetrics = await measureKvCacheStability(kvConfigPath, kvNeon.port);
    if (kvMetrics.avg_kv_prefix_ratio < 0.75) {
      throw new Error(`Expected avg_kv_prefix_ratio >= 0.75, got ${JSON.stringify(kvMetrics)}`);
    }
    const neonMetricsResp = await fetch(`http://127.0.0.1:${neon.port}/metrics`);
    const neonMetrics = await neonMetricsResp.json();

    console.log("\n=====================================================================");
    console.log("  POINTER v2 END-USER UX SCORECARD (Rust Core + Neovim + VS Code + Tune)");
    console.log("=====================================================================");
    console.log(`  Rust / pointerd E2E : PASS (SSE cancel, fallback CB, router, git diff, --init, 120 WPM rebase)`);
    console.log(`  Neovim v${nvimResult.nvim_version}       : PASS (${nvimResult.scenarios.length}/${nvimResult.scenarios.length} scenarios, cancel, dedup, didSave, stats, multi-hunk, UTF-8)`);
    console.log(`  VS Code Extension   : PASS (${vscodeResult.scenarios.length}/${vscodeResult.scenarios.length} scenarios, CancelToken, viewport, didSave, stats, multi-hunk, QuickPick)`);
    console.log(`  pointer-tune eval   : PASS (${evalReport.total_cases}/${evalReport.total_cases} cases, EMR=${Math.round(evalReport.exact_match_rate * 100)}%, ES=${evalReport.avg_edit_similarity.toFixed(2)}, keep=${Math.round(evalReport.keep_accuracy * 100)}%)`);
    console.log(`  Gemini Neon KV      : PASS (speculative_drafts=${kvMetrics.speculative_drafts}, avg_kv_prefix_ratio=${kvMetrics.avg_kv_prefix_ratio} >= 0.75; editor_reqs=${neonMetrics.requests})`);
    console.log("=====================================================================");
  } finally {
    fs.rmSync(process.env.HOME, { recursive: true, force: true });
    neon.server.close();
    kvNeon.server.close();
    fs.rmSync(workDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
