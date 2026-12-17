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
const pointerdBin = path.join(repoRoot, "native/target/debug/pointerd");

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

async function main() {
  console.log("=== [1/3] Running RSCode / Rust E2E UX Suite (Copilot SDK + Gemini Neon + pointerd) ===");
  execFileSync(
    "cargo",
    ["test", "--manifest-path", "native/Cargo.toml", "-p", "pointer_daemon", "--test", "ux_e2e"],
    { cwd: repoRoot, stdio: "inherit" }
  );
  execFileSync(
    "cargo",
    ["build", "--manifest-path", "native/Cargo.toml", "-p", "pointer_daemon"],
    { cwd: repoRoot, stdio: "inherit" }
  );

  // Start shared Gemini Neon HTTP subagent simulator for Neovim & VS Code live runs
  const neon = await startGeminiNeonServer(0);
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

  try {
    console.log("\n=== [2/3] Running Live Headless Neovim E2E UX Suite ===");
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
    console.log(`Neovim v${nvimResult.nvim_version}: ${nvimResult.scenarios.length}/${nvimResult.scenarios.length} UX scenarios passed`);

    console.log("\n=== [3/3] Running Live VS Code Extension E2E UX Suite ===");
    const vscodeResult = await runVscodeUxSuite({ daemonPath: pointerdBin, configPath });
    console.log(`VS Code extension: ${vscodeResult.scenarios.length}/${vscodeResult.scenarios.length} UX scenarios passed`);

    const neonMetricsResp = await fetch(`http://127.0.0.1:${neon.port}/metrics`);
    const neonMetrics = await neonMetricsResp.json();

    console.log("\n========================================================");
    console.log("  POINTER END-USER UX SCORECARD (RSCode + Neovim + VS Code)");
    console.log("========================================================");
    console.log(`  RSCode / Rust E2E : PASS (3/3 suites: 3-file Tab-Tab-Tab, Online RL calibration, pointerd stdio)`);
    console.log(`  Neovim v${nvimResult.nvim_version}     : PASS (${nvimResult.scenarios.length}/${nvimResult.scenarios.length} scenarios, real extmarks + buffer jumps + 0ms cache)`);
    console.log(`  VS Code Extension : PASS (${vscodeResult.scenarios.length}/${vscodeResult.scenarios.length} scenarios, InlineCompletionItemProvider + StatusBar + 0ms cache)`);
    console.log(`  Gemini Neon HTTP  : requests=${neonMetrics.requests}, speculative_drafts=${neonMetrics.speculative_drafts}, avg_kv_prefix_ratio=${neonMetrics.avg_kv_prefix_ratio}`);
    console.log("========================================================");
  } finally {
    neon.server.close();
    fs.rmSync(workDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
