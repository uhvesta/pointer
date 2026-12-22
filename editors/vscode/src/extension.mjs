import path from "node:path";
import { PointerClient } from "./client.mjs";
import {
  describeEdit,
  isGhostText,
  sortEditsDescending,
  toDaemonColumn,
  toDaemonUri,
  toEditorColumn,
  toFsPath,
} from "./text.mjs";

const SEVERITIES = ["error", "warning", "information", "hint"];
/** Schemes that hold real, editable text. Diff views, output panes and chat inputs are left out. */
const TRACKED_SCHEMES = new Set(["file", "untitled", "vscode-remote"]);
const RESTART_DELAYS_MS = [500, 2_000, 10_000];
const CURSOR_REST_MS = 250;
/** Only a recent edit makes the next cursor position worth a request. */
const EDIT_SESSION_MS = 30_000;

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Match a file name against patterns where `*` stands for any run of characters. */
function matchesAny(fileName, patterns) {
  return patterns.some((pattern) => {
    const source = pattern.replace(/[.+^${}()|[\]\\]/g, "\\$&").replaceAll("*", ".*");
    return new RegExp(`^${source}$`, "i").test(fileName);
  });
}

/**
 * Create the Pointer VS Code controller bound to a `vscode`-compatible API object.
 * Passing the API in lets tests drive the same code against a stand-in host.
 */
