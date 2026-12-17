#!/usr/bin/env node
/**
 * Persistent line-delimited JSON stdio bridge between Pointer (`CopilotSdkBackend`)
 * and the official `@github/copilot-sdk`.
 *
 * Protocol (one JSON object per line):
 *   stdin  -> { "model": "gpt-4.1", "system": "...", "prompt": "...", "max_tokens": 512 }
 *   stdout -> { "text": "..." } | { "error": "..." }
 *
 * Setup:
 *   cd tools/copilot-bridge && npm install
 *   # Ensure `copilot` CLI is installed and authenticated (or set GITHUB_TOKEN / COPILOT_GITHUB_TOKEN)
 */

import readline from "node:readline";

let clientPromise = null;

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

async function handleRequest(req) {
  const client = await getClient();
  const session = await client.createSession({
    model: req.model || "gpt-4.1",
    systemMessage: req.system ? { mode: "replace", content: req.system } : undefined,
  });

  try {
    const response = await session.sendAndWait({ prompt: req.prompt });
    const text =
      typeof response === "string"
        ? response
        : response?.data?.content ?? response?.content ?? "";
    return { text };
  } finally {
    if (typeof session.destroy === "function") {
      await session.destroy().catch(() => {});
    }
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
  if (clientPromise) {
    const client = await clientPromise.catch(() => null);
    if (client && typeof client.stop === "function") {
      await client.stop().catch(() => {});
    }
  }
  process.exit(0);
});
