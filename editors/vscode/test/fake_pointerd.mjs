#!/usr/bin/env node
/**
 * Scripted stand-in for `pointerd`. `FAKE_PREDICTIONS` holds the actions to answer with, in order;
 * after the last one it answers `keep`. `test/messages` returns every message received so far.
 */
import readline from "node:readline";

const actions = JSON.parse(process.env.FAKE_PREDICTIONS ?? "[]");
const seen = [];
let served = 0;
let active = "fake";
let goal = JSON.parse(process.env.FAKE_GOAL ?? "null");
const goals = new Map();
let root;

readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (method === "pointer/initialize") active = params.backend ?? "fake";
  if (method === "pointer/initialize") root = params.workspace_root;
  if (method === "pointer/changeProject") {
    goals.set(root, goal);
    root = params.workspace_root;
    goal = goals.get(root) ?? null;
  }
  if (method === "test/crash") process.exit(3);
  if (method === "pointer/setGoal") goal = params.text.trim() ? { text: params.text.trim(), days: 0 } : null;
  seen.push({ method, params });
  if (id === undefined) return;
  const parts = JSON.parse(process.env.FAKE_PARTS ?? "[]");
  const results = {
    "pointer/initialize": () => ({
      active_backend: active,
      available_backends: ["fake"],
      goal,
      untrusted_config: JSON.parse(process.env.FAKE_UNTRUSTED ?? "null"),
    }),
    "pointer/changeProject": () => ({ active_backend: active, goal }),
    "pointer/goal": () => ({ result: goal }),
    "pointer/setGoal": () => ({ result: goal }),
    "pointer/chat": () => ({ text: `About ${params.text}: which port?`, goal: `${params.goal}\n- ${params.text}`.trim() }),
    "pointer/models": () => ({ providers: JSON.parse(process.env.FAKE_PROVIDERS ?? "[]") }),
    "pointer/chatModels": () => ({ active: params.backend ?? active, available: ["claude-haiku", "mine"] }),
    "pointer/trustConfig": () => ({ active_backend: "project", available_backends: ["project"] }),
    "pointer/predict": () => {
      const { has_more = false, ...action } = actions[served++] ?? { kind: "keep" };
      return { id: `p${served}`, action, backend: "fake", has_more };
    },
    "pointer/partialAccept": () => ({ accepted_edit: parts[0] ?? null, remaining_prediction: null }),
    "pointer/status": () => ({ available_backends: ["claude-haiku", "zeta", "mock", "mine"] }),
    "pointer/doctor": () => ({ backends: [{ active: true, ready: process.env.FAKE_NOT_READY !== "yes" }] }),
    "pointer/unresolved": () => JSON.parse(process.env.FAKE_UNRESOLVED ?? "[]"),
    "pointer/telemetry": () => ({ accepted_count: 3, rejected_count: 1, p50_latency_ms: 210 }),
    "pointer/test": () =>
      process.env.ANTHROPIC_API_KEY === "good"
        ? { ok: true, latency_ms: 321 }
        : { ok: false, problem: "The model's provider refused the API key.", detail: "answered 401" },
    "test/messages": () => seen,
  };
  if (method === "pointer/chat" && params.text === "fail") {
    const error = { code: -32000, message: "answered 401", data: { problem: "The model's provider refused the API key." } };
    return void process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, error })}\n`);
  }
  const result = results[method]?.() ?? { ok: true };
  // `null` is an answer too.
  const answer = method === "pointer/goal" || method === "pointer/setGoal" ? result : { result };
  const send = () => process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, ...answer })}\n`);
  if (method === "pointer/predict" && process.env.FAKE_DELAY) return void setTimeout(send, Number(process.env.FAKE_DELAY));
  send();
  if (method === "pointer/shutdown") process.exit(0);
});
