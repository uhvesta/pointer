import assert from "node:assert/strict";
import { chmodSync, mkdirSync, mkdtempSync } from "node:fs";
import { register } from "node:module";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { createPointerExtension } from "../src/extension.mjs";
import { inWholeWords } from "../src/text.mjs";
import { createHost } from "./host.mjs";

const daemon = fileURLToPath(new URL("fake_pointerd.mjs", import.meta.url));
chmodSync(daemon, 0o755);

const ROOT = mkdtempSync(path.join(tmpdir(), "pointer-vscode-"));
const cleanups = [];
afterEach(async () => {
  for (const stop of cleanups.splice(0)) await stop();
});

async function waitFor(condition) {
  for (let i = 0; i < 200 && !(await condition()); i++) await new Promise((resolve) => setTimeout(resolve, 10));
  assert.ok(await condition());
}

const at = (line, column) => ({ line, column });
const edit = (start, end, new_text) => ({ range: { start, end }, new_text });
const editAction = (uri, edits, next_jump) => ({ kind: "edit", uri, edits, next_jump });

/** What VS Code keeps for an extension: here for one window. */
const keep = () => {
  const kept = new Map();
  const set = async (key, value) => void kept.set(key, value);
  return { kept, get: (key) => kept.get(key), store: set, update: set };
};

async function start({ files, actions = [], settings = {}, press = [], secrets = keep(), globalState = keep(), folders }) {
  const host = createHost({ root: ROOT, folders, settings: { daemonPath: daemon, ...settings } });
  host.pressNext(...press);
  for (const [name, text] of Object.entries(files)) host.addDocument(name, "rust", text);
  process.env.FAKE_PREDICTIONS = JSON.stringify(actions);
  const extension = createPointerExtension(host.vscode);
  const handle = await extension.activate({ subscriptions: [], secrets, globalState });
  cleanups.push(() => extension.deactivate());
  const messages = async (method) =>
    (await handle.client.request("test/messages")).filter((m) => m.method === method).map((m) => m.params);
  return { host, handle, messages };
}

test("the file VS Code loads exports activate and deactivate", async () => {
  const stub = "export default {}";
  register(
    `data:text/javascript,${encodeURIComponent(`
      export const resolve = (s, c, next) => s === "vscode"
        ? { url: "data:text/javascript,${stub}", shortCircuit: true } : next(s, c);`)}`
  );
  const { default: manifest } = await import("../package.json", { with: { type: "json" } });
  const entry = await import(new URL(manifest.main, new URL("../", import.meta.url)));
  assert.equal(typeof entry.activate, "function");
  assert.equal(typeof entry.deactivate, "function");
});

test("typing is an automatic request and the shortcut is an explicit one", async () => {
  const { host, messages } = await start({ files: { "a.rs": "let x = \n" } });
  await host.open("a.rs");
  host.moveTo(0, 8);
  await host.type("c");
  await host.vscode.commands.executeCommand("pointer.trigger");
  const triggers = (await messages("pointer/predict")).map((p) => p.trigger);
  assert.deepEqual(triggers, ["automatic", "explicit"]);
});

test("asking gets an answer even when there is no suggestion", async () => {
  const files = { "a.rs": "x\n", ".env": "KEY=1\n" };
  const { host } = await start({ files, settings: { disabledFiles: [".env*"] } });
  const ask = async (name) => {
    await host.open(name);
    await host.vscode.commands.executeCommand("pointer.trigger");
    return host.said.at(-1);
  };
  assert.match(await ask("a.rs"), /no suggestion here/);
  assert.match(await ask(".env"), /never sent to a model/);
  await host.vscode.commands.executeCommand("pointer.toggle");
  assert.match(await ask("a.rs"), /suggestions are off/);
});

