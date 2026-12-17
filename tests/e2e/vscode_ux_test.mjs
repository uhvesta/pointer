/**
 * Live VS Code Extension E2E UX Test Suite.
 *
 * Exercises `editors/vscode/src/extension.mjs` (`createPointerExtension`) against a faithful
 * in-memory VS Code Extension Host API harness wired to the real `pointerd` binary,
 * real Copilot SDK bridge simulator, and real Gemini Neon HTTP subagent simulator.
 */

import assert from "node:assert/strict";
import { createPointerExtension } from "../../editors/vscode/src/extension.mjs";

class EventEmitter {
  constructor() {
    this.listeners = [];
  }
  event = (fn) => {
    this.listeners.push(fn);
    return { dispose: () => {} };
  };
  fire(val) {
    for (const fn of this.listeners) fn(val);
  }
}

class Position {
  constructor(line, character) {
    this.line = line;
    this.character = character;
  }
}

class Range {
  constructor(start, end) {
    this.start = start;
    this.end = end;
  }
}

class Selection {
  constructor(anchor, active) {
    this.anchor = anchor;
    this.active = active;
  }
}

function applyTextEdit(text, range, newText) {
  const lines = text.split("\n");
  const startLine = lines[range.start.line] ?? "";
  const endLine = lines[range.end.line] ?? "";
  const prefix = startLine.slice(0, range.start.character);
  const suffix = endLine.slice(range.end.character);
  const replacement = `${prefix}${newText}${suffix}`.split("\n");
  lines.splice(range.start.line, range.end.line - range.start.line + 1, ...replacement);
  return lines.join("\n");
}

function createVscodeHarness({ daemonPath, configPath, backend, initialFiles }) {
  const onDidOpen = new EventEmitter();
  const onDidChange = new EventEmitter();
  const onDidSelect = new EventEmitter();
  const onDidDiags = new EventEmitter();

  const docs = new Map();
  const diagnostics = new Map();
  const commands = new Map();
  let inlineProvider = null;

  function makeDoc(uriPath, languageId, text) {
    const doc = {
      uri: { fsPath: uriPath, path: uriPath, toString: () => uriPath },
      languageId,
      version: 1,
      _text: text,
      getText() {
        return this._text;
      },
    };
    docs.set(uriPath, doc);
    return doc;
  }

  for (const [uriPath, spec] of Object.entries(initialFiles)) {
    makeDoc(uriPath, spec.languageId, spec.text);
  }

  let activeEditor = null;

  function makeEditor(doc) {
    const editor = {
      document: doc,
      selection: new Selection(new Position(0, 0), new Position(0, 0)),
      async edit(callback) {
        const edits = [];
        callback({
          replace(range, newText) {
            edits.push({ range, newText });
          },
        });
        for (const e of edits.reverse()) {
          doc._text = applyTextEdit(doc._text, e.range, e.newText);
        }
        doc.version += 1;
        onDidChange.fire({ document: doc });
        return true;
      },
    };
    return editor;
  }

  const vscode = {
    Position,
    Range,
    Selection,
    StatusBarAlignment: { Left: 1, Right: 2 },
    workspace: {
      workspaceFolders: [{ uri: { fsPath: process.cwd() } }],
      get textDocuments() {
        return Array.from(docs.values());
      },
      getConfiguration() {
        return {
          get(key) {
            if (key === "daemonPath") return daemonPath;
            if (key === "configPath") return configPath;
            if (key === "backend") return backend;
            return undefined;
          },
        };
      },
      onDidOpenTextDocument: onDidOpen.event,
      onDidChangeTextDocument: onDidChange.event,
      async openTextDocument(uriPath) {
        const doc = docs.get(uriPath);
        if (!doc) throw new Error(`document not found: ${uriPath}`);
        return doc;
      },
    },
    window: {
      get activeTextEditor() {
        return activeEditor;
      },
      onDidChangeTextEditorSelection: onDidSelect.event,
      createStatusBarItem() {
        return { text: "", tooltip: "", visible: false, show() { this.visible = true; }, dispose() {} };
      },
      async showTextDocument(doc) {
        activeEditor = makeEditor(doc);
        return activeEditor;
      },
    },
    languages: {
      onDidChangeDiagnostics: onDidDiags.event,
      getDiagnostics(uri) {
        return diagnostics.get(uri.fsPath || String(uri)) || [];
      },
      registerInlineCompletionItemProvider(_selector, provider) {
        inlineProvider = provider;
        return { dispose: () => {} };
      },
    },
    commands: {
      registerCommand(name, fn) {
        commands.set(name, fn);
        return { dispose: () => {} };
      },
      executeCommand(name, ...args) {
        const fn = commands.get(name);
        if (!fn) throw new Error(`command not found: ${name}`);
        return fn(...args);
      },
    },
    // Test helpers
    _setDocText(uriPath, text) {
      const doc = docs.get(uriPath);
      doc._text = text;
      doc.version += 1;
      onDidChange.fire({ document: doc });
    },
    _setDiagnostics(uriPath, list) {
      diagnostics.set(uriPath, list);
      onDidDiags.fire({ uris: [{ fsPath: uriPath }] });
    },
    _getInlineProvider() {
      return inlineProvider;
    },
  };

  return vscode;
}

