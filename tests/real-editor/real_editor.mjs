/**
 * Pointer as people meet it: the packaged extension in VS Code itself, with its TypeScript language
 * server, driven with real keys. Only the model is a stand-in. VS Code decides whether ghost text is
 * drawn, who gets the Tab key and when errors arrive, so that is what this is about.
 *
 *   (cd editors/vscode && npm run package)
 *   cd tests/real-editor && npm ci && npm test
 *
 * It needs Node 24 and Google Chrome, or another Chromium named in `POINTER_CHROME`.
 */

import assert from "node:assert/strict";
import { existsSync, readdirSync } from "node:fs";
import path from "node:path";
import { installExtension, openWindow, pause, startModel, stop, takePictures, until } from "./window.mjs";

const PROJECT = {
  "tsconfig.json": '{ "compilerOptions": { "strict": true, "target": "es2022", "module": "es2022" } }',
  "src/types.ts": "export interface ButtonProps {\n  label: string;\n}\n",
  "src/save.ts":
    "import { ButtonProps } from './types';\n\nexport function save(): ButtonProps {\n  return {\n    label: 'Save',\n  };\n}\n",
  "src/cancel.ts":
    "import { ButtonProps } from './types';\n\nexport function cancel(): ButtonProps {\n  return {\n    label: 'Cancel',\n  };\n}\n",
  "src/sum.ts": "export function sum(items: number[]) {\n  \n}\n",
  "src/user.ts":
    "export function getUser(userId: string, cache: Map<string, string>) {\n  const cached = cache.get(userId);\n  const path = '/users/';\n  return cached ?? path + userId;\n}\n",
};

async function suggestionsWhileTyping(editor, model) {
  model.rules = [[/^ {2}const total = i?t?e?m?s?.*$(?!\n {2}return)/m, "  const total = items.reduce((a, b) => a + b, 0);\n  return total;"]];
  await editor.open("sum.ts");
  await editor.goTo(2, 3);
  await editor.type("const total = it");
  const rest = "ems.reduce((a, b) => a + b, 0);";
  await until(async () => (await editor.ghost()).includes(rest), "ghost text for the rest of the line");
  assert.ok((await editor.lines())[1].startsWith(`  const total = it${rest}`), (await editor.lines()).join("\n"));
  assert.ok(!(await editor.ghost()).includes("return"), "the line below is a step of its own");
  await editor.press("Tab");
  await until(async () => {
    const ghost = await editor.ghost();
    // On a slow machine VS Code's own list may open just then, and take that Tab to finish `items`.
    if (ghost.includes(";.reduce")) await editor.press("Tab");
    return ghost.includes("return total;");
  }, "Tab to accept it, and the line below to follow");
  await editor.press("Tab");
  await until(
    async () => (await editor.lines())[2] === "  return total;" && !(await editor.ghost()),
    "a second Tab for that"
  );
}