test("the language server says what names are, and its answer goes to the daemon", async () => {
  process.env.FAKE_UNRESOLVED = JSON.stringify([
    { name: "user", position: at(0, 4), is_call: false },
    { name: "load", position: at(0, 11), is_call: true },
    { name: "odd", position: at(0, 18), is_call: false },
  ]);
  const { host, messages } = await start({ files: { "a.ts": "let user = load(odd)\n" } });
  delete process.env.FAKE_UNRESOLVED;
  const place = (name, line) => {
    const start = { line, character: 0 };
    return { uri: host.vscode.Uri.file(`/lib/${name}`), range: { start, end: start } };
  };
  const { uri, range } = place("load.ts", 7);
  const link = { targetUri: uri, targetRange: place("", 5).range, targetSelectionRange: range };
  host.answers.set("user", { type: [place("user.d.ts", 3)], definition: [place("wrong.ts", 0)] });
  host.answers.set("load", { type: [place("wrong.ts", 0)], definition: [link] });
  await host.open("a.ts");
  host.moveTo(0, 5);
  await new Promise((resolve) => setTimeout(resolve, 300));
  assert.deepEqual(await messages("pointer/didResolve"), [
    { uri: "a.ts", name: "user", path: "/lib/user.d.ts", line: 3 },
    { uri: "a.ts", name: "load", path: "/lib/load.ts", line: 7 },
  ]);
});

test("files are named relative to the workspace, and columns count characters", async () => {
  const { host, messages } = await start({ files: { "src/a.rs": 'let s = "😀"\n' } });
  await host.open("src/a.rs");
  host.moveTo(0, 12);
  await host.type(";");
  const [request] = await messages("pointer/predict");
  assert.equal(request.uri, "src/a.rs");
  assert.deepEqual(request.position, at(0, 12));
});

test("diff views, output panes and secret files are never sent", async () => {
  const { host, messages } = await start({
    files: { "a.rs": "real\n", ".env.local": "TOKEN=1\n" },
    settings: { disabledFiles: [".env*"] },
  });
  for (const scheme of ["git", "output", "vscode-chat-code-block"]) {
    host.events.open.fire(host.addDocument("a.rs", "rust", "old revision\n", scheme));
  }
  const opened = await messages("pointer/didOpen");
  assert.deepEqual(opened.map((d) => [d.uri, d.text]), [["a.rs", "real\n"]]);
});

test("Tab accepts ghost text and the hunks shown with it, then offers the next jump", async () => {
  const { host } = await start({
    files: { "a.rs": "let total = comp\nkeep\nold\n" },
    actions: [
      editAction("a.rs", [edit(at(0, 17), at(0, 17), "ute(\n  x)"), edit(at(2, 0), at(2, 3), "new")]),
      { kind: "jump", target: { uri: "b.rs", position: at(4, 0), reason: "caller" } },
    ],
  });
  await host.open("a.rs");
  host.moveTo(0, 16);
  await host.type("p");
  assert.equal(host.ghost(), "ute(\n  x)");
  assert.deepEqual(host.editor().labels(), ["new"]);
  await host.tab();
  assert.equal(host.editor().document.text, "let total = comppute(\n  x)\nkeep\nnew\n");
  assert.match(host.editor().labels()[0], /Tab -> b\.rs:5 \(caller\)/);
});

test("an edit VS Code cannot draw as ghost text is labelled before Tab applies it", async () => {
  const { host } = await start({
    files: { "a.rs": "fn f(id: u32) {\n    get(user_id)\n}\n" },
    actions: [editAction("a.rs", [edit(at(1, 8), at(1, 15), "id")])],
  });
  await host.open("a.rs");
  host.moveTo(0, 8);
  await host.type(" ");
  assert.equal(host.ghost(), null);
  assert.deepEqual(host.editor().labels(), ["id"]);
  await host.tab();
  assert.match(host.editor().document.text, /get\(id\)/);
});

