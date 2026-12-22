#!/usr/bin/env node
/**
 * How much of a suggestion's value survives the wait for the model?
 *
 * Plays someone typing real code into pointerd, over the same protocol the editors use, against a
 * stand-in model that always knows the line being typed but takes as long to answer as a real one:
 * a fixed time to the first token, then so many tokens a second. The simulated user presses Tab
 * when the right suggestion has been on screen for a moment, and types on otherwise.
 *
 * This measures pointer, not a model: what it does between a keystroke and the screen. A real model
 * is wrong part of the time, so real savings are lower. `pointer-tune bench` measures models.
 *
 * With `--stop-after 12` the user types that much of each line, then waits, and the benchmark
 * reports how long the suggestion took from there.
 *
 *   node tests/bench/typing.mjs --pointerd target/release/pointerd [--format edit_span]
 *        [--first-token 200] [--tokens-per-second 200] [--key-ms 130] [--stop-after 12] [--json]
 */

import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));

function option(name, fallback) {
  const at = process.argv.indexOf(`--${name}`);
  return at === -1 ? fallback : process.argv[at + 1];
}

const POINTERD = option("pointerd", path.join(HERE, "../../target/release/pointerd"));
const FORMAT = option("format", "edit_span");
const FIRST_TOKEN_MS = Number(option("first-token", 200));
const TOKENS_PER_SECOND = Number(option("tokens-per-second", 200));
/** 130 ms a key is about 90 words a minute. */
const KEY_MS = Number(option("key-ms", 130));
/** How long people look at a suggestion before they press Tab. */
const REACTION_MS = Number(option("reaction", 250));
/** The stand-in model says nothing until this much of a line is typed, as nobody could know. */
const HINT_CHARS = Number(option("hint-chars", 3));
const CHARS_PER_TOKEN = 3.5;
const STOP_AFTER = Number(option("stop-after", Infinity));
const GIVE_UP_MS = 6000;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** The same "random" typing rhythm on every run. */
function rhythm(seed) {
  let state = seed;
  return () => {
    state = (state * 1103515245 + 12345) % 2147483648;
    return KEY_MS * (0.6 + 0.8 * (state / 2147483648));
  };
}

// ---------------------------------------------------------------- the stand-in model

/** What the model knows, per session: `{ target }`. */
const knows = [];
const used = { requests: 0, outputTokens: 0 };

/** The line that the user is on, once enough of it is there to tell what it will be. */
function finishLine(line, cursorTag, target) {
  const typed = line.slice(0, line.indexOf(cursorTag));
  const enough = typed.trim().length >= HINT_CHARS && target.startsWith(typed);
  return enough ? target : line.replace(cursorTag, "");
}

function reply(prompt, target) {
  if (FORMAT === "edit_span") {
    const region = prompt.slice(prompt.lastIndexOf("### Editable Region"));
    const blocks = [...region.matchAll(/<\|marker_(\d+)\|>\n([\s\S]*?)(?=<\|marker_\d+\|>)/g)];
    const block = blocks.find(([, , lines]) => lines.includes("<|user_cursor|>"));
    const number = Number(block[1]);
    const before = block[2].replace("<|user_cursor|>", "");
    const lines = block[2].split("\n").map((l) => (l.includes("<|user_cursor|>") ? finishLine(l, "<|user_cursor|>", target) : l));
    if (lines.join("\n") === before) return "<|marker_1|><|marker_1|>";
    return `<|marker_${number}|>\n${lines.join("\n")}<|marker_${number + 1}|>`;
  }
  const start = "<|editable_region_start|>\n";
  const region = prompt.slice(prompt.indexOf(start) + start.length, prompt.indexOf("\n<|editable_region_end|>"));
  const lines = region
    .split("\n")
    .map((l) => (l.includes("<|user_cursor_is_here|>") ? finishLine(l, "<|user_cursor_is_here|>", target) : l));
  const rewritten = lines.join("\n");
  return rewritten === region.replace("<|user_cursor_is_here|>", "") ? "<|keep|>" : rewritten;
}

