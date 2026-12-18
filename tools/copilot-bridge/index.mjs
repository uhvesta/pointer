#!/usr/bin/env node
/**
 * Persistent line-delimited JSON stdio bridge between Pointer (`CopilotSdkBackend`)
 * and the official `@github/copilot-sdk`.
 *
 * Optimizations for low-latency Cursor-Tab-style completions:
 * - Keeps a single warm `CopilotClient` alive across all keystrokes.
 * - Maintains a warm session pool keyed by `(model, systemPromptHash)` with automatic
 *   periodic rotation (every `MAX_TURNS_PER_SESSION` turns) so context never bloats
 *   while avoiding cold session-creation latency on every keystroke.
 *
 * Protocol (one JSON object per line):
 *   stdin  -> { "model": "gpt-4.1", "system": "...", "prompt": "...", "max_tokens": 512 }
 *   stdout -> { "text": "..." } | { "error": "..." }
 */

import crypto from "node:crypto";
import readline from "node:readline";

const MAX_TURNS_PER_SESSION = Number(process.env.POINTER_COPILOT_MAX_TURNS ?? 12);
let clientPromise = null;
const sessionPool = new Map();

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

async function acquireSession(model, system) {
  const key = sessionKey(model, system);
  const existing = sessionPool.get(key);
  if (existing && existing.turns < MAX_TURNS_PER_SESSION) {
    existing.turns += 1;
    return { key, entry: existing };
  }
  if (existing) {
    sessionPool.delete(key);
    if (typeof existing.session.destroy === "function") {
      await existing.session.destroy().catch(() => {});
    }
  }
  const client = await getClient();
  const session = await client.createSession({
    model,
    systemMessage: system ? { mode: "replace", content: system } : undefined,
  });
  const entry = { session, turns: 1 };
  sessionPool.set(key, entry);
  return { key, entry };
}

async function handleRequest(req) {
  const model = req.model || "gpt-4.1";
  const { key, entry } = await acquireSession(model, req.system);

  try {
    const response = await entry.session.sendAndWait({ prompt: req.prompt });
    const text =
      typeof response === "string"
        ? response
        : response?.data?.content ?? response?.content ?? "";
    return { text };
  } catch (err) {
    // Evict broken session so next request gets a clean one.
    sessionPool.delete(key);
    if (typeof entry.session.destroy === "function") {
      await entry.session.destroy().catch(() => {});
    }
    throw err;
  }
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
    const res = await handleRequest(req);
    process.stdout.write(`${JSON.stringify(res)}\n`);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    process.stdout.write(`${JSON.stringify({ error: message })}\n`);
  }
});

rl.on("close", async () => {
  for (const { session } of sessionPool.values()) {
    if (typeof session.destroy === "function") {
      await session.destroy().catch(() => {});
    }
  }
  sessionPool.clear();
  if (clientPromise) {
    const client = await clientPromise.catch(() => null);
    if (client && typeof client.stop === "function") {
      await client.stop().catch(() => {});
    }
  }
  process.exit(0);
});