test("a change within a line is drawn in place and in whole words", () => {
  const change = (from, to, newText) => ({ range: { start: { line: 0, character: from }, end: { line: 0, character: to } }, newText });
  const drawn = (line, ...edits) => inWholeWords(line, edits).map(({ from, to, newText }) => [line.slice(from, to), newText]);
  assert.deepEqual(drawn("get(userId)", change(4, 8, "account")), [["userId", "accountId"]]);
  assert.deepEqual(drawn("a = oldName", change(4, 5, "n"), change(6, 7, "w")), [["oldName", "nlwName"]]);
  assert.deepEqual(drawn("f(a, b)", change(2, 3, "x"), change(5, 6, "y")), [["a", "x"], ["b", "y"]]);
  assert.deepEqual(drawn("f(a)", change(3, 3, ", b")), [["", ", b"]]);
  assert.deepEqual(drawn("load(a)", change(4, 4, "All")), [["load", "loadAll"]]);
  assert.deepEqual(drawn("x + y", change(1, 3, "")), [[" +", ""]]);
});

test("errors that arrive after the last key show where to go next", async () => {
  const jump = { kind: "jump", target: { uri: "b.rs", position: at(3, 0), reason: "error: missing field" } };
  const { host, messages } = await start({
    files: { "a.rs": "a: u8,\n", "b.rs": "A {}\n" },
    actions: [{ kind: "keep" }, jump],
  });
  await host.open("a.rs");
  host.moveTo(0, 6);
  await host.type(" ");
  assert.deepEqual(host.editor().labels(), []);
  host.setDiagnostics("b.rs", [{ from: [0, 0], to: [0, 1], severity: 0, message: "missing field" }]);
  await waitFor(() => host.editor().labels().length > 0);
  assert.match(host.editor().labels()[0], /Tab -> b\.rs:4 \(error: missing field\)/);
  assert.deepEqual((await messages("pointer/predict")).map((p) => p.trigger), ["automatic", "diagnostics"]);
});

test("a jump goes when its error does", async () => {
  const jump = { kind: "jump", target: { uri: "b.rs", position: at(3, 0), reason: "error: missing field" } };
  const { host } = await start({ files: { "a.rs": "a\n", "b.rs": "A {}\n" }, actions: [jump, { kind: "keep" }] });
  await host.open("a.rs");
  await host.type(" ");
  assert.equal(host.editor().labels().length, 1);
  host.setDiagnostics("b.rs", []);
  await waitFor(() => host.editor().labels().length === 0);
  assert.equal(await host.tab(), "typed a tab");
});

test("saving by hand brings back what tidying the code took off the screen", async () => {
  const jump = { kind: "jump", target: { uri: "b.go", position: at(0, 0), reason: "write `Load` for a.go", is_new: true } };
  const { host, messages } = await start({ files: { "a.go": "a\n" }, actions: [jump, jump] });
  await host.open("a.go");
  await host.type(" ");
  host.save("tidy\n", 2 /* AfterDelay */);
  assert.deepEqual(host.editor().labels(), []);
  host.save("tidier\n");
  await waitFor(() => host.editor().labels().length > 0);
  assert.deepEqual((await messages("pointer/didSave")).map((p) => p.by_hand), [false, true]);
  assert.deepEqual((await messages("pointer/predict")).map((p) => p.trigger), ["automatic", "diagnostics"]);
});

test("a quick second Tab waits for the next step instead of typing a tab", async () => {
  const next = { uri: "b.rs", position: at(1, 0), reason: null };
  const { host } = await start({
    files: { "a.rs": "one\ntwo\n", "b.rs": "x\ny\n" },
    actions: [editAction("a.rs", [edit(at(1, 0), at(1, 3), "2")], next), { kind: "jump", target: next }],
  });
  await host.open("a.rs");
  host.moveTo(0, 3);
  await host.type(" ");
  const first = host.tab();
  await waitFor(() => host.editor().document.text === "one \n2\n");
  assert.notEqual(await host.tab(), "typed a tab");
  await first;
  assert.match(host.editor().document.uri.fsPath, /b\.rs$/);
});