const server = http.createServer(async (req, res) => {
  let body = "";
  for await (const chunk of req) body += chunk;
  const { messages, stream } = JSON.parse(body);
  const text = reply(messages.at(-1).content, knows[Number(req.url.split("/")[1])].target);
  const tokens = Math.ceil(text.length / CHARS_PER_TOKEN);
  used.requests += 1;
  await sleep(FIRST_TOKEN_MS);
  if (!stream) {
    await sleep((tokens / TOKENS_PER_SECOND) * 1000);
    used.outputTokens += tokens;
    res.end(JSON.stringify({ choices: [{ message: { content: text }, finish_reason: "stop" }] }));
    return;
  }
  res.writeHead(200, { "Content-Type": "text/event-stream" });
  const started = Date.now();
  let sent = 0;
  while (sent < tokens && !res.destroyed) {
    const due = Math.min(tokens, 1 + Math.floor(((Date.now() - started) / 1000) * TOKENS_PER_SECOND));
    if (due > sent) {
      const piece = text.slice(Math.round(sent * CHARS_PER_TOKEN), Math.round(due * CHARS_PER_TOKEN));
      used.outputTokens += due - sent;
      sent = due;
      res.write(`data: ${JSON.stringify({ choices: [{ delta: { content: piece } }] })}\n\n`);
    }
    await sleep(2);
  }
  res.end("data: [DONE]\n\n");
});

// ---------------------------------------------------------------- the editor

class Editor {
  constructor(configPath) {
    this.daemon = spawn(POINTERD, ["--stdio", "--config", configPath], { stdio: ["pipe", "pipe", "inherit"] });
    this.nextId = 1;
    this.latest = 0;
    this.shown = null;
    readline.createInterface({ input: this.daemon.stdout }).on("line", (line) => {
      const message = JSON.parse(line);
      if (message.id !== this.latest || message.result?.action?.kind !== "edit") return;
      this.shown = { ...message.result, at: performance.now() };
    });
  }

  send(method, params, id) {
    this.daemon.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
  }

  /** What VS Code sends for one keystroke. */
  changed(uri, text, version, cursor) {
    this.send("pointer/didChange", { uri, text, version, cursor });
    this.send("$/cancelRequest", { id: this.latest });
    this.latest = this.nextId++;
    this.shown = null;
    this.send("pointer/predict", { uri, position: cursor, trigger: "automatic" }, this.latest);
  }

  stop() {
    this.daemon.kill();
  }
}

/** The cursor's line after the suggestion, or null when it changes anything else. */
function lineAfter(edits, line, lineNumber) {
  if (edits.length !== 1) return null;
  const [{ range, new_text }] = edits;
  if (range.start.line !== lineNumber || range.end.line !== lineNumber) return null;
  return line.slice(0, range.start.column) + new_text + line.slice(range.end.column);
}

async function typeSession(editor, session, index, total) {
  const nextDelay = rhythm(index + 1);
  const [head, tail] = session.file.split("$HERE$");
  const above = head.split("\n");
  above.pop();
  let version = 1;
  const uri = session.path;
  const text = (line) => [...above, line].join("\n") + tail;
  editor.send("pointer/didOpen", { uri, language_id: session.language, text: text(""), version });

  for (const target of session.type) {
    knows[index].target = target;
    // Editors put the indentation in by themselves.
    let line = target.slice(0, target.length - target.trimStart().length);
    const lineNumber = above.length;
    const started = performance.now();
    let helped = false;
    const update = () => {
      version += 1;
      editor.changed(uri, text(line), version, { line: lineNumber, column: line.length });
    };
    update();
    while (line !== target) {
      const typed = line.trim().length;
      const stops = typed === STOP_AFTER && target.trim().length > STOP_AFTER + 4;
      const stopped = performance.now();
      const wake = stopped + (stops ? GIVE_UP_MS : nextDelay());
      while (performance.now() < wake || editor.shown) {
        const { shown } = editor;
        if (shown && !shown.counted) {
          shown.counted = true;
          shown.right = lineAfter(shown.action.edits, line, lineNumber) === target;
          total.shown += 1;
          total.wrong += shown.right ? 0 : 1;
          if (shown.right && !helped) {
            helped = true;
            total.waits.push(shown.at - started);
          }
        }
        // Someone about to press Tab holds back the next key for that long, and no longer.
        if (shown?.right && performance.now() - shown.at >= REACTION_MS) break;
        if (performance.now() >= wake && !(shown?.right && performance.now() - shown.at > 0)) break;
        await sleep(2);
      }
      if (stops) total.stops.push(editor.shown?.right ? Math.max(0, editor.shown.at - stopped) : GIVE_UP_MS);
      if (editor.shown?.right) {
        total.accepted += 1;
        total.saved += target.length - line.length;
        editor.send("pointer/feedback", { id: editor.shown.id, outcome: "accepted" });
        line = target;
      } else {
        line = target.slice(0, line.length + 1);
        total.keys += 1;
      }
      update();
    }
    // Nobody can guess a line that is a bracket or two.
    if (target.trim().length > HINT_CHARS) {
      total.lines += 1;
      total.helped += helped ? 1 : 0;
    }
    total.characters += target.trim().length;
    total.elapsed += performance.now() - started;
    above.push(target);
  }
}

