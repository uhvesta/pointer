/** A VS Code window in a browser, with the packaged extension in it, to press keys in. */

import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, openSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";

const SETTINGS = {
  "workbench.startupEditor": "none",
  "security.workspace.trust.enabled": false,
  "telemetry.telemetryLevel": "off",
  "chat.disableAIFeatures": true,
  "files.autoSave": "off",
};
const work = mkdtempSync(path.join(os.tmpdir(), "pointer-real-editor-"));
const extensions = path.join(work, "extensions");
const codeServer = createRequire(import.meta.url).resolve("code-server/out/node/entry.js");
// It would run inside the editor that started this, and use that one's settings.
const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !/^(VSCODE_|https?_proxy$)/i.test(name)));
env.XDG_CONFIG_HOME = path.join(work, "config");
// Goals are kept there.
env.HOME = work;

export const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export function installExtension() {
  const folder = fileURLToPath(new URL("../../editors/vscode/", import.meta.url));
  const name = `pointer-${process.platform}-${process.arch}.vsix`;
  assert.ok(readdirSync(folder).includes(name), `${name} isn't there. Run \`npm run package\` in editors/vscode.`);
  const where = ["--extensions-dir", extensions, "--user-data-dir", path.join(work, "install")];
  execFileSync(process.execPath, [codeServer, ...where, "--install-extension", path.join(folder, name)], { env });
}

/**
 * A stand-in for a model. `rules` is `[[pattern, replacement, when], ..]`: it rewrites the region around
 * the cursor by the first one that matches, if the prompt holds `when`, and otherwise wants to keep it. `drafts` has what to
 * write in files that are empty, by name. `answers` are what it says in the chat, one after another.
 */
