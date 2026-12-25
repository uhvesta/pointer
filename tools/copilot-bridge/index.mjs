#!/usr/bin/env node
/**
 * Persistent line-delimited JSON stdio bridge between Pointer (`CopilotSdkBackend`)
 * and the official `@github/copilot-sdk`.
 *
 * Optimizations for low-latency Cursor-Tab-style completions:
 * - Keeps a single warm `CopilotClient` alive across all keystrokes.
 * - Pre-warms clean single-turn sessions keyed by `(model, systemPromptHash)` with
 *   `availableTools: []` so every prediction has zero conversation bloat AND zero
 *   cold-start session latency.
 * - Supports mid-flight cancellation via `{ "cancel": <id> }`.
 *
 * Protocol (one JSON object per line):
 *   stdin  -> { "id"?: 1, "model": "gpt-6-luna", "system": "...", "prompt": "...", "max_tokens": 512, "timeout_ms": 30000,
 *               "effort"?: "low" }   without one, the lowest that the model has; "default" leaves it to the model
 *          -> { "id"?: 1, "list": "models" }
 *          -> { "cancel": 1 }
 *   stdout -> { "id"?: 1, "text": "..." } | { "id"?: 1, "models": [...] } | { "id"?: 1, "error": "..." } | { "id": 1, "cancelled": true }
 */

import crypto from "node:crypto";
import readline from "node:readline";

let clientPromise = null;
const warmPool = new Map();
const activeRequests = new Map();

async function getClient() {
  if (!clientPromise) {
    clientPromise = (async () => {
      const { CopilotClient } = await import("@github/copilot-sdk");
      const client = new CopilotClient();
      await client.start();
      return client;
    })();
    // Someone who installs what was missing doesn't have to restart their editor for it.
    clientPromise.catch(() => (clientPromise = null));
  }
  return clientPromise;
}

function sessionKey(model, system, effort) {
  const hash = crypto.createHash("sha256").update(system || "").digest("hex").slice(0, 12);
  return `${model}:${effort ?? ""}:${hash}`;
}

/** What the user's plan has. The SDK remembers it after the first time. */
async function listModels() {
  const client = await getClient();
  return client.listModels();
}

/** Copilot looks at who is signed in when it starts, so after that failed it has to start again. */
async function startAgainNextTime() {
  const client = await clientPromise?.catch(() => null);
  clientPromise = null;
  warmPool.clear();
  await client?.stop().catch(() => {});
}

/** Someone who types can't wait for a model to think, so ask for as little of it as there is. */
async function lowestEffort(model) {
  const models = await listModels().catch(() => []);
  const efforts = models.find((it) => it.id === model)?.supportedReasoningEfforts ?? [];
  return ["none", "minimal", "low"].find((effort) => efforts.includes(effort));
}

async function createFreshSession(model, system, effort) {
  const client = await getClient();
  const reasoningEffort = effort === "default" ? undefined : (effort ?? (await lowestEffort(model)));
  return client.createSession({
    model,
    ...(reasoningEffort && { reasoningEffort }),
    availableTools: [],
    systemMessage: system ? { mode: "replace", content: system } : undefined,
  });
}

function prewarmNext(key, model, system, effort) {
  if (warmPool.has(key)) return;
  const promise = createFreshSession(model, system, effort).catch(() => null);
  warmPool.set(key, promise);
}

async function takeFreshSession(model, system, effort) {
  const key = sessionKey(model, system, effort);
  const existing = warmPool.get(key);
  warmPool.delete(key);
  let session = existing ? await existing : null;
  if (!session) {
    session = await createFreshSession(model, system, effort);
  }
  // Immediately warm the next single-turn session in the background.
  prewarmNext(key, model, system, effort);
  return session;
}

/** Close a session and remove what the SDK saved of it, which holds the user's code. */
async function destroySession(session) {
  if (!session) return;
  const client = await getClient();
  await session.disconnect().catch(() => {});
  await client.deleteSession(session.sessionId).catch(() => {});
}

async function handleRequest(req) {
  const reqId = req.id;
  if (req.list === "models") {
    const models = await listModels();
    return reqId !== undefined ? { id: reqId, models } : { models };
  }
  const model = req.model || "gpt-6-luna";
  const session = await takeFreshSession(model, req.system, req.effort ?? undefined);
  if (reqId !== undefined) {
    activeRequests.set(reqId, session);
  }

  try {
    const response = await session.sendAndWait({ prompt: req.prompt }, req.timeout_ms);
    const text =
      typeof response === "string"
        ? response
        : response?.data?.content ?? response?.content ?? "";
    return reqId !== undefined ? { id: reqId, text } : { text };
  } finally {
    if (reqId !== undefined) {
      activeRequests.delete(reqId);
    }
    void destroySession(session);
  }
}

const rl = readline.createInterface({
  input: process.stdin,
  crlfDelay: Infinity,
});

rl.on("line", async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let req;
  try {
    req = JSON.parse(trimmed);
  } catch (err) {
    process.stdout.write(`${JSON.stringify({ error: String(err) })}\n`);
    return;
  }

  if (req.cancel !== undefined) {
    const session = activeRequests.get(req.cancel);
    if (session && typeof session.abort === "function") {
      await session.abort().catch(() => {});
    }
    activeRequests.delete(req.cancel);
    process.stdout.write(`${JSON.stringify({ id: req.cancel, cancelled: true })}\n`);
    return;
  }

  try {
    const res = await handleRequest(req);
    process.stdout.write(`${JSON.stringify(res)}\n`);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    if (/authenticat|OAuth token/i.test(message)) await startAgainNextTime();
    const payload = req.id !== undefined ? { id: req.id, error: message } : { error: message };
    process.stdout.write(`${JSON.stringify(payload)}\n`);
  }
});

rl.on("close", async () => {
  const warmed = await Promise.all(warmPool.values());
  await Promise.all([...activeRequests.values(), ...warmed].map(destroySession));
  if (clientPromise) {
    const client = await clientPromise.catch(() => null);
    if (client && typeof client.stop === "function") {
      await client.stop().catch(() => {});
    }
  }
  process.exit(0);
});