test("the lines below the one that Tab finished come with the next Tab, however quick that is", async () => {
  const { host } = await start({
    files: { "a.py": "tot\n" },
    actions: [
      { ...editAction("a.py", [edit(at(0, 4), at(0, 4), "l = 1")]), has_more: true },
      editAction("a.py", [edit(at(0, 9), at(0, 9), "\nprint(total)")]),
    ],
  });
  await host.open("a.py");
  host.moveTo(0, 3);
  await host.type("a");
  assert.equal(host.ghost(), "l = 1");
  const first = host.tab();
  await waitFor(() => host.editor().document.text === "total = 1\n");
  assert.notEqual(await host.tab(), "typed a tab");
  await first;
  await waitFor(() => host.editor().document.text === "total = 1\nprint(total)\n");
});

test("asking for what is missing shows the code itself where the cursor is at the place for it", async () => {
  const draft = editAction("main.go", [edit(at(0, 13), at(0, 13), "\n\nfunc run() {}")]);
  const { host, messages } = await start({ files: { "main.go": "func main() {\n" }, actions: [draft] });
  await host.open("main.go");
  host.moveTo(0, 13);
  await host.vscode.commands.executeCommand("pointer.nextMissing");
  assert.equal((await messages("pointer/predict")).at(-1).trigger, "missing");
  await waitFor(() => host.ghost() === "\n\nfunc run() {}");
});

test("after a jump, new lines are shown where they go", async () => {
  const { host } = await start({
    files: { "a.rs": "x\n", "b.rs": "fn b() {\n    one();\n}\n" },
    actions: [
      { kind: "jump", target: { uri: "b.rs", position: at(0, 3), reason: null } },
      editAction("b.rs", [edit(at(1, 10), at(1, 10), "\n    two();")]),
    ],
  });
  await host.open("a.rs");
  await host.type("y");
  await host.tab();
  assert.equal(host.ghost(), "\n    two();");
  assert.equal(host.editor().selection.active.line, 1);
  await host.tab();
  assert.equal(host.editor().document.text, "fn b() {\n    one();\n    two();\n}\n");
});

test("an edit off screen takes one Tab to reach and a second to apply", async () => {
  const far = `${"line\n".repeat(80)}old\n`;
  const { host } = await start({
    files: { "a.rs": far },
    actions: [editAction("a.rs", [edit(at(80, 0), at(80, 3), "new")])],
  });
  await host.open("a.rs");
  await host.type("x");
  assert.ok(host.editor().labels().includes("  ⇥ Tab to edit line 81"));
  await host.tab();
  assert.equal(host.editor().selection.active.line, 80);
  assert.match(host.editor().document.text, /old\n$/);
  await host.tab();
  assert.match(host.editor().document.text, /new\n$/);
});

test("Tab is an ordinary tab once the suggestion is out of date", async () => {
  const { host } = await start({
    files: { "a.rs": "a\nold\n" },
    actions: [editAction("a.rs", [edit(at(1, 0), at(1, 3), "new")])],
  });
  await host.open("a.rs");
  host.moveTo(0, 1);
  await host.type("b");
  assert.equal(host.contextKeys.get("pointer.hasJumpOrMultiEdit"), true);
  host.change(host.editor().document, "a\nb\nold\n");
  assert.equal(await host.tab(), "typed a tab");
  assert.equal(host.editor().document.text, "a\nb\nold\n");
});

test("a jump opens a file that is relative to the workspace", async () => {
  const { host } = await start({
    files: { "a.rs": "a\n", "src/b.rs": "one\ntwo\n" },
    actions: [{ kind: "jump", target: { uri: "src/b.rs", position: at(1, 1) } }],
  });
  await host.open("a.rs");
  await host.type("x");
  await host.tab();
  assert.equal(host.editor().document.uri.fsPath, `${ROOT}/src/b.rs`);
  assert.equal(host.editor().selection.active.line, 1);
});

