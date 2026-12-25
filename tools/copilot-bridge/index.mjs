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
 *   stdin  -> { "id"?: 1, "model": "gpt-6-luna", "system": "...", "prompt": "...", "max_tokens": 512, "timeout_ms": 30000 }
 *          -> { "cancel": 1 }
 *   stdout -> { "id"?: 1, "text": "..." } | { "id"?: 1, "error": "..." } | { "id": 1, "cancelled": true }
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
  }
  return clientPromise;
}

function sessionKey(model, system) {
  const hash = crypto.createHash("sha256").update(system || "").digest("hex").slice(0, 12);
  return `${model}:${hash}`;
}

async function createFreshSession(model, system) {
  const client = await getClient();
  return client.createSession({
    model,
    availableTools: [],
    systemMessage: system ? { mode: "replace", content: system } : undefined,
  });
}

function prewarmNext(key, model, system) {
  if (warmPool.has(key)) return;
  const promise = createFreshSession(model, system).catch(() => null);
  warmPool.set(key, promise);
}

async function takeFreshSession(model, system) {
  const key = sessionKey(model, system);
  const existing = warmPool.get(key);
  warmPool.delete(key);
  let session = existing ? await existing : null;
  if (!session) {
    session = await createFreshSession(model, system);
  }
  // Immediately warm the next single-turn session in the background.
  prewarmNext(key, model, system);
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
  const model = req.model || "gpt-6-luna";
  const reqId = req.id;
  const session = await takeFreshSession(model, req.system);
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