async function aRenameIsDrawnInPlaceAndUndone(editor, model) {
  model.rules = [[/cache\.get\(userId\)([^]*) \+ userId/, "cache.get(accountId)$1 + accountId"]];
  await editor.open("user.ts");
  await editor.goTo(1, 25);
  for (let i = 0; i < "userId".length; i++) await editor.press("Shift+ArrowRight");
  await editor.type("accountId");
  await until(async () => (await editor.lines())[1].includes("(userIdaccountId)"), "the new name beside the old one");
  assert.equal((await editor.lines())[3], "  return cached ?? path + userIdaccountId;");
  await editor.press("Tab");
  await until(async () => (await editor.lines())[3] === "  return cached ?? path + accountId;", "Tab to rename the rest");
  await editor.press("Control+Z");
  await until(async () => (await editor.lines())[3] === "  return cached ?? path + userId;", "undo to take that back");
  assert.match((await editor.lines())[0], /getUser\(accountId/);
  await pause(1_000);
  assert.equal((await editor.lines())[1], "  const cached = cache.get(userId);", "what was undone is not offered again");
}

async function tabGoesThroughWhatAnEditBroke(editor, model) {
  model.rules = ["Save", "Cancel"].map((label) => [
    new RegExp(`label: '${label}',\\n(?! *aria)`),
    `label: '${label}',\n    ariaLabel: '${label} changes',\n`,
  ]);
  await editor.open("save.ts"); // VS Code's TypeScript reports errors for open files only.
  await editor.open("types.ts");
  await editor.goTo(2, 17);
  await editor.type("\nariaLabel: string;");
  // Another jump to that file may come and go while typing. The errors come after it, and lead to line 4.
  await until(async () => /Tab -> src\/save\.ts:4/.test(await editor.status()), "the jump that the errors show the way to");
  for (const [file, label] of [["save.ts", "Save"], ["cancel.ts", "Cancel"]]) {
    await editor.press("Tab");
    await until(async () => (await editor.ghost()).includes(`ariaLabel: '${label} changes',`), `the new line in ${file}`);
    await editor.press("Tab");
    // The way to the next file may already be drawn at the end of the line.
    const isAdded = async () => (await editor.lines())[5]?.startsWith(`    ariaLabel: '${label} changes',`);
    await until(async () => (await isAdded()) && !(await editor.ghost()), `Tab to add it to ${file}`);
    await until(async () => file === "cancel.ts" || /Tab -> .*cancel\.ts/.test(await editor.status()), "the jump to the next file");
  }
}

/** Write `main.go` first, and let Tab lead through what it needs. */
async function tabWritesTheFilesThatMainNeeds(_, model) {
  model.rules = [];
  model.drafts = {
    "config/config.go": 'package config\n\ntype Config struct {\n\tPath string\n}\n\nfunc Load() Config {\n\treturn Config{Path: "todo.db"}\n}',
    "store/store.go": "package store\n\nfunc Open(path string) error {\n\treturn nil\n}",
  };
  const settings = { "pointer.configPath": model.config, "editor.autoClosingBrackets": "never", "editor.autoIndent": "none" };
  const editor = await openWindow({ files: { "go.mod": "module todo\n", "main.go": "" }, settings });
  const onDisk = (name) => existsSync(path.join(editor.folder, name));
  await editor.open("main.go");
  await editor.page.click(".editor-instance .view-lines");
  const main = 'package main\n\nimport (\n"todo/config"\n"todo/store"\n)\n\nfunc main() {\ncfg := config.Load()\nstore.Open(cfg.Path)\n}';
  await editor.type(main, 15);
  await until(async () => /Tab -> new file config\/config\.go/.test(await editor.status()), "the offer to create config.go");
  const drawn = (await editor.lines()).join("\n");
  assert.match(drawn, /}.*Tab -> new file config\/config\.go \(write `Load` for main\.go\)/);
  assert.ok(!onDisk("config"), "nothing is created before Tab");

  await editor.press("Tab");
  await until(async () => (await editor.ghost()).includes("func Load() Config"), "the draft of config.go");
  assert.ok(model.prompts.at(-1).includes("cfg := config.Load()"));
  await editor.press("Tab");
  await until(async () => (await editor.lines())[6] === "func Load() Config {" && !(await editor.ghost()), "Tab to accept the draft");
  await until(async () => /Tab -> new file store\/store\.go/.test(await editor.status()), "the offer to create store.go");
  await editor.press("Tab");
  await until(async () => (await editor.ghost()).includes("func Open(path string) error"), "the draft of store.go");

  // Not wanted after all: closing it takes the empty file away.
  await editor.press("Escape");
  assert.ok(onDisk("store/store.go"));
  await editor.page.click(".tab.active .tab-actions .action-label");
  await until(() => !onDisk("store"), "the unused file and its folder to go away");

  // Undo takes back the draft, and then the file.
  await until(async () => (await editor.lines())[0] === "package config", "config.go to be on screen again");
  await editor.press("Control+Z");
  await until(async () => (await editor.lines()).join("") === "", "undo to take back the draft");
  await editor.press("Control+Z");
  await until(() => !onDisk("config/config.go"), "undo to take back the file");
  await until(async () => (await editor.lines())[0] === "package main", "main.go to be on screen again");
  await pause(1_000);
  assert.doesNotMatch(await editor.status(), /Tab ->/, "what they didn't want is not offered again");
}