test("Tab makes a new file, which goes away again when nothing is written in it", async () => {
  const jump = { kind: "jump", target: { uri: "store/sql/sql.go", position: at(0, 0), reason: "write `Open` for main.go", is_new: true } };
  const draft = editAction("store/sql/sql.go", [edit(at(0, 0), at(0, 0), "package sql\n")]);
  const { host, handle, messages } = await start({ files: { "main.go": "sql.Open()\n" }, actions: [jump, draft, jump, draft] });
  await host.open("main.go");
  await host.type("x");
  assert.match(host.editor().labels().join(), /Tab -> new file store\/sql\/sql\.go \(write `Open` for main\.go\)/);
  assert.match(handle.getStatusBarText(), /new file store\/sql\/sql\.go/);
  assert.deepEqual(host.names(), ["main.go"]);
  await host.tab();
  assert.equal(host.editor().document.uri.fsPath, `${ROOT}/store/sql/sql.go`);
  await waitFor(() => host.ghost() === "package sql\n");
  await host.closeTab("store/sql/sql.go");
  assert.deepEqual(host.names(), ["main.go"]);
  assert.equal((await messages("pointer/didClose")).at(-1).uri, "store/sql/sql.go");

  await host.open("main.go");
  await host.vscode.commands.executeCommand("pointer.nextMissing");
  assert.equal((await messages("pointer/predict")).at(-2).trigger, "missing");
  await waitFor(() => host.ghost() === "package sql\n");
  await host.tab();
  await host.closeTab("store/sql/sql.go");
  assert.deepEqual(host.names(), ["main.go", "store/sql/sql.go"]);
});

test("escape reports a rejection and typing past a suggestion reports it ignored", async () => {
  const action = editAction("a.rs", [edit(at(1, 0), at(1, 3), "new")]);
  const { host, messages } = await start({ files: { "a.rs": "a\nold\n" }, actions: [action, action] });
  await host.open("a.rs");
  await host.type("x");
  await host.type("y");
  await host.vscode.commands.executeCommand("pointer.dismiss");
  assert.deepEqual(await messages("pointer/feedback"), [
    { id: "p1", outcome: "ignored" },
    { id: "p2", outcome: "rejected" },
  ]);
});

test("escape turns down ghost text too, and takes it off screen", async () => {
  const action = editAction("a.rs", [edit(at(0, 1), at(0, 1), "yz")]);
  const { host, messages } = await start({ files: { "a.rs": "" }, actions: [action] });
  await host.open("a.rs");
  await host.type("x");
  assert.equal(host.ghost(), "yz");
  const { default: manifest } = await import("../package.json", { with: { type: "json" } });
  const escape = manifest.contributes.keybindings.find((k) => k.key === "escape");
  assert.match(escape.when, /inlineSuggestionVisible/);
  await host.vscode.commands.executeCommand(escape.command);
  assert.equal(host.ghost(), null);
  assert.deepEqual(await messages("pointer/feedback"), [{ id: "p1", outcome: "rejected" }]);
});

test("part of a suggestion is not put into text that has changed since", async () => {
  process.env.FAKE_PARTS = JSON.stringify([edit(at(0, 1), at(0, 1), "y")]);
  const action = editAction("a.rs", [edit(at(0, 1), at(0, 1), "yz")]);
  const { host } = await start({ files: { "a.rs": "" }, actions: [action, action] });
  const document = (await host.open("a.rs")).document;
  await host.type("x");
  const accepting = host.vscode.commands.executeCommand("pointer.acceptWord");
  host.change(document, "x!");
  await accepting;
  assert.equal(document.text, "x!");
  await host.vscode.commands.executeCommand("pointer.acceptWord");
  assert.equal(document.text, "x!");
});

test("a project's own settings are used only after the user has seen what they do", async () => {
  process.env.FAKE_UNTRUSTED = JSON.stringify({ path: "/p/.pointer.json", effects: ["run evil.sh"] });
  cleanups.push(() => delete process.env.FAKE_UNTRUSTED);
  const presses = [[], ["See What They Do"], ["See What They Do", "Use Them"]];
  for (const [i, press] of presses.entries()) {
    const { host, handle, messages } = await start({ files: {}, press });
    const agreed = await messages("pointer/trustConfig");
    assert.equal(agreed.length, i === 2 ? 1 : 0);
    assert.equal(host.warnings.some((text) => text.includes("run evil.sh")), i > 0);
    assert.match(handle.getStatusBarText(), i === 2 ? /project/ : /fake/);
  }
});