export async function runVscodeUxSuite({ daemonPath, configPath }) {
  const initialFiles = {
    "src/types.rs": {
      languageId: "rust",
      text: "pub struct ButtonProps {\n    pub label: String,\n}\n",
    },
    "src/button.rs": {
      languageId: "rust",
      text: 'use crate::types::ButtonProps;\n\npub fn save_button() -> ButtonProps {\n    ButtonProps {\n        label: "Save".into(),\n    }\n}\n',
    },
    "src/form.rs": {
      languageId: "rust",
      text: 'use crate::types::ButtonProps;\n\npub fn cancel_button() -> ButtonProps {\n    ButtonProps {\n        label: "Cancel".into(),\n    }\n}\n',
    },
    "src/calc.rs": {
      languageId: "rust",
      text: "fn run(items: &[i32]) {\n    let total = comp\n}\n",
    },
  };

  const vscode = createVscodeHarness({
    daemonPath,
    configPath,
    backend: "copilot-sdk",
    initialFiles,
  });

  const ext = createPointerExtension(vscode);
  const ctx = { subscriptions: [] };
  const handle = await ext.activate(ctx);
  const scenarios = [];
  const tStart = Date.now();

  try {
    // 1. User edits src/types.rs & LSP emits diagnostics on callers
    const typesDoc = await vscode.workspace.openTextDocument("src/types.rs");
    await vscode.window.showTextDocument(typesDoc);
    vscode._setDocText(
      "src/types.rs",
      "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n"
    );
    const diag = {
      range: new Range(new Position(3, 4), new Position(3, 15)),
      severity: 0,
      message: "missing field `aria_label` in initializer of `ButtonProps`",
      code: "E0063",
    };
    vscode._setDiagnostics("src/button.rs", [diag]);
    vscode._setDiagnostics("src/form.rs", [diag]);

    // 2. InlineCompletionItemProvider runs -> detects cross-file jump & updates VS Code StatusBar hint!
    const provider = vscode._getInlineProvider();
    await provider.provideInlineCompletionItems(typesDoc, new Position(2, 27), { triggerKind: 0 });
    assert.ok(
      handle.getStatusBarText().includes("Tab -> src/button.rs:4"),
      `expected jump status bar hint, got: ${handle.getStatusBarText()}`
    );
    scenarios.push({ name: "vscode_status_bar_cross_file_jump_hint", passed: true });

    // 3. User hits Tab (`pointer.acceptOrJump`) -> VS Code opens src/button.rs at line 4 & predicts edit!
    const buttonPred = await vscode.commands.executeCommand("pointer.acceptOrJump");
    assert.equal(vscode.window.activeTextEditor.document.uri.fsPath, "src/button.rs");
    assert.equal(vscode.window.activeTextEditor.selection.active.line, 3);
    assert.equal(buttonPred.action.kind, "edit");
    scenarios.push({ name: "vscode_tab_jumped_to_button_rs", passed: true });

    // 4. User hits Tab -> applies aria_label in src/button.rs & chains 0ms jump to src/form.rs!
    vscode._setDiagnostics("src/button.rs", []);
    const chainedJump = await vscode.commands.executeCommand("pointer.acceptOrJump");
    assert.ok(
      vscode.window.activeTextEditor.document.getText().includes('aria_label: "Save Changes".into()')
    );
    assert.equal(chainedJump.action.kind, "jump");
    assert.equal(chainedJump.action.target.uri, "src/form.rs");
    assert.equal(chainedJump.from_cache, true);
    scenarios.push({ name: "vscode_tab_applied_edit_and_chained_jump", passed: true });

    // 5. User hits Tab -> opens src/form.rs -> hits Tab -> applies aria_label!
    await vscode.commands.executeCommand("pointer.acceptOrJump");
    assert.equal(vscode.window.activeTextEditor.document.uri.fsPath, "src/form.rs");
    await vscode.commands.executeCommand("pointer.acceptOrJump");
    assert.ok(
      vscode.window.activeTextEditor.document.getText().includes('aria_label: "Cancel Action".into()')
    );
    scenarios.push({
      name: "vscode_3file_cursor_flow_complete",
      passed: true,
      details: { total_flow_ms: Date.now() - tStart },
    });

    // 6. Hot-swap to Gemini Neon subagent & verify native VS Code InlineCompletionItem ghost text + 0ms forward stability!
    const sw = await vscode.commands.executeCommand("pointer.switchBackend", "gemini-neon");
    assert.equal(sw.active_backend, "gemini-neon");

    const calcDoc = await vscode.workspace.openTextDocument("src/calc.rs");
    await vscode.window.showTextDocument(calcDoc);
    const inline1 = await provider.provideInlineCompletionItems(calcDoc, new Position(1, 20), {
      triggerKind: 1,
    });
    assert.equal(inline1.items.length, 1);
    assert.equal(inline1.items[0].insertText, "ute_total(items);");
    scenarios.push({ name: "vscode_gemini_neon_inline_completion", passed: true });

    // Type ahead -> 0ms speculative cache hit!
    vscode._setDocText("src/calc.rs", "fn run(items: &[i32]) {\n    let total = compute_\n}\n");
    const inline2 = await provider.provideInlineCompletionItems(calcDoc, new Position(1, 24), {
      triggerKind: 0,
    });
    assert.equal(inline2.items[0].insertText, "total(items);");
    assert.equal(handle.getActivePrediction().from_cache, true);
    assert.equal(handle.getActivePrediction().latency_ms, 0);
    scenarios.push({ name: "vscode_zero_latency_forward_stability", passed: true });

    return { editor: "vscode", scenarios };
  } finally {
    await ext.deactivate();
  }
}
