#!/usr/bin/env node
/**
 * Realistic Gemini Neon Fast Subagent HTTP Server Simulator (OpenAI-compatible API).
 *
 * Exercises `OpenAiCompatBackend` over real localhost HTTP, verifying:
 * - Cursor-style Speculative Edits (`body.prediction.type === "content"`)
 * - Prefix-cache stability (longest common prefix ratio across consecutive requests)
 * - Fast low-latency EditRegion & StructuredJson next-edit predictions
 *
 * Exposes:
 *   POST /v1/chat/completions
 *   GET  /metrics  -> { requests, speculative_drafts, avg_kv_prefix_ratio, ... }
 */

import { pathToFileURL } from "node:url";
import http from "node:http";

const PORT = Number(process.env.POINTER_NEON_PORT ?? 0);
const LATENCY_MS = Number(process.env.POINTER_NEON_LATENCY_MS ?? 18);

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function commonPrefixLen(a, b) {
  const n = Math.min(a.length, b.length);
  let i = 0;
  while (i < n && a.charCodeAt(i) === b.charCodeAt(i)) i++;
  return i;
}

function extractBetween(text, startMarker, endMarker) {
  const s = text.indexOf(startMarker);
  if (s === -1) return "";
  const after = s + startMarker.length;
  const e = text.indexOf(endMarker, after);
  if (e === -1) return text.slice(after);
  return text.slice(after, e);
}

export function startGeminiNeonServer(port = PORT) {
  const metrics = {
    requests: 0,
    stream_requests: 0,
    aborted_streams: 0,
    speculative_drafts: 0,
    kv_prefix_ratios: [],
    last_prompt: null,
  };

  const server = http.createServer(async (req, res) => {
    if (req.method === "GET" && req.url === "/metrics") {
      const ratios = metrics.kv_prefix_ratios;
      const avg = ratios.length ? ratios.reduce((a, b) => a + b, 0) / ratios.length : 1.0;
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          requests: metrics.requests,
          stream_requests: metrics.stream_requests,
          aborted_streams: metrics.aborted_streams,
          speculative_drafts: metrics.speculative_drafts,
          avg_kv_prefix_ratio: Number(avg.toFixed(3)),
          samples: ratios.length,
        })
      );
      return;
    }

    if (req.method === "POST" && req.url === "/v1/chat/completions") {
      let bodyStr = "";
      for await (const chunk of req) bodyStr += chunk;
      const body = JSON.parse(bodyStr);

      metrics.requests += 1;
      if (body.stream === true) {
        metrics.stream_requests += 1;
      }
      if (body.prediction?.type === "content" && typeof body.prediction.content === "string") {
        metrics.speculative_drafts += 1;
      }

      const userPrompt = body.messages?.find((m) => m.role === "user")?.content || "";
      const sysPrompt = body.messages?.find((m) => m.role === "system")?.content || "";
      const fullPrompt = `${sysPrompt}\n${userPrompt}`;

      if (metrics.last_prompt !== null) {
        const lcp = commonPrefixLen(metrics.last_prompt, fullPrompt);
        const ratio = lcp / Math.max(1, Math.min(metrics.last_prompt.length, fullPrompt.length));
        metrics.kv_prefix_ratios.push(ratio);
      }
      metrics.last_prompt = fullPrompt;

      const isEditRegion = userPrompt.includes("### Rewrite `<|editable_region_start|>`");
      const rawEditable = extractBetween(
        userPrompt,
        "<|editable_region_start|>\n",
        "\n<|editable_region_end|>"
      );
      const cleanEditable = rawEditable.replace("<|user_cursor_is_here|>", "");

      const renameMatches = [...userPrompt.matchAll(/Renamed identifier `([^`]+)` -> `([^`]+)`/g)];
      let activeRename = null;
      for (let i = renameMatches.length - 1; i >= 0; i--) {
        if (cleanEditable.includes(renameMatches[i][1])) {
          activeRename = { oldId: renameMatches[i][1], newId: renameMatches[i][2] };
          break;
        }
      }
      let content;
      if (isEditRegion) {
        if (activeRename) {
          const escaped = activeRename.oldId.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
          content = cleanEditable.replace(new RegExp(`\\b${escaped}\\b`, "g"), activeRename.newId);
        } else if (cleanEditable.includes('label: "Save".into(),') && !cleanEditable.includes("aria_label:")) {
          content = cleanEditable.replace(
            'label: "Save".into(),',
            'label: "Save".into(),\n        aria_label: "Save Changes".into(),'
          );
        } else if (cleanEditable.includes("let total = comp") && !cleanEditable.includes("compute_total")) {
          content = cleanEditable.replace(
            "let total = comp",
            "let total = compute_total(items);"
          );
        } else if (cleanEditable.includes("pub fn greet(name: &str)")) {
          content = cleanEditable.replace(
            "pub fn greet(name: &str)",
            "pub fn greet(name: &str, loud: bool)"
          );
        } else {
          content = "<|keep|>";
        }
      } else {
        // StructuredJson mode
        if (cleanEditable.includes('label: "Cancel".into(),') && !cleanEditable.includes("aria_label:")) {
          content = JSON.stringify({
            action: "edit",
            rewritten_region: cleanEditable.replace(
              'label: "Cancel".into(),',
              'label: "Cancel".into(),\n        aria_label: "Cancel Action".into(),'
            ),
            next_jump: null,
          });
        } else if (cleanEditable.includes("let total = comp") && !cleanEditable.includes("compute_total")) {
          content = JSON.stringify({
            action: "edit",
            rewritten_region: cleanEditable.replace(
              "let total = comp",
              "let total = compute_total(items);"
            ),
            next_jump: null,
          });
        } else {
          content = JSON.stringify({ action: "keep" });
        }
      }

      if (body.stream === true) {
        res.writeHead(200, {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-cache",
          Connection: "keep-alive",
        });
        let clientClosed = false;
        req.on("close", () => {
          if (!res.writableEnded) {
            clientClosed = true;
            metrics.aborted_streams += 1;
          }
        });
        const chunks = 4;
        const step = Math.max(1, Math.ceil(content.length / chunks));
        const chunkDelay = Number(process.env.POINTER_NEON_STREAM_DELAY_MS ?? Math.max(10, LATENCY_MS));
        for (let i = 0; i < content.length; i += step) {
          if (clientClosed) {
            res.end();
            return;
          }
          const delta = content.slice(i, i + step);
          const ev = {
            id: `neon-${metrics.requests}`,
            object: "chat.completion.chunk",
            model: body.model || "gemini-neon-fast",
            choices: [{ index: 0, delta: { content: delta }, finish_reason: null }],
          };
          res.write(`data: ${JSON.stringify(ev)}\n\n`);
          if (chunkDelay > 0) await sleep(chunkDelay);
        }
        if (!clientClosed) {
          res.write("data: [DONE]\n\n");
          res.end();
        }
        return;
      }

      if (LATENCY_MS > 0) await sleep(LATENCY_MS);

      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          id: `neon-${metrics.requests}`,
          object: "chat.completion",
          model: body.model || "gemini-neon-fast",
          choices: [{ index: 0, message: { role: "assistant", content }, finish_reason: "stop" }],
        })
      );
      return;
    }

    res.writeHead(404);
    res.end("not found");
  });

  return new Promise((resolve) => {
    server.listen(port, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, port: addr.port, baseUrl: `http://127.0.0.1:${addr.port}/v1`, metrics });
    });
  });
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { port } = await startGeminiNeonServer(PORT);
  console.log(JSON.stringify({ ready: true, port }));
}