const median = (values) => values.sort((a, b) => a - b)[Math.floor(values.length / 2)] ?? null;

await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const sessions = JSON.parse(fs.readFileSync(path.join(HERE, "sessions.json"), "utf8"));
const total = {
  lines: 0, helped: 0, characters: 0, keys: 0, saved: 0, shown: 0, wrong: 0, accepted: 0, elapsed: 0, waits: [], stops: [],
};
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pointer-bench-"));
await Promise.all(
  sessions.map(async (session, index) => {
    knows[index] = { target: "" };
    const backend = {
      type: "open_ai_compat",
      name: "stand-in",
      base_url: `http://127.0.0.1:${server.address().port}/${index}/v1`,
      model: "stand-in",
      prompt_format: FORMAT,
      speculative_edits: false,
      streaming: true,
    };
    const configPath = path.join(dir, `${index}.json`);
    fs.writeFileSync(configPath, JSON.stringify({ active_backend: "stand-in", backends: [backend] }));
    const editor = new Editor(configPath);
    await typeSession(editor, session, index, total);
    editor.stop();
  })
);
server.close();
fs.rmSync(dir, { recursive: true });

const result = {
  format: FORMAT,
  first_token_ms: FIRST_TOKEN_MS,
  tokens_per_second: TOKENS_PER_SECOND,
  key_ms: KEY_MS,
  lines: total.lines,
  lines_with_the_right_suggestion_in_time: total.helped / total.lines,
  characters_not_typed: total.saved / total.characters,
  median_ms_from_new_line_to_right_suggestion: total.waits.length ? Math.round(median(total.waits)) : null,
  median_ms_from_stopping_to_right_suggestion: total.stops.length ? Math.round(median(total.stops)) : null,
  wrong_suggestions_shown: total.wrong,
  requests_per_line: Number((used.requests / total.lines).toFixed(1)),
  output_tokens_per_line: Math.round(used.outputTokens / total.lines),
  seconds: Number((total.elapsed / 1000).toFixed(1)),
};
if (process.argv.includes("--json")) {
  console.log(JSON.stringify(result, null, 2));
} else {
  const percent = (share) => `${Math.round(share * 100)}%`;
  console.log(`${FORMAT}, first token after ${FIRST_TOKEN_MS} ms, ${TOKENS_PER_SECOND} tokens/s, a key every ${KEY_MS} ms`);
  console.log(`  right suggestion seen before the line was typed out: ${percent(result.lines_with_the_right_suggestion_in_time)} of ${total.lines} lines`);
  console.log(`  characters the user did not have to type:            ${percent(result.characters_not_typed)}`);
  const wait = result.median_ms_from_new_line_to_right_suggestion;
  console.log(`  from starting a line to the right suggestion:        ${wait === null ? "never" : `${wait} ms (median)`}`);
  const stop = result.median_ms_from_stopping_to_right_suggestion;
  if (stop !== null) console.log(`  from stopping to type to the right suggestion:       ${stop} ms (median)`);
  console.log(`  wrong suggestions shown:                             ${result.wrong_suggestions_shown}`);
  console.log(`  per line: ${result.requests_per_line} requests, ${result.output_tokens_per_line} output tokens`);
}
process.exit(0);
