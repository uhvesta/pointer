/**
 * The VS Code extension against the real `pointerd` and the simulated models.
 *
 * VS Code itself is a stand-in (`editors/vscode/test/host.mjs`) that keeps the rules which decide
 * whether a suggestion can be drawn. What the extension does by itself is tested in
 * `editors/vscode/test`. With `POINTER_EXTENSION` set to an unpacked .vsix, that one is tested, with
 * the `pointerd` inside it.
 */

import assert from "node:assert/strict";
import { createHost } from "../../editors/vscode/test/host.mjs";

const packaged = process.env.POINTER_EXTENSION;
const { createPointerExtension } = await import(
  packaged ? `file://${packaged}/src/extension.mjs` : "../../editors/vscode/src/extension.mjs"
);

const FILES = {
  "src/types.rs": "pub struct ButtonProps {\n    pub label: String,\n}\n",
  "src/button.rs":
    'use crate::types::ButtonProps;\n\npub fn save_button() -> ButtonProps {\n    ButtonProps {\n        label: "Save".into(),\n    }\n}\n',
  "src/form.rs":
    'use crate::types::ButtonProps;\n\npub fn cancel_button() -> ButtonProps {\n    ButtonProps {\n        label: "Cancel".into(),\n    }\n}\n',
  "src/calc.rs": "fn run(items: &[i32]) {\n    let total = \n}\n",
};

const MISSING_FIELD = {
  from: [3, 4],
  to: [3, 15],
  severity: 0,
  message: "missing field `aria_label` in initializer of `ButtonProps`",
  code: "E0063",
};

export async function runVscodeUxSuite({ daemonPath, configPath, root }) {
  const host = createHost({ root, settings: { daemonPath: packaged ? "" : daemonPath, configPath, backend: "copilot-sdk" } });
  for (const [name, text] of Object.entries(FILES)) host.addDocument(name, "rust", text);
  const user = host.addDocument(
    "src/user.ts",
    "typescript",
    'function getUser(userId: string) {\n  const cached = cache.get(userId);\n  const url = "/users/";\n  return cached ?? fetch(userId);\n}\n'
  );
  const extension = createPointerExtension(host.vscode);
  const handle = await extension.activate({ subscriptions: [] });
  const run = (name, ...args) => host.vscode.commands.executeCommand(name, ...args);
  const text = () => host.editor().document.getText();
  const file = () => host.editor().document.uri.fsPath.slice(root.length + 1);
  const scenarios = [];
  const passed = (name) => scenarios.push({ name, passed: true });

  try {
    // A new field in types.rs breaks two callers. Tab goes to each and fixes it.
    await host.open("src/types.rs");
    host.moveTo(1, 22);
    host.setDiagnostics("src/button.rs", [MISSING_FIELD]);
    host.setDiagnostics("src/form.rs", [MISSING_FIELD]);
    await host.type("\n    pub aria_label: String,");
    assert.match(host.editor().labels()[0], /Tab -> src\/button\.rs:4/);
    passed("vscode_jump_to_a_broken_caller_is_offered");

    await host.tab();
    assert.equal(file(), "src/button.rs");
    // At the end of the line that the new field goes after.
    assert.equal(host.editor().selection.active.line, 4);
    assert.equal(host.ghost().trim(), 'aria_label: "Save Changes".into(),');
    assert.equal(handle.getActivePrediction().action.kind, "edit");
    passed("vscode_tab_jumps_and_the_edit_is_ready");

    host.setDiagnostics("src/button.rs", []);
    await host.tab();
    assert.match(text(), /aria_label: "Save Changes"\.into\(\)/);
    const chained = handle.getActivePrediction();
    assert.equal(chained.action.target?.uri, "src/form.rs");
    assert.equal(chained.from_cache, true);
    await host.tab();
    assert.equal(file(), "src/form.rs");
    await host.tab();
    assert.match(text(), /aria_label: "Cancel Action"\.into\(\)/);
    passed("vscode_tab_tab_tab_through_three_files");

    // Ghost text, which goes away when dismissed and stays when typed into.
    await run("pointer.switchBackend", "gemini-neon");
    await host.open("src/calc.rs");
    host.moveTo(1, 16);
    await host.type("comp");
    assert.equal(host.ghost(), "ute_total(items);");
    await run("pointer.dismiss");
    assert.equal(host.contextKeys.get("pointer.hasPrediction"), false);
    await host.requestGhost(1);
    assert.equal(host.ghost(), null);
    await run("pointer.trigger");
    assert.equal(host.ghost(), "ute_total(items);");
    passed("vscode_a_dismissed_suggestion_returns_only_when_asked_for");

    await host.type("ute_");
    assert.equal(host.ghost(), "total(items);");
    assert.equal(handle.getActivePrediction().from_cache, true);
    passed("vscode_ghost_text_survives_typing_into_it");

    await run("pointer.acceptWord");
    assert.match(text(), /let total = compute_total\n/);
    await run("pointer.acceptLine");
    assert.match(text(), /let total = compute_total\(items\);\n/);
    passed("vscode_accept_by_word_and_line");

    // A rename changes two more lines, which are labelled before Tab applies all of it.
    host.pickLabels("MAI Code (stand-in)", "GPT-4.1");
    assert.equal((await run("pointer.switchBackend")).active_backend, "copilot/mai-code-sim");
    assert.equal((await run("pointer.switchBackend")).active_backend, "copilot-sdk");
    assert.equal((await run("pointer.doctor")).backends.length, 2);
    passed("vscode_backend_picker_and_doctor");

    await host.vscode.window.showTextDocument(user);
    host.moveTo(0, 17);
    host.editor().selection = new host.vscode.Selection(
      new host.vscode.Position(0, 17),
      new host.vscode.Position(0, 23)
    );
    await host.type("accountId");
    await run("pointer.trigger");
    assert.equal(host.editor().labels().length, 2);
    await host.tab();
    assert.match(text(), /cache\.get\(accountId\)[^]*fetch\(accountId\)/);
    passed("vscode_rename_reaches_every_use");

    // Cancelling is answered at once.
    let cancel;
    const token = {
      isCancellationRequested: false,
      onCancellationRequested: (fn) => ((cancel = fn), { dispose() {} }),
    };
    await host.open("src/calc.rs");
    const pending = host.type("\n    let average = comp", token);
    token.isCancellationRequested = true;
    cancel?.();
    assert.equal(await pending, undefined);
    passed("vscode_cancelled_request_draws_nothing");

    const stats = await run("pointer.stats");
    assert.ok(stats.total_predictions >= 8 && stats.speculative_cache_hits >= 1, JSON.stringify(stats));
    passed("vscode_stats");
    return { editor: "vscode", scenarios };
  } finally {
    await extension.deactivate();
  }
}