test("choosing a model asks for its key, keeps it out of the settings, and shows that it works", async () => {
  const secrets = keep();
  const { host, handle } = await start({ files: {}, secrets });
  host.pickLabels("Claude Haiku", "Claude Haiku");
  host.typeNext("bad", "good");
  host.pressNext("Change Key");
  await host.vscode.commands.executeCommand("pointer.setUp");
  await waitFor(() => host.informed.length > 0);
  assert.match(host.warnings.join(), /refused the API key/);
  assert.match(host.informed[0], /Claude Haiku 5.5 works and answered in 321 ms/);
  assert.match(handle.getStatusBarText(), /Claude Haiku 5.5/);
  assert.equal(secrets.kept.get("pointer.ANTHROPIC_API_KEY"), "good");
  assert.deepEqual(host.settings.backend, "claude-haiku");
  assert.ok(!JSON.stringify(host.settings).includes("good"));
});

test("every model that a provider has can be chosen, for the suggestions and for the chat", async () => {
  const model = (backend, label, can_chat = true) => ({ backend, label, can_chat });
  const copilot = [model("copilot-sdk", "GPT-6 Luna"), model("copilot/mai", "MAI Code"), model("copilot/fim", "Filler", false)];
  process.env.FAKE_PROVIDERS = JSON.stringify([
    { prefix: "copilot", label: "GitHub Copilot", models: copilot },
    { prefix: "openai", label: "OpenAI", models: [], problem: "refused the key" },
  ]);
  cleanups.push(() => delete process.env.FAKE_PROVIDERS);
  const secrets = keep();
  await secrets.store("pointer.ANTHROPIC_API_KEY", "good");
  const { host, handle, messages } = await start({ files: {}, secrets });
  host.pickLabels("MAI Code");
  await host.vscode.commands.executeCommand("pointer.setUp");
  assert.deepEqual(host.listed(), [
    "Zeta 2.1 on this computer", "Claude Haiku 5.5", "mine",
    "GitHub Copilot", "GPT-6 Luna", "MAI Code", "Filler",
    "OpenAI", "$(warning) Not available",
  ]);
  assert.equal(host.settings.backend, "copilot/mai");
  assert.equal((await messages("pointer/initialize")).at(-1).backend, "copilot/mai");
  assert.match(handle.getStatusBarText(), /MAI Code \(Copilot\)/);

  host.pickLabels("GPT-6 Luna");
  await host.vscode.commands.executeCommand("pointer.chat");
  host.panels[0].say({ type: "model" });
  await waitFor(() => host.settings.chatBackend);
  assert.ok(!host.listed().includes("Filler"));
  assert.deepEqual([host.settings.chatBackend, host.settings.backend], ["copilot-sdk", "copilot/mai"]);
});

test("without a model it offers to choose one, once", async () => {
  process.env.FAKE_NOT_READY = "yes";
  cleanups.push(() => delete process.env.FAKE_NOT_READY);
  const globalState = keep();
  for (const times of [1, 0]) {
    const { host, handle } = await start({ files: {}, globalState });
    await waitFor(() => /choose a model/.test(handle.getStatusBarText()));
    assert.equal(host.informed.length, times);
  }
});

test("the menu turns suggestions off for one language", async () => {
  const { host, handle, messages } = await start({ files: { "a.rs": "" }, settings: { disabledLanguages: [] } });
  await host.open("a.rs");
  host.pickLabels("Turn off for rust");
  await host.vscode.commands.executeCommand("pointer.menu");
  assert.deepEqual(host.settings.disabledLanguages, ["rust"]);
  assert.match(handle.getStatusBarText(), /circle-slash/);
  await host.type("x");
  assert.deepEqual(await messages("pointer/predict"), []);
});