export async function startModel() {
  const model = { rules: [], drafts: {}, answers: [], prompts: [] };
  const server = http.createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk;
    const prompt = JSON.parse(body || "{}").messages?.at(-1).content ?? "";
    model.prompts.push(prompt);
    const [, marked = ""] = prompt.match(/<\|editable_region_start\|>\n([^]*)\n<\|editable_region_end\|>/) ?? [];
    const region = marked.replace("<|user_cursor_is_here|>", "");
    const rule = model.rules.find(([pattern, , when = ""]) => pattern.test(region) && prompt.includes(when));
    const draft = region.trim() ? null : model.drafts[prompt.match(/### Active File: (\S+)/)?.[1]];
    const said = prompt.includes("### The talk") ? model.answers.shift() : null;
    const content = said ?? draft ?? (rule ? region.replace(rule[0], rule[1]) : "<|keep|>");
    await pause(100);
    response.writeHead(200, { "Content-Type": "text/event-stream" });
    response.end(`data: ${JSON.stringify({ choices: [{ index: 0, delta: { content } }] })}\n\ndata: [DONE]\n\n`);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  model.config = path.join(work, "pointer.json");
  const base_url = `http://127.0.0.1:${server.address().port}/v1`;
  const backend = { type: "open_ai_compat", name: "stand-in", base_url, model: "m", prompt_format: "edit_region" };
  writeFileSync(model.config, JSON.stringify({ active_backend: "stand-in", backends: [backend] }));
  model.stop = () => server.close();
  return model;
}

const browser = await chromium.launch(
  process.env.POINTER_CHROME ? { executablePath: process.env.POINTER_CHROME, args: ["--no-sandbox"] } : { channel: "chrome" }
);

export async function openWindow({ files, settings = {} }) {
  const folder = mkdtempSync(path.join(work, "project-"));
  for (const [name, text] of Object.entries(files)) {
    mkdirSync(path.dirname(path.join(folder, name)), { recursive: true });
    writeFileSync(path.join(folder, name), text);
  }
  const data = mkdtempSync(path.join(work, "data-"));
  // Paths of programs are settings of the machine, which can't be set for a user or a project.
  for (const scope of ["User", "Machine"]) {
    mkdirSync(path.join(data, scope));
    writeFileSync(path.join(data, scope, "settings.json"), JSON.stringify({ ...SETTINGS, ...settings }));
  }
  const args = ["--auth", "none", "--bind-addr", "127.0.0.1:0", "--disable-telemetry", "--disable-update-check"];
  const log = path.join(data, "log.txt");
  const server = spawn(
    process.execPath,
    [codeServer, ...args, "--user-data-dir", data, "--extensions-dir", extensions, folder],
    { env, stdio: ["ignore", openSync(log, "w"), "inherit"] }
  );
  const address = await until(() => readFileSync(log, "utf8").match(/http:\/\/127\.0\.0\.1:\d+/)?.[0], "code-server to start");
  const page = await browser.newPage({ viewport: { width: 1200, height: 700 } });
  await page.goto(`${address}/?folder=${folder}`);
  await page.waitForSelector(".monaco-workbench .statusbar", { timeout: 60_000 });

  const texts = (selector) => page.$$eval(selector, (found) => found.map((e) => e.textContent.replaceAll("\u00a0", " ")));
  const editor = {
    page,
    folder,
    tabs: () => texts(".tab"),
    press: (key) => page.keyboard.press(key),
    type: (text, delay = 60) => page.keyboard.type(text, { delay }),
    ghost: async () => (await texts(".ghost-text-decoration, .ghost-text")).join(""),
    status: async () => (await texts(".statusbar-item")).find((text) => /Pointer|Tab ->/.test(text)) ?? "",
    choices: () => texts(".quick-input-widget .monaco-list-row"),
    messages: () => texts(".notification-list-item-message"),
    /** The lines as they are drawn, with what Pointer draws in between. */
    lines: () =>
      page.$$eval(".editor-instance .view-lines .view-line", (found) =>
        found
          .sort((a, b) => parseInt(a.style.top) - parseInt(b.style.top))
          .map((line) => {
            const drawn = (e) => {
              const after = e.nodeType === 1 ? getComputedStyle(e, "::after").content : "none";
              const inside = e.childNodes.length ? [...e.childNodes].map(drawn).join("") : e.textContent;
              return inside + (/^"/.test(after) ? JSON.parse(after) : "");
            };
            return drawn(line).replaceAll("\u00a0", " ").replaceAll("\u200c", "").replaceAll("\u200d", "");
          })
      ),
    async open(name) {
      await until(async () => {
        await page.keyboard.press("Control+P");
        await page.keyboard.type(name);
        await pause(500);
        const isListed = (await editor.choices()).some((choice) => choice.includes(name));
        await page.keyboard.press(isListed ? "Enter" : "Escape");
        return isListed;
      }, `${name} to be listed`);
      await until(async () => (await texts(".tab.active")).some((tab) => tab.includes(name)), `${name} to open`);
      await page.waitForSelector(".editor-instance .view-line");
    },
    async goTo(line, column) {
      await page.keyboard.press("Control+G");
      await page.keyboard.type(`${line}:${column}`);
      await page.keyboard.press("Enter");
      await pause(200);
    },
    async close() {
      await page.close();
      server.kill();
    },
  };
  windows.push(editor);
  return editor;
}

const windows = [];

/** Wait for `condition` to hold, and return what it returned. */
export async function until(condition, what) {
  const giveUpAt = Date.now() + 30_000;
  for (;;) {
    const result = await condition();
    if (result) return result;
    if (Date.now() > giveUpAt) throw new Error(`waited 30 s for ${what}`);
    await pause(100);
  }
}

/** Pictures of what is on screen, for finding out what went wrong. */
export async function takePictures(folder) {
  mkdirSync(folder, { recursive: true });
  for (const [i, { page }] of windows.entries()) {
    if (!page.isClosed()) await page.screenshot({ path: path.join(folder, `window-${i + 1}.png`) });
  }
}

export async function stop() {
  for (const window of windows) await window.close();
  await browser.close();
  rmSync(work, { recursive: true, force: true, maxRetries: 5 });
}