/** Leave code out while writing, and let Tab lead back to it. */
async function tabFillsInWhatWasLeftOut(_, model) {
  model.rules = [
    [/\t\/\/ TODO: read PORT/, '\treturn os.Getenv("PORT")', "cursor in `load`"],
    [/\tpanic\("not implemented"\)/, "\tprintln(port)", "cursor in `run`"],
  ];
  model.drafts = {};
  const settings = { "pointer.configPath": model.config, "editor.autoClosingBrackets": "never", "editor.autoIndent": "none", "editor.insertSpaces": false, "editor.detectIndentation": false };
  const editor = await openWindow({ files: { "go.mod": "module todo\n", "main.go": "package main\n" }, settings });
  await editor.open("main.go");
  await editor.goTo(2, 1);
  const calls = "\nfunc main() {\nrun(load())\n}\n\nfunc load() string {\n";
  await editor.type(calls, 10);
  await editor.press("Tab");
  await editor.type("// TODO: read PORT\n}\n\nfunc run(port string) {\n", 10);
  await editor.press("Tab");
  await editor.type('panic("not implemented")\n}', 10);
  await until(async () => /Tab -> main\.go:8/.test(await editor.status()), "the way to load");
  assert.match((await editor.lines()).join("\n"), /fill in: read PORT/);
  await editor.press("Tab");
  await until(async () => (await editor.lines()).join("\n").includes('return os.Getenv("PORT")'), "the code for load");
  assert.ok(model.prompts.at(-1).includes("### To Fill In"));
  await editor.press("Tab");
  await until(async () => (await editor.lines())[7]?.trim().startsWith('return os.Getenv("PORT")'), "Tab to take it");
  await until(async () => /Tab -> main\.go:12/.test(await editor.status()), "the way to run");
  await editor.press("Tab");
  await until(async () => (await editor.lines()).join("\n").includes("println(port)"), "the code for run");
}