test("the goal is asked for in one line, shown, and gets an empty file written", async () => {
  const draft = editAction("main.go", [edit(at(0, 0), at(0, 0), "package main\n")]);
  const { host, messages } = await start({ files: { "main.go": "", "a.rs": "x\n" }, actions: [draft, draft] });
  const setGoal = (text) => {
    host.typeNext(text);
    return host.vscode.commands.executeCommand("pointer.setGoal");
  };
  const asked = async () => (await messages("pointer/predict")).map((p) => p.uri);
  await host.open("main.go");
  assert.deepEqual(await asked(), []);
  await setGoal("a todo server in Go");
  assert.equal(host.ghost(), "package main\n");
  assert.deepEqual(await asked(), ["main.go"]);

  // A file with something in it is left alone, and an empty one is written when they get to it.
  await host.open("a.rs");
  await host.open("main.go");
  await waitFor(() => host.ghost());
  assert.deepEqual(await asked(), ["main.go", "main.go"]);

  // Changing nothing, or thinking better of it, sets nothing.
  await setGoal("a todo server in Go");
  await setGoal(undefined);
  assert.deepEqual(await messages("pointer/setGoal"), [{ text: "a todo server in Go" }]);
  await setGoal("");
  await host.open("a.rs");
  await host.open("main.go");
  assert.equal((await asked()).length, 2);
});

test("an empty file says that it is being written", async () => {
  process.env.FAKE_DELAY = "600";
  cleanups.push(() => delete process.env.FAKE_DELAY);
  const actions = [editAction("main.go", [edit(at(0, 0), at(0, 0), "package main\n")])];
  const { host } = await start({ files: { "main.go": "" }, actions });
  await host.open("main.go");
  host.typeNext("a todo server in Go");
  const drafted = host.vscode.commands.executeCommand("pointer.setGoal");
  await waitFor(() => host.editor().labels().includes("  Pointer is writing main.go…"));
  await drafted;
  assert.equal(host.ghost(), "package main\n");
  assert.deepEqual(host.editor().labels(), []);
});

test("a longer goal is edited as text", async () => {
  process.env.FAKE_GOAL = JSON.stringify({ text: "A todo server.\nSQLite in dev.", days: 1 });
  cleanups.push(() => delete process.env.FAKE_GOAL);
  const { host, messages } = await start({ files: {} });
  const sheet = host.addDocument("/Goal.md", "markdown", "", "pointer-goal");
  await host.vscode.commands.executeCommand("pointer.setGoal");
  assert.equal(host.editor().document, sheet);
  assert.equal(String(await host.fileSystem().readFile()), "A todo server.\nSQLite in dev.");
  await host.fileSystem().writeFile(sheet.uri, Buffer.from("A todo page."));
  assert.deepEqual(await messages("pointer/setGoal"), [{ text: "A todo page." }]);
});

test("a goal from the chat counts only once the user says so", async () => {
  const { host, messages } = await start({ files: { "main.go": "" } });
  await host.open("main.go");
  await host.vscode.commands.executeCommand("pointer.chat");
  const [panel] = host.panels;
  const last = async (type) => {
    await waitFor(() => panel.posted.at(-1)?.type === type);
    return panel.posted.pop();
  };
  panel.say({ type: "ready" });
  assert.deepEqual(await last("draw"), { type: "draw", talk: [], goal: "", inUse: "", model: "fake" });
  panel.say({ type: "say", text: "a todo server", goal: "" });
  assert.equal((await last("answer")).goal, "- a todo server");
  // What they change by hand goes along.
  panel.say({ type: "say", text: "SQLite", goal: "A todo server, by hand." });
  assert.equal((await last("answer")).goal, "A todo server, by hand.\n- SQLite");
  panel.say({ type: "say", text: "fail", goal: "A todo server." });
  assert.deepEqual(await last("failed"), { type: "failed", text: "fail", problem: "The model's provider refused the API key." });
  assert.deepEqual(await messages("pointer/setGoal"), []);
  panel.say({ type: "use", goal: "A todo server." });
  assert.equal((await last("inUse")).goal, "A todo server.");
  await waitFor(async () => (await messages("pointer/predict")).length === 1);

  // Closed and opened again, it goes on where it was. Another model can be picked for it.
  panel.close();
  await host.vscode.commands.executeCommand("pointer.chat");
  host.panels[1].say({ type: "ready" });
  await waitFor(() => host.panels[1].posted.length === 1);
  const [drawn] = host.panels[1].posted;
  assert.deepEqual(drawn.talk.map((said) => said.who), ["you", "pointer", "you", "pointer"]);
  assert.deepEqual([drawn.goal, drawn.inUse], ["A todo server.", "A todo server."]);
  host.pickLabels("mine");
  host.panels[1].say({ type: "model" });
  await waitFor(() => host.panels[1].posted.length === 2);
  assert.deepEqual([host.panels[1].posted[1].model, host.settings.chatBackend, host.settings.backend], ["mine", "mine", undefined]);
});