export function createPointerExtension(vscode) {
  let client = null;
  let root;
  let settings = {};
  let statusBarItem = null;
  let backendName = "";
  let problem = null;
  let decorations = null;
  let restarts = 0;
  let restTimer = null;
  let lastEditAt = 0;
  let applyingEdit = false;

  /** What is on screen: `{ pred, document, version, edits, cursorLine }`. */
  let shown = null;
  /** The follow-up request made after accepting, shared with VS Code's own request. */
  let followUp = null;

  // --- Documents -------------------------------------------------------------------------------

  const keyOf = (uri) =>
    uri.scheme === "untitled" ? String(uri) : toDaemonUri(root, uri.fsPath || uri.path);

  function isTracked(document) {
    if (!TRACKED_SCHEMES.has(document.uri.scheme)) return false;
    return !matchesAny(path.basename(document.uri.fsPath || document.uri.path), settings.disabledFiles);
  }

  const isEnabledFor = (document) =>
    settings.enabled && isTracked(document) && !settings.disabledLanguages.includes(document.languageId);

  const lineText = (document, line) =>
    line < document.lineCount ? document.lineAt(line).text : "";

  const toDaemonPosition = (document, pos) => ({
    line: pos.line,
    column: toDaemonColumn(lineText(document, pos.line), pos.character),
  });

  const toEditorPosition = (document, pos) =>
    new vscode.Position(pos.line, toEditorColumn(lineText(document, pos.line), pos.column));

  const toEditorEdits = (document, edits) =>
    edits.map((e) => ({
      range: new vscode.Range(
        toEditorPosition(document, e.range.start),
        toEditorPosition(document, e.range.end)
      ),
      newText: e.new_text,
    }));

  function openDocument(document) {
    if (!isTracked(document)) return;
    client.notify("pointer/didOpen", {
      uri: keyOf(document.uri),
      language_id: document.languageId,
      text: document.getText(),
      version: document.version,
    });
    sendDiagnostics(document.uri);
  }

  function sendDiagnostics(uri) {
    if (!TRACKED_SCHEMES.has(uri.scheme)) return;
    const document = vscode.workspace.textDocuments.find((d) => String(d.uri) === String(uri));
    if (!document || !isTracked(document)) return;
    client.notify("pointer/didUpdateDiagnostics", {
      uri: keyOf(uri),
      diagnostics: vscode.languages.getDiagnostics(uri).map((d) => ({
        range: {
          start: toDaemonPosition(document, d.range.start),
          end: toDaemonPosition(document, d.range.end),
        },
        severity: SEVERITIES[d.severity] ?? "warning",
        message: d.message,
        code: d.code == null ? null : String(d.code?.value ?? d.code),
      })),
    });
  }

  // --- What the user sees ----------------------------------------------------------------------

  function setContext(key, value) {
    vscode.commands.executeCommand("setContext", key, value);
  }

  function renderStatus() {
    if (!statusBarItem) return;
    const action = shown?.pred.action;
    const jump = action?.kind === "jump" ? action.target : null;
    statusBarItem.tooltip = problem ?? jump?.reason ?? "Pointer next edit prediction";
    if (problem) statusBarItem.text = "$(warning) Pointer";
    else if (!settings.enabled) statusBarItem.text = "$(circle-slash) Pointer";
    else if (jump) statusBarItem.text = `$(arrow-right) Tab -> ${jump.uri}:${jump.position.line + 1}`;
    else if (action?.next_jump) {
      const { uri, position } = action.next_jump;
      statusBarItem.text = `$(sparkle) Pointer (${backendName}) · next: ${uri}:${position.line + 1}`;
    } else statusBarItem.text = `$(sparkle) Pointer (${backendName})`;
    statusBarItem.show();
  }

  function setProblem(message) {
    problem = message;
    renderStatus();
  }

  function clearShown({ outcome } = {}) {
    if (shown && outcome) client.notify("pointer/feedback", { id: shown.pred.id, outcome });
    shown = null;
    for (const editor of vscode.window.visibleTextEditors) {
      for (const type of Object.values(decorations)) editor.setDecorations(type, []);
    }
    setContext("pointer.hasPrediction", false);
    setContext("pointer.hasJumpOrMultiEdit", false);
    renderStatus();
  }

  const isOnScreen = (editor, line) =>
    editor.visibleRanges.some((r) => line >= r.start.line && line <= r.end.line);

  /** Draw edits that VS Code cannot show as ghost text, so Tab never applies something unseen. */
  function drawEdits(editor, edits) {
    const removed = [];
    const added = [];
    for (const edit of edits) {
      if (!edit.range.isEmpty) removed.push({ range: edit.range });
      const line = edit.range.end.line;
      const eol = new vscode.Position(line, lineText(editor.document, line).length);
      added.push({
        range: new vscode.Range(eol, eol),
        hoverMessage: edit.newText,
        renderOptions: { after: { contentText: `  → ${describeEdit(edit)}` } },
      });
    }
    editor.setDecorations(decorations.removed, removed);
    editor.setDecorations(decorations.added, added);
  }

  function drawHint(editor, text) {
    const line = editor.selection.active.line;
    const eol = new vscode.Position(line, lineText(editor.document, line).length);
    editor.setDecorations(decorations.hint, [
      { range: new vscode.Range(eol, eol), renderOptions: { after: { contentText: `  ⇥ ${text}` } } },
    ]);
  }

  /** Put a prediction on screen. Returns the items VS Code should draw as ghost text. */
  function show(pred, document, cursor) {
    const superseded = shown && shown.pred.id !== pred?.id;
    clearShown({ outcome: superseded ? "ignored" : undefined });
    const { action } = pred ?? {};
    const editor = vscode.window.activeTextEditor;
    if (!action || action.kind === "keep" || editor?.document !== document) return [];

    if (action.kind === "jump") {
      shown = { pred, document, version: document.version, edits: [], cursorLine: cursor.line };
      const { uri, position, reason } = action.target;
      drawHint(editor, `Tab -> ${uri}:${position.line + 1}${reason ? ` (${reason})` : ""}`);
      setContext("pointer.hasPrediction", true);
      setContext("pointer.hasJumpOrMultiEdit", true);
      renderStatus();
      return [];
    }

    if (action.uri !== keyOf(document.uri)) return [];
    const edits = toEditorEdits(document, action.edits);
    const ghost = edits.find((e) => isGhostText(lineText(document, e.range.start.line), e, cursor));
    const drawn = edits.filter((e) => e !== ghost);
    shown = { pred, document, version: document.version, edits, cursorLine: cursor.line };
    if (drawn.length > 0) {
      drawEdits(editor, drawn);
      const firstLine = drawn[0].range.start.line;
      if (!isOnScreen(editor, firstLine)) drawHint(editor, `Tab to edit line ${firstLine + 1}`);
    } else if (action.next_jump) {
      const { uri, position } = action.next_jump;
      if (!ghost?.newText.includes("\n")) drawHint(editor, `next: ${uri}:${position.line + 1}`);
    }
    setContext("pointer.hasPrediction", true);
    // With ghost text up, Tab belongs to VS Code, which then runs `_didAcceptInline`.
    setContext("pointer.hasJumpOrMultiEdit", !ghost);
    renderStatus();
    if (!ghost) return [];
    return [
      {
        insertText: ghost.newText,
        range: ghost.range,
        command: {
          command: "pointer._didAcceptInline",
          title: "Pointer: accepted",
          arguments: [pred.id, drawn, ghost],
        },
      },
    ];
  }

  // --- Requests --------------------------------------------------------------------------------

  async function predict(document, position, trigger, token = null) {
    try {
      const pred = await client.requestWithCancel(
        "pointer/predict",
        { uri: keyOf(document.uri), position: toDaemonPosition(document, position), trigger },
        token
      );
      if (problem) setProblem(null);
      return pred;
    } catch (err) {
      if (client.running) setProblem(err.message);
      return null;
    }
  }

  /** Ask for a prediction and draw it, unless the user has moved on by the time it arrives. */
  async function predictAndShow(editor, trigger) {
    const { document } = editor;
    if (!isEnabledFor(document)) return null;
    const { version } = document;
    const cursor = editor.selection.active;
    const pred = await predict(document, cursor, trigger);
    const now = editor.selection.active;
    if (document.version !== version || now.line !== cursor.line || now.character !== cursor.character) {
      return null;
    }
    show(pred, document, cursor);
    // The stable API only draws ghost text that VS Code itself asked for.
    if (shown && !isShownByUs()) {
      followUp = { document, version, pred: Promise.resolve(pred) };
      vscode.commands.executeCommand("editor.action.inlineSuggest.trigger");
    }
    return pred;
  }

  const isShownByUs = () =>
    shown.pred.action.kind === "jump" ||
    !shown.edits.some((e) =>
      isGhostText(
        lineText(shown.document, e.range.start.line),
        e,
        vscode.window.activeTextEditor.selection.active
      )
    );

  /** After an accept, look for the next step at once, and let VS Code's own request share it. */
  function continueFrom(editor) {
    const { document } = editor;
    const cursor = editor.selection.active;
    const pred = predict(document, cursor, "after_accept");
    followUp = { document, version: document.version, pred };
    return pred.then((p) => {
      if (document.version === followUp?.version) show(p, document, cursor);
      return p;
    });
  }

  async function applyEdits(editor, edits) {
    applyingEdit = true;
    try {
      return await editor.edit((builder) => {
        for (const e of sortEditsDescending(edits)) builder.replace(e.range, e.newText);
      });
    } finally {
      applyingEdit = false;
    }
  }

  /** Position just after the last edit, once all of them have been applied. */
  function endOfEdits(edits) {
    const ordered = sortEditsDescending(edits).reverse();
    let shift = 0;
    for (const e of ordered.slice(0, -1)) {
      shift += e.newText.split("\n").length - 1 - (e.range.end.line - e.range.start.line);
    }
    const last = ordered.at(-1);
    const lines = last.newText.split("\n");
    const line = last.range.start.line + shift + lines.length - 1;
    const base = lines.length === 1 ? last.range.start.character : 0;
    return new vscode.Position(line, base + lines.at(-1).length);
  }

  function moveCursor(editor, position) {
    editor.selection = new vscode.Selection(position, position);
    editor.revealRange(new vscode.Range(position, position), 2 /* InCenterIfOutsideViewport */);
  }

  async function jumpTo(target) {
    const fsPath = toFsPath(root, target.uri);
    const uri = target.uri.startsWith("untitled:")
      ? vscode.Uri.parse(target.uri)
      : vscode.Uri.file(fsPath);
    const document = await vscode.workspace.openTextDocument(uri);
    const editor = await vscode.window.showTextDocument(document);
    moveCursor(editor, toEditorPosition(document, target.position));
    return editor;
  }

  async function acceptOrJump() {
    const editor = vscode.window.activeTextEditor;
    if (!shown || !editor) return null;
    const { pred, document, version, edits } = shown;
    if (editor.document !== document || document.version !== version) {
      clearShown({ outcome: "ignored" });
      return null;
    }

    if (pred.action.kind === "jump") {
      clearShown();
      client.notify("pointer/feedback", { id: pred.id, outcome: "accepted" });
      return predictAndShow(await jumpTo(pred.action.target), "automatic");
    }

    const start = sortEditsDescending(edits).at(-1).range.start;
    if (!isOnScreen(editor, start.line)) {
      moveCursor(editor, start);
      show(pred, document, start);
      return pred;
    }
    clearShown();
    if (!(await applyEdits(editor, edits))) return null;
    moveCursor(editor, endOfEdits(edits));
    client.notify("pointer/feedback", { id: pred.id, outcome: "accepted" });
    return continueFrom(editor);
  }

  async function didAcceptInline(predId, otherEdits, ghost) {
    const editor = vscode.window.activeTextEditor;
    clearShown();
    if (editor && otherEdits.length > 0) {
      // These were measured before VS Code inserted the ghost text above or below them.
      const grown = ghost.newText.split("\n").length - 1;
      const moved = otherEdits.map((e) => {
        if (e.range.start.line <= ghost.range.start.line) return e;
        const down = (p) => new vscode.Position(p.line + grown, p.character);
        return { ...e, range: new vscode.Range(down(e.range.start), down(e.range.end)) };
      });
      await applyEdits(editor, moved);
    }
    client.notify("pointer/feedback", { id: predId, outcome: "accepted" });
    return editor ? continueFrom(editor) : null;
  }

  async function acceptPart(granularity) {
    const editor = vscode.window.activeTextEditor;
    if (!shown || !editor) return null;
    const { pred, document, version } = shown;
    const isOutdated = () => editor.document !== document || document.version !== version;
    if (isOutdated()) return null;
    const res = await client.request("pointer/partialAccept", { id: pred.id, granularity });
    if (!res?.accepted_edit || isOutdated()) return null;
    const accepted = toEditorEdits(document, [res.accepted_edit]);
    const rest = res.remaining_prediction;
    clearShown();
    // VS Code asks again as soon as the text changes; answer that with what is left.
    followUp = { document, version: version + 1, pred: Promise.resolve(rest) };
    if (!(await applyEdits(editor, accepted))) return null;
    moveCursor(editor, endOfEdits(accepted));
    if (rest) show(rest, document, editor.selection.active);
    else await continueFrom(editor);
    return res;
  }

  const provider = {
    async provideInlineCompletionItems(document, position, inlineContext, token) {
      if (!isEnabledFor(document) || !client.running) return { items: [] };
      const isFollowUp = followUp?.document === document && followUp.version === document.version;
      const invoked = vscode.InlineCompletionTriggerKind.Invoke;
      const pred = await (isFollowUp
        ? followUp.pred
        : predict(
            document,
            position,
            inlineContext?.triggerKind === invoked ? "explicit" : "automatic",
            token
          ));
      if (token?.isCancellationRequested) return { items: [] };
      return { items: show(pred, document, position) };
    },
  };

  // --- Lifecycle -------------------------------------------------------------------------------

  function readSettings() {
    const cfg = vscode.workspace.getConfiguration("pointer");
    settings = {
      daemonPath: cfg.get("daemonPath") || "pointerd",
      backend: cfg.get("backend") || undefined,
      configPath: cfg.get("configPath") || undefined,
      calibratorPath: cfg.get("calibratorPath") || undefined,
      enabled: cfg.get("enabled") ?? true,
      disabledLanguages: cfg.get("disabledLanguages") ?? [],
      disabledFiles: cfg.get("disabledFiles") ?? [],
      predictOnCursorMove: cfg.get("predictOnCursorMove") ?? true,
    };
  }

  async function connect() {
    client.start();
    const init = await client.request("pointer/initialize", {
      workspace_root: root,
      config_path: settings.configPath,
      calibrator_path: settings.calibratorPath,
      backend: settings.backend,
    });
    backendName = init.active_backend;
    setProblem(null);
    for (const document of vscode.workspace.textDocuments) openDocument(document);
    if (init.untrusted_config) void offerProjectConfig(init.untrusted_config);
  }

  /** A project can bring settings that run programs, so the user sees what they do and decides. */
  async function offerProjectConfig({ path: file, effects }) {
    const look = "See What They Do";
    const use = "Use Them";
    const question = "This project has its own Pointer settings, which are not in use.";
    if ((await vscode.window.showWarningMessage(question, look)) !== look) return;
    const detail = `${file}\n\nThey can:\n${effects.map((effect) => `• ${effect}`).join("\n")}`;
    const title = "Use this project's Pointer settings?";
    if ((await vscode.window.showWarningMessage(title, { modal: true, detail }, use)) !== use) return;
    try {
      const init = await client.request("pointer/trustConfig", { backend: settings.backend });
      backendName = init.active_backend;
      renderStatus();
    } catch (err) {
      setProblem(err.message);
    }
  }

  async function handleExit(reason) {
    clearShown();
    setProblem(`${reason}. Check the "pointer.daemonPath" setting.`);
    const wait = RESTART_DELAYS_MS[restarts++];
    if (wait === undefined) {
      vscode.window.showWarningMessage(`Pointer stopped: ${reason}. Check "pointer.daemonPath".`);
      return;
    }
    await delay(wait);
    if (client) await connect().catch((err) => setProblem(err.message));
  }

  function cursorMoved(editor) {
    clearTimeout(restTimer);
    const { document } = editor;
    client.notify("pointer/didMoveCursor", {
      uri: keyOf(document.uri),
      position: toDaemonPosition(document, editor.selection.active),
    });
    const line = editor.selection.active.line;
    const isStale = shown && document.version === shown.version && line !== shown.cursorLine;
    if (isStale) clearShown({ outcome: "ignored" });
    const inSession = Date.now() - lastEditAt < EDIT_SESSION_MS;
    if (!settings.predictOnCursorMove || shown || !inSession || !editor.selection.isEmpty) return;
    const { version } = document;
    restTimer = setTimeout(() => {
      // Typing also moves the cursor, but VS Code already asks for that itself.
      const isTyping = Date.now() - lastEditAt < CURSOR_REST_MS * 2;
      if (!shown && !isTyping && document.version === version) predictAndShow(editor, "cursor_move");
    }, CURSOR_REST_MS);
  }

  async function activate(context) {
    readSettings();
    root = vscode.workspace.workspaceFolders?.[0]?.uri?.fsPath;
    const output = vscode.window.createOutputChannel("Pointer");
    const color = (id) => new vscode.ThemeColor(id);
    decorations = {
      removed: vscode.window.createTextEditorDecorationType({
        backgroundColor: color("diffEditor.removedTextBackground"),
      }),
      added: vscode.window.createTextEditorDecorationType({
        after: { color: color("editorGhostText.foreground"), backgroundColor: color("diffEditor.insertedTextBackground") },
      }),
      hint: vscode.window.createTextEditorDecorationType({
        after: { color: color("editorGhostText.foreground"), fontStyle: "italic" },
      }),
    };
    statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);

    client = new PointerClient(settings.daemonPath, ["--stdio"], {
      cwd: root,
      onStderr: (text) => output.append(text),
      onExit: handleExit,
    });

    const tracked = (editor) => editor && isTracked(editor.document);
    const command = (name, fn) => vscode.commands.registerCommand(name, fn);
    const rpc = (name, method, toParams = () => ({})) =>
      command(name, async (...args) => client.request(method, toParams(...args)));
    const report = (name, method) =>
      command(name, async () => {
        const result = await client.request(method, {});
        output.appendLine(`${name}\n${JSON.stringify(result, null, 2)}`);
        output.show(true);
        return result;
      });

    context.subscriptions.push(
      output,
      statusBarItem,
      ...Object.values(decorations),
      vscode.workspace.onDidOpenTextDocument(openDocument),
      vscode.workspace.onDidCloseTextDocument((document) => {
        if (isTracked(document)) client.notify("pointer/didClose", { uri: keyOf(document.uri) });
      }),
      vscode.workspace.onDidChangeTextDocument(({ document, contentChanges }) => {
        if (!isTracked(document) || contentChanges.length === 0) return;
        if (!applyingEdit) lastEditAt = Date.now();
        if (shown?.document === document) {
          // Offsets are stale now. Ghost text redraws itself through the provider.
          for (const editor of vscode.window.visibleTextEditors) {
            for (const type of Object.values(decorations)) editor.setDecorations(type, []);
          }
          setContext("pointer.hasJumpOrMultiEdit", false);
        }
        client.notify("pointer/didChange", {
          uri: keyOf(document.uri),
          text: document.getText(),
          version: document.version,
        });
      }),
      vscode.workspace.onDidSaveTextDocument((document) => {
        if (isTracked(document)) client.notify("pointer/didSave", { uri: keyOf(document.uri) });
      }),
      vscode.workspace.onDidChangeConfiguration((event) => {
        if (!event.affectsConfiguration("pointer")) return;
        readSettings();
        if (!settings.enabled) clearShown();
        renderStatus();
      }),
      vscode.window.onDidChangeTextEditorSelection(({ textEditor }) => {
        if (tracked(textEditor)) cursorMoved(textEditor);
      }),
      vscode.window.onDidChangeTextEditorVisibleRanges(({ textEditor, visibleRanges }) => {
        if (!tracked(textEditor) || visibleRanges.length === 0) return;
        client.notify("pointer/didView", {
          uri: keyOf(textEditor.document.uri),
          start_line: visibleRanges[0].start.line,
          end_line: visibleRanges[0].end.line + 1,
        });
      }),
      vscode.languages.onDidChangeDiagnostics(({ uris }) => uris.forEach(sendDiagnostics)),
      vscode.languages.registerInlineCompletionItemProvider({ pattern: "**" }, provider),

      command("pointer._didAcceptInline", didAcceptInline),
      command("pointer.acceptOrJump", acceptOrJump),
      command("pointer.acceptWord", () => acceptPart("word")),
      command("pointer.acceptLine", () => acceptPart("line")),
      command("pointer.dismiss", () => {
        clearShown({ outcome: "rejected" });
        return vscode.commands.executeCommand("editor.action.inlineSuggest.hide");
      }),
      command("pointer.trigger", async () => {
        const editor = vscode.window.activeTextEditor;
        return editor ? predictAndShow(editor, "explicit") : null;
      }),
      command("pointer.toggle", () => {
        settings.enabled = !settings.enabled;
        clearShown();
      }),
      command("pointer.switchBackend", async (name) => {
        let target = name;
        if (!target) {
          const st = await client.request("pointer/status", {});
          target = await vscode.window.showQuickPick(st.available_backends, {
            placeHolder: `Active: ${st.status.active_backend}. Pick a Pointer backend`,
          });
        }
        if (!target) return null;
        const res = await client.request("pointer/switchBackend", { name: target });
        backendName = res.active_backend;
        setProblem(null);
        return res;
      }),
      rpc("pointer.prefetch", "pointer/prefetch"),
      rpc("pointer.configure", "pointer/configure", (patch) => patch ?? {}),
      report("pointer.doctor", "pointer/doctor"),
      report("pointer.status", "pointer/status"),
      report("pointer.stats", "pointer/telemetry"),
      rpc("pointer.exportTrajectories", "pointer/exportTrajectories", (out) => ({ path: out })),
      command("pointer.didYank", (uri, text) => client.notify("pointer/didYank", { uri, text }))
    );

    renderStatus();
    await connect().catch((err) => setProblem(err.message));
    return {
      client,
      provider,
      getActivePrediction: () => shown?.pred ?? null,
      getStatusBarText: () => statusBarItem.text,
    };
  }

  async function deactivate() {
    clearTimeout(restTimer);
    const stopping = client;
    client = null;
    await stopping?.stop();
  }

  return { activate, deactivate };
}
