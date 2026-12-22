#!/usr/bin/env node
/**
 * Scripted stand-in for `pointerd`. `FAKE_PREDICTIONS` holds the actions to answer with, in order;
 * after the last one it answers `keep`. `test/messages` returns every message received so far.
 */
import readline from "node:readline";

const actions = JSON.parse(process.env.FAKE_PREDICTIONS ?? "[]");
const seen = [];
let served = 0;

readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (method === "test/crash") process.exit(3);
  seen.push({ method, params });
  if (id === undefined) return;
  const parts = JSON.parse(process.env.FAKE_PARTS ?? "[]");
  const results = {
    "pointer/initialize": () => ({
      active_backend: "fake",
      available_backends: ["fake"],
      untrusted_config: JSON.parse(process.env.FAKE_UNTRUSTED ?? "null"),
    }),
    "pointer/trustConfig": () => ({ active_backend: "project", available_backends: ["project"] }),
    "pointer/predict": () => ({
      id: `p${served + 1}`,
      action: actions[served++] ?? { kind: "keep" },
      backend: "fake",
    }),
    "pointer/partialAccept": () => ({ accepted_edit: parts[0] ?? null, remaining_prediction: null }),
    "test/messages": () => seen,
  };
  const result = results[method]?.() ?? { ok: true };
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`);
  if (method === "pointer/shutdown") process.exit(0);
});