/** Say what to build, make an empty `main.go`, and let Tab do the rest. */
async function aGoalGetsTheProgramWritten(_, model) {
  model.rules = [];
  model.drafts = {
    "main.go": 'package main\n\nimport "todo/store"\n\nfunc main() {\n\tstore.Open("todo.db")\n}',
    "store/store.go": "package store\n\nfunc Open(path string) error {\n\treturn nil\n}",
  };
  model.prompts.length = 0;
  const files = { "go.mod": "module todo\n", "main.go": "" };
  const editor = await openWindow({ files, settings: { "pointer.configPath": model.config } });
  const told = (text) => model.prompts.at(-1)?.startsWith(`### Goal\n`) && model.prompts.at(-1).includes(`<goal>\n${text}\n</goal>`);
  await editor.open("main.go");
  await until(async () => /Pointer \(/.test(await editor.status()), "Pointer to be ready");
  await editor.page.click('.statusbar-item:has-text("Pointer")');
  await until(async () => (await editor.choices())[0]?.includes("Goal"), "the goal in the menu");
  await editor.press("Enter");
  await editor.page.waitForSelector('.quick-input-title:has-text("What are you building")');
  await editor.type("a todo server in Go", 5);
  await editor.press("Enter");
  await until(async () => (await editor.ghost()).includes('store.Open("todo.db")'), "the draft of main.go");
  assert.ok(told("a todo server in Go"), model.prompts.at(-1));
  await editor.press("Tab");
  await until(async () => /Tab -> new file store\/store\.go/.test(await editor.status()), "the offer to create store.go");
  await editor.press("Tab");
  await until(async () => (await editor.ghost()).includes("func Open(path string) error"), "the draft of store.go");
  assert.ok(told("a todo server in Go"));
  await editor.press("Tab");

  // A longer one is written as text.
  await editor.press("F1");
  await editor.type("Pointer: Edit the Goal as Text", 5);
  await until(async () => (await editor.choices())[0]?.includes("Edit the Goal"), "the command");
  await editor.press("Enter");
  await until(async () => (await editor.lines()).join("\n") === "a todo server in Go", "the goal as text");
  await editor.page.click(".editor-instance .view-lines");
  await editor.press("Control+A");
  await editor.type("A todo server in Go.\nPostgreSQL in prod.", 5);
  await editor.press("Control+S");
  await until(async () => !(await editor.page.$(".tab.active.dirty")), "the goal to be saved");
  await editor.open("main.go");
  await editor.goTo(6, 1);
  await editor.press("End");
  await editor.press("Enter");
  await until(async () => told("A todo server in Go.\nPostgreSQL in prod."), "a prompt with the new goal");
  assert.deepEqual(readdirSync(editor.folder).sort(), ["go.mod", "main.go", "store"], "nothing about the goal is in the project");
}

/** Work the goal out with a model, change it by hand, and only then use it. */
async function aChatWritesTheGoal(_, model) {
  model.rules = [];
  model.drafts = { "main.go": "package main\n\nfunc main() {}" };
  model.answers = [
    "Which database? I would take SQLite.\n\n<goal>\nA todo server in Go.\n</goal>",
    "Then nothing is open.\n\n<goal>\nA todo server in Go.\n- SQLite <in> dev\n</goal>",
  ];
  const files = { "go.mod": "module todo\n", "main.go": "", "AGENTS.md": "Wrap every error.\n", ".env": "KEY=hunter2\n" };
  const editor = await openWindow({ files, settings: { "pointer.configPath": model.config } });
  await editor.open("main.go");
  await until(async () => /Pointer \(/.test(await editor.status()), "Pointer to be ready");
  await editor.page.click('.statusbar-item:has-text("Pointer")');
  await until(async () => (await editor.choices())[1]?.includes("in a chat"), "the chat in the menu");
  await editor.type("in a chat", 5);
  await editor.press("Enter");
  const panel = await until(async () => {
    for (const frame of editor.page.frames()) if (await frame.$("#say").catch(() => null)) return frame;
  }, "the chat");
  const said = () => panel.$$eval(".said", (all) => all.map((one) => one.textContent));
  const goal = () => panel.$eval("#goal", (field) => field.value);
  await until(async () => /stand-in/.test(await panel.textContent("#model")), "the name of the model");
  await editor.type("a todo server", 5);
  await editor.press("Enter");
  await until(async () => (await goal()) === "A todo server in Go.", "the first goal");
  assert.deepEqual(await said(), ["a todo server", "Which database? I would take SQLite."]);
  const [first] = model.prompts.slice(-1);
  assert.ok(first.includes("Wrap every error.") && first.includes("go.mod (todo)") && !first.includes("hunter2"), first);
  await panel.fill("#say", "yes");
  await panel.press("#say", "Enter");
  await until(async () => (await goal()).endsWith("- SQLite <in> dev"), "the goal to grow");
  assert.ok(model.prompts.at(-1).includes("You: Which database? I would take SQLite.\n\nDeveloper: yes"));
  assert.equal(await panel.textContent("#state"), "Not in use yet.");
  await panel.fill("#goal", `${await goal()}\n- port 8080`);
  await panel.click("#use");
  // The keyboard is back in the file, where Tab takes the draft.
  await until(async () => (await editor.ghost()).includes("func main() {}"), "the draft of main.go");
  assert.ok(model.prompts.at(-1).includes("<goal>\nA todo server in Go.\n- SQLite <in> dev\n- port 8080\n</goal>"));
  assert.ok(!model.prompts.at(-1).includes("Which database"), "the talk stays out of it");
  await editor.press("Tab");
  await until(async () => (await editor.lines())[0] === "package main" && !(await editor.ghost()), "Tab to take it");
}

async function theFirstRunLeadsToAModel() {
  const editor = await openWindow({ files: { "a.ts": "let a = 1;\n" } });
  await until(async () => (await editor.messages()).some((text) => /needs a model/.test(text)), "the offer to choose a model");
  assert.match(await editor.status(), /choose a model/);
  await editor.page.click('.monaco-button:has-text("Choose a Model")');
  await until(async () => (await editor.choices()).some((choice) => choice.includes("Claude Haiku")), "the list of models");
}

let failure;
try {
  installExtension();
  const model = await startModel();
  const editor = await openWindow({ files: PROJECT, settings: { "pointer.configPath": model.config } });
  const steps = [suggestionsWhileTyping, aRenameIsDrawnInPlaceAndUndone, tabGoesThroughWhatAnEditBroke, tabWritesTheFilesThatMainNeeds, tabFillsInWhatWasLeftOut, aGoalGetsTheProgramWritten, aChatWritesTheGoal, theFirstRunLeadsToAModel];
  for (const step of steps) {
    await step(editor, model);
    console.log(`ok   ${step.name.replaceAll(/([A-Z])/g, " $1").toLowerCase()}`);
  }
  model.stop();
} catch (error) {
  failure = error;
  console.error(error);
  await takePictures("pictures");
}
await stop();
process.exit(failure ? 1 : 0);
