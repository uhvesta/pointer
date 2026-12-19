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
  const onDidSave = new EventEmitter();
  const onDidSelect = new EventEmitter();
  const onDidVisible = new EventEmitter();
  const onDidDiags = new EventEmitter();

  const docs = new Map();
  const diagnostics = new Map();
  const commands = new Map();
  const contextKeys = new Map();
  let lastDecorations = [];
  let nextQuickPickChoice = null;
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
      _decorations: [],
      setDecorations(_type, list) {
        this._decorations = list;
        lastDecorations = list;
      },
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
      onDidSaveTextDocument: onDidSave.event,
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
      onDidChangeTextEditorVisibleRanges: onDidVisible.event,
      createStatusBarItem() {
        return { text: "", tooltip: "", visible: false, show() { this.visible = true; }, dispose() {} };
      },
      createTextEditorDecorationType(opts) {
        return { opts, dispose() {} };
      },
      async showQuickPick(items) {
        return nextQuickPickChoice ?? items[0];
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
        if (name === "setContext") {
          contextKeys.set(args[0], args[1]);
          return true;
        }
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
    _fireDidSave(uriPath) {
      const doc = docs.get(uriPath);
      if (doc) onDidSave.fire(doc);
    },
    _fireVisibleRanges(uriPath, startLine, endLine) {
      const doc = docs.get(uriPath);
      if (doc) {
        onDidVisible.fire({
          textEditor: { document: doc },
          visibleRanges: [new Range(new Position(startLine, 0), new Position(endLine, 0))],
        });
      }
    },
    _setDiagnostics(uriPath, list) {
      diagnostics.set(uriPath, list);
      onDidDiags.fire({ uris: [{ fsPath: uriPath }] });
    },
    _openNewDoc(uriPath, languageId, text) {
      const doc = makeDoc(uriPath, languageId, text);
      onDidOpen.fire(doc);
      return doc;
    },
    _getContextKey(key) {
      return contextKeys.get(key);
    },
    _getLastDecorations() {
      return lastDecorations;
    },
    _setNextQuickPick(val) {
      nextQuickPickChoice = val;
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
    const jumpDecosSnapshot = vscode._getLastDecorations();
    const jumpHasContextSnapshot = vscode._getContextKey("pointer.hasJumpOrMultiEdit");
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
    vscode._setDiagnostics("src/form.rs", []);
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

    // 7. Context keys & in-editor jump decorations
    assert.equal(vscode._getContextKey("pointer.hasPrediction"), true);
    assert.equal(jumpHasContextSnapshot, true);
    assert.ok(
      jumpDecosSnapshot?.[0]?.renderOptions?.after?.contentText?.includes("Tab -> src/button.rs:4"),
      `expected jump decoration text, got: ${JSON.stringify(jumpDecosSnapshot)}`
    );
    await vscode.commands.executeCommand("pointer.dismiss");
    assert.equal(vscode._getContextKey("pointer.hasPrediction"), false);
    assert.equal(vscode._getContextKey("pointer.hasJumpOrMultiEdit"), false);
    scenarios.push({ name: "vscode_context_keys_and_jump_decorations", passed: true });

    // 8. Command Palette QuickPick switchBackend (no args) + doctor health check
    vscode._setNextQuickPick("copilot-sdk");
    const qpRes = await vscode.commands.executeCommand("pointer.switchBackend");
    assert.equal(qpRes.active_backend, "copilot-sdk");
    assert.ok(handle.getStatusBarText().includes("copilot-sdk"));
    const doctorRes = await vscode.commands.executeCommand("pointer.doctor");
    assert.equal(doctorRes.backends.length, 2);
    scenarios.push({ name: "vscode_quickpick_switch_backend_and_doctor", passed: true });

    // 9. Multi-hunk surgical rename accepted via InlineCompletionItem + pointer._didAcceptInline
    const userV1 =
      'function getUser(userId: string) {\n  const cached = cache.get(userId);\n  const url = "/users/";\n  return cached ?? fetch(userId);\n}\n';
    const userV2 =
      'function getUser(accountId: string) {\n  const cached = cache.get(userId);\n  const url = "/users/";\n  return cached ?? fetch(userId);\n}\n';
    const userDoc = vscode._openNewDoc("src/user.ts", "typescript", userV1);
    await vscode.window.showTextDocument(userDoc);
    vscode._setDocText("src/user.ts", userV2);
    const renameInline = await provider.provideInlineCompletionItems(userDoc, new Position(0, 26), {
      triggerKind: 0,
    });
    assert.equal(renameInline.items.length, 1);
    const renameItem = renameInline.items[0];
    assert.equal(renameItem.command.command, "pointer._didAcceptInline");
    assert.equal(renameItem.command.arguments[1].length, 1, "expected 1 secondary hunk in extraEdits");
    await vscode.window.activeTextEditor.edit((eb) => eb.replace(renameItem.range, renameItem.insertText));
    await vscode.commands.executeCommand(renameItem.command.command, ...renameItem.command.arguments);
    const userLines = userDoc.getText().split("\n");
    assert.equal(userLines[1], "  const cached = cache.get(accountId);");
    assert.equal(userLines[2], '  const url = "/users/";');
    assert.equal(userLines[3], "  return cached ?? fetch(accountId);");
    scenarios.push({ name: "vscode_multi_hunk_inline_accept", passed: true });

    // 10. Partial acceptance: word-by-word and line-by-line
    const partialDoc = vscode._openNewDoc(
      "src/partial.rs",
      "rust",
      "fn run(items: &[i32]) {\n    let total = comp\n}\n"
    );
    const partialEditor = await vscode.window.showTextDocument(partialDoc);
    partialEditor.selection = new Selection(new Position(1, 20), new Position(1, 20));
    await vscode.commands.executeCommand("pointer.trigger");
    await vscode.commands.executeCommand("pointer.acceptWord");
    assert.ok(
      partialDoc.getText().includes("let total = compute_total"),
      `expected partial word text, got: ${partialDoc.getText()}`
    );
    await vscode.commands.executeCommand("pointer.acceptLine");
    assert.ok(
      partialDoc.getText().includes("let total = compute_total(items);"),
      `expected full line text after acceptLine, got: ${partialDoc.getText()}`
    );
    scenarios.push({ name: "vscode_partial_accept_word_and_line", passed: true });

    // 11. CancellationToken support & visible viewport tracking (`onDidChangeTextEditorVisibleRanges`)
    vscode._fireVisibleRanges("src/types.rs", 0, 10);
    let cancelFn = null;
    const mockToken = {
      isCancellationRequested: false,
      onCancellationRequested(fn) {
        cancelFn = fn;
        return { dispose() {} };
      },
    };
    const cancelPromise = provider.provideInlineCompletionItems(
      partialDoc,
      new Position(1, 20),
      { triggerKind: 1 },
      mockToken
    );
    mockToken.isCancellationRequested = true;
    cancelFn?.();
    const cancelRes = await cancelPromise;
    assert.equal(cancelRes.items.length, 0);
    scenarios.push({ name: "vscode_cancellation_token_and_visible_viewport", passed: true });

    // 12. onDidSaveTextDocument + telemetry stats (`pointer.stats`)
    vscode._fireDidSave("src/types.rs");
    const stats = await vscode.commands.executeCommand("pointer.stats");
    assert.ok(stats.total_predictions >= 8, `expected total_predictions >= 8, got: ${JSON.stringify(stats)}`);
    assert.ok(stats.speculative_cache_hits >= 1, `expected speculative_cache_hits >= 1, got: ${JSON.stringify(stats)}`);
    scenarios.push({ name: "vscode_did_save_and_telemetry_stats", passed: true });

    return { editor: "vscode", scenarios };
  } finally {
    await ext.deactivate();
  }
}