test("each folder in a window is a project of its own", async () => {
  const [web, api] = ["web", "api"].map((name) => path.join(ROOT, name));
  for (const folder of [web, api]) mkdirSync(folder, { recursive: true });
  const files = { "web/a.ts": "a\n", "api/main.go": "package main\n", "../lib.go": "package lib\n" };
  const { host, handle, messages } = await start({ files, folders: [web, api] });
  const entered = async () => (await messages("pointer/changeProject")).map((p) => path.basename(p.workspace_root));
  await host.open("web/a.ts");
  await host.type("b");
  host.typeNext("a page");
  await host.vscode.commands.executeCommand("pointer.setGoal");
  // Looking into another folder is not working there.
  await host.open("api/main.go");
  await host.open("../lib.go");
  await host.type("x");
  assert.deepEqual(await entered(), []);
  await host.open("api/main.go");
  await host.type("x");
  await host.type("y");
  assert.deepEqual(await entered(), ["api"]);
  const uris = (await messages("pointer/didChange")).map((p) => p.uri);
  assert.deepEqual(uris, ["a.ts", path.join(ROOT, "../lib.go"), "main.go", "main.go"]);
  assert.deepEqual((await messages("pointer/predict")).at(-1).uri, "main.go");

  // So the goal is another one too, and the text of the first one still sets that one.
  assert.doesNotMatch(host.statusTooltip(), /Goal/);
  const sheet = host.vscode.Uri.from({ scheme: "pointer-goal", path: "/Goal.md", query: web });
  await host.fileSystem().writeFile(sheet, Buffer.from("a page in blue"));
  assert.deepEqual(await entered(), ["api", "web"]);
  assert.match(host.statusTooltip(), /Goal: a page in blue/);
  assert.ok(handle.client.running);
});

test("whether an old goal still holds is asked once", async () => {
  process.env.FAKE_GOAL = JSON.stringify({ text: "A todo server", days: 9 });
  cleanups.push(() => delete process.env.FAKE_GOAL);
  const globalState = keep();
  for (const times of [1, 0]) {
    const { host, messages } = await start({ files: {}, globalState, press: ["No Goal"] });
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(host.informed.length, times);
    assert.equal((await messages("pointer/setGoal")).length, times);
  }
});

test("a missing daemon is reported in the status bar instead of throwing", async () => {
  const { host, handle } = await start({ files: {}, settings: { daemonPath: "/nope/pointerd" } });
  assert.match(handle.getStatusBarText(), /warning/);
  assert.match(host.warnings.join(), /it wasn't found/);
});

test("the daemon is restarted after a crash and the open files are sent again", async () => {
  const { host, handle, messages } = await start({ files: { "a.rs": "a\n" } });
  await assert.rejects(handle.client.request("test/crash"));
  const deadline = Date.now() + 5_000;
  while (!/fake/.test(handle.getStatusBarText())) {
    assert.ok(Date.now() < deadline, "daemon did not come back");
    await new Promise((r) => setTimeout(r, 25));
  }
  assert.equal((await messages("pointer/didOpen")).length, 1);
  assert.deepEqual(host.warnings, []);
});
