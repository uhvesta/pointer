#!/usr/bin/env node
/**
 * Realistic GitHub Copilot SDK Bridge Simulator for E2E & UX testing.
 *
 * Speaks the exact same stdio JSONL protocol as `tools/copilot-bridge/index.mjs`,
 * so `CopilotSdkBackend` exercises its real persistent child-process transport.
 *
 * Parses Pointer's actual compiled prompt sections (Active File, Inferred Refactoring Intent,
 * Recent Yank / Clipboard, Active Diagnostics, Recent Edit History, Candidate Next-Edit Locations,
 * Editable Region) and synthesizes context-aware StructuredJson predictions.
 */

import readline from "node:readline";

const LATENCY_MS = Number(process.env.POINTER_COPILOT_LATENCY_MS ?? 35);

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function extractBetween(text, startMarker, endMarker) {
  const s = text.indexOf(startMarker);
  if (s === -1) return "";
  const after = s + startMarker.length;
  const e = text.indexOf(endMarker, after);
  if (e === -1) return text.slice(after);
  return text.slice(after, e);
}

function parseActiveFile(prompt) {
  const m = prompt.match(/### Active File: ([^\s(]+)/);
  return m ? m[1] : "";
}

function parseFirstCandidateJump(prompt) {
  const sectionIdx = prompt.indexOf("### Candidate Next-Edit Locations");
  if (sectionIdx === -1) return null;
  const section = prompt.slice(sectionIdx);
  const m = section.match(/- ([^\s:]+):\d+ \(0-indexed line (\d+), col (\d+)\) — ([^\n]+)/);
  if (!m) return null;
  return {
    uri: m[1],
    line: Number(m[2]),
    column: Number(m[3]),
    reason: m[4].trim(),
  };
}

function parseRenameSignal(prompt, activeFile, cleanEditable) {
  const matches = [...prompt.matchAll(/Renamed identifier `([^`]+)` -> `([^`]+)` in `([^`]+)`/g)];
  for (let i = matches.length - 1; i >= 0; i--) {
    const [, oldId, newId, file] = matches[i];
    if (file === activeFile && (!cleanEditable || cleanEditable.includes(oldId))) {
      return { oldId, newId };
    }
  }
  return null;
}

function inferPrediction(prompt) {
  const activeFile = parseActiveFile(prompt);
  const rawEditable = extractBetween(
    prompt,
    "<|editable_region_start|>\n",
    "\n<|editable_region_end|>"
  );
  const cleanEditable = rawEditable.replace("<|user_cursor_is_here|>", "");
  const hasHistoryAria = prompt.includes("aria_label");
  const hasMissingAriaDiag = prompt.includes("missing field `aria_label`");
  const candidateJump = parseFirstCandidateJump(prompt);
  const rename = parseRenameSignal(prompt, activeFile, cleanEditable);

  // 1. Multi-hunk identifier rename driven by Inferred Refactoring Intent
  if (rename && cleanEditable.includes(rename.oldId)) {
    const escaped = rename.oldId.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const rewritten = cleanEditable.replace(new RegExp(`\\b${escaped}\\b`, "g"), rename.newId);
    if (rewritten !== cleanEditable) {
      return {
        action: "edit",
        rewritten_region: rewritten,
        next_jump: null,
      };
    }
  }

  // 2. Yank / clipboard intent inference (`ApiUser` -> `UserDto`)
  if (
    prompt.includes("### Recent Yank / Clipboard") &&
    prompt.includes("struct ApiUser") &&
    cleanEditable.includes("UserDto { }")
  ) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        "UserDto { }",
        "UserDto { id: u.id, email: u.email }"
      ),
      next_jump: null,
    };
  }

  // 3. Diagnostic-driven TypeScript type fix
  if (
    prompt.includes("Type 'string' is not assignable to type 'number'") &&
    cleanEditable.includes('const port: number = "8080";')
  ) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        'const port: number = "8080";',
        "const port: number = 8080;"
      ),
      next_jump: null,
    };
  }

  // 4. Cross-file Python signature caller update
  if (
    activeFile.endsWith("worker.py") &&
    prompt.includes("timeout=5.0") &&
    cleanEditable.includes('fetch_data("https://example.com")')
  ) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        'fetch_data("https://example.com")',
        'fetch_data("https://example.com", timeout=5.0)'
      ),
      next_jump: null,
    };
  }

  // 5. Zero-latency forward stability / UTF-8 inline completion test
  if (cleanEditable.includes("let total = comp") && !cleanEditable.includes("compute_total")) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        "let total = comp",
        "let total = compute_total(items);"
      ),
      next_jump: null,
    };
  }

  // 6. Cross-file refactor step 1: added `aria_label` in types.rs -> jump to first caller (open or unopened)
  if (activeFile.endsWith("types.rs") && cleanEditable.includes("aria_label") && candidateJump) {
    return {
      action: "jump",
      uri: candidateJump.uri,
      line: candidateJump.line,
      column: candidateJump.column,
      reason: candidateJump.reason,
    };
  }

  // 7. Cross-file refactor step 2: button.rs -> fill aria_label & chain jump to form.rs
  if (
    activeFile.endsWith("button.rs") &&
    (hasHistoryAria || hasMissingAriaDiag) &&
    cleanEditable.includes('label: "Save".into(),') &&
    !cleanEditable.includes("aria_label:")
  ) {
    const rewritten = cleanEditable.replace(
      'label: "Save".into(),',
      'label: "Save".into(),\n        aria_label: "Save Changes".into(),'
    );
    const nextJump =
      candidateJump && !candidateJump.uri.endsWith("button.rs") ? candidateJump : null;
    return {
      action: "edit",
      rewritten_region: rewritten,
      next_jump: nextJump,
    };
  }

  // 8. Cross-file refactor step 3: form.rs -> fill aria_label
  if (
    activeFile.endsWith("form.rs") &&
    (hasHistoryAria || hasMissingAriaDiag) &&
    cleanEditable.includes('label: "Cancel".into(),') &&
    !cleanEditable.includes("aria_label:")
  ) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        'label: "Cancel".into(),',
        'label: "Cancel".into(),\n        aria_label: "Cancel Action".into(),'
      ),
      next_jump: null,
    };
  }

  // 9. Unopened disk file modal.rs -> fill aria_label
  if (
    activeFile.endsWith("modal.rs") &&
    hasHistoryAria &&
    cleanEditable.includes('label: "Close".into(),') &&
    !cleanEditable.includes("aria_label:")
  ) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        'label: "Close".into(),',
        'label: "Close".into(),\n        aria_label: "Close Modal".into(),'
      ),
      next_jump: null,
    };
  }

  // What `pointerd --test` asks.
  if (cleanEditable.includes("def add(a, b):")) {
    return { action: "edit", rewritten_region: "def add(a, b):\n    return a + b", next_jump: null };
  }

  // 10. Duplicate closing delimiter dedup test (intentionally emits extra `)` for Pointer to dedup)
  if (activeFile.endsWith("view.ts") && cleanEditable.includes("render(title);")) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace("render(title);", "render(title, count));"),
      next_jump: null,
    };
  }

  // 11. Go idiomatic error propagation
  if (
    activeFile.endsWith("repo.go") &&
    cleanEditable.includes("user, err := repo.Find(ctx, id)") &&
    !cleanEditable.includes("if err != nil")
  ) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        "user, err := repo.Find(ctx, id)",
        "user, err := repo.Find(ctx, id)\n\tif err != nil {\n\t\treturn nil, err\n\t}"
      ),
      next_jump: null,
    };
  }

  // 12. Multi-line Rust builder chain
  if (
    activeFile.endsWith("builder.rs") &&
    cleanEditable.includes("let req = Request::new()") &&
    !cleanEditable.includes(".timeout(")
  ) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        "let req = Request::new()",
        'let req = Request::new()\n        .header("accept", "application/json")\n        .timeout(Duration::from_secs(5));'
      ),
      next_jump: null,
    };
  }

  // 13. Same-file distant jump after changing signature at top of pipeline.rs
  if (activeFile.endsWith("pipeline.rs") && candidateJump && candidateJump.uri.endsWith("pipeline.rs")) {
    return {
      action: "jump",
      uri: candidateJump.uri,
      line: candidateJump.line,
      column: candidateJump.column,
      reason: candidateJump.reason,
    };
  }

  // 14. Noisy suggestion scenario for Online Calibration testing
  if (cleanEditable.includes("// TODO: noisy_probe")) {
    return {
      action: "edit",
      rewritten_region: cleanEditable.replace(
        "// TODO: noisy_probe",
        "// TODO: noisy_probe\nlet unwanted_suggestion = 123;"
      ),
      next_jump: null,
    };
  }

  return { action: "keep" };
}

/** In a talk about the goal, write down everything that the developer says. */
function answerInTalk(prompt) {
  if (!prompt.includes("### The talk")) return null;
  const said = prompt.slice(prompt.lastIndexOf("Developer: ") + "Developer: ".length, prompt.lastIndexOf("\n\nYou:"));
  const goal = extractBetween(prompt, "<goal>\n", "\n</goal>").replace("(nothing yet)", "");
  return `Got it: ${said}\n\n<goal>\n${`${goal}\n- ${said}`.trim()}\n</goal>`;
}

const rl = readline.createInterface({
  input: process.stdin,
  crlfDelay: Infinity,
});

rl.on("line", async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  try {
    const req = JSON.parse(trimmed);
    if (req.cancel !== undefined) return;
    if (LATENCY_MS > 0) await sleep(LATENCY_MS);
    if (req.list === "models") {
      const models = [
        { id: "gpt-4.1", name: "GPT-4.1" },
        { id: "mai-code-sim", name: "MAI Code (stand-in)", billing: { multiplier: 0.25 } },
        { id: "off-sim", name: "Turned off", policy: { state: "disabled" } },
      ];
      process.stdout.write(`${JSON.stringify({ id: req.id, models })}\n`);
      return;
    }
    const text = answerInTalk(req.prompt || "") ?? JSON.stringify(inferPrediction(req.prompt || ""));
    process.stdout.write(`${JSON.stringify({ id: req.id, text })}\n`);
  } catch (err) {
    process.stdout.write(`${JSON.stringify({ error: String(err) })}\n`);
  }
});
