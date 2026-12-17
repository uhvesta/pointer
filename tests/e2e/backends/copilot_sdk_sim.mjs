#!/usr/bin/env node
/**
 * Realistic GitHub Copilot SDK Bridge Simulator for E2E & UX testing.
 *
 * Speaks the exact same stdio JSONL protocol as `tools/copilot-bridge/index.mjs`,
 * so `CopilotSdkBackend` exercises its real persistent child-process transport.
 *
 * Unlike a dumb mock, this simulator parses Pointer's actual compiled prompt
 * (Active File, Editable Region, Diagnostics, Recent Edit History, Candidate Jumps)
 * and synthesizes context-aware StructuredJson predictions.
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

  // 1. Zero-latency forward stability test: typing `let total = comp`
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

  // 2. Cross-file refactor step 1: user just added `aria_label` in types.rs -> jump to first broken caller!
  if (activeFile.endsWith("types.rs") && cleanEditable.includes("aria_label") && candidateJump) {
    return {
      action: "jump",
      uri: candidateJump.uri,
      line: candidateJump.line,
      column: candidateJump.column,
      reason: candidateJump.reason,
    };
  }

  // 3. Cross-file refactor step 2: in button.rs with missing `aria_label` field -> fill it & chain jump to form.rs!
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

  // 4. Cross-file refactor step 3: in form.rs with missing `aria_label` -> fill it!
  if (
    activeFile.endsWith("form.rs") &&
    (hasHistoryAria || hasMissingAriaDiag) &&
    cleanEditable.includes('label: "Cancel".into(),') &&
    !cleanEditable.includes("aria_label:")
  ) {
    const rewritten = cleanEditable.replace(
      'label: "Cancel".into(),',
      'label: "Cancel".into(),\n        aria_label: "Cancel Action".into(),'
    );
    return {
      action: "edit",
      rewritten_region: rewritten,
      next_jump: null,
    };
  }

  // 5. Noisy suggestion scenario for Online Calibration testing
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

const rl = readline.createInterface({
  input: process.stdin,
  crlfDelay: Infinity,
});

rl.on("line", async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  try {
    const req = JSON.parse(trimmed);
    if (LATENCY_MS > 0) await sleep(LATENCY_MS);
    const prediction = inferPrediction(req.prompt || "");
    process.stdout.write(`${JSON.stringify({ text: JSON.stringify(prediction) })}\n`);
  } catch (err) {
    process.stdout.write(`${JSON.stringify({ error: String(err) })}\n`);
  }
});
