import path from "node:path";
import { PointerClient } from "./client.mjs";
import { createGoalChat } from "./chat.mjs";
import { createGoal } from "./goal.mjs";
import { askForKey, chooseModel, findDaemon, keyOfModel, modelLabel, storedKeys } from "./setup.mjs";
import {
  describeEdit,
  inWholeWords,
  isGhostText,
  placeOf,
  shorten,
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
const LOOK_UP_AFTER_MS = 150;
/** A language server reports file after file, and mistakes while a line is still being typed. */
const ERRORS_REST_MS = 200;
const TYPING_REST_MS = 600;
const SAY_WRITING_AFTER_MS = 300;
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
  let isReady = true;
  let context = null;
  let problem = null;
  let decorations = null;
  let restarts = 0;
  let restTimer = null;
  let lookUpTimer = null;
  let errorsTimer = null;
  let asking = 0;
  let lastEditAt = 0;
  let applyingEdit = false;
  let isJumping = false;

  /** The files that Tab has created and that are still open, with the folders that it made for them. */
  const created = new Map();
  /** Whether the user themselves had a document saved, not the editor. */
  const savedByHand = new WeakMap();
  /** What is on screen: `{ pred, document, version, edits, cursorLine }`. */
  let shown = null;
  /** The follow-up request made after accepting, shared with VS Code's own request. */
  let followUp = null;
  /** Set while the next step is on its way after an accept that is known to have one. */
  let nextStep = null;

  // --- Projects --------------------------------------------------------------------------------

  /**
   * A window can hold several folders, and each is a project with its own files, settings and goal.
   * The daemon knows one at a time: the one that the user last worked in.
   */
  const offeredConfigOf = new Set();
  const hasSeveral = () => (vscode.workspace.workspaceFolders?.length ?? 0) > 1;

  /** From the message to the daemon on, files go by the names that they have in the new folder. */
  async function enterFolder(folder) {
    if (!folder || folder === root || !client?.running) return;
    clearShown({ outcome: "ignored" });
    root = folder;
    const now = await client.request("pointer/changeProject", { workspace_root: folder, backend: settings.backend });
    if (root !== folder) return;
    backendName = now.active_backend;
    goal.take(now.goal);
    renderStatus();
    void chat.projectChanged();
    if (now.untrusted_config && !offeredConfigOf.has(folder)) void offerProjectConfig(now.untrusted_config);
  }

  async function enterProjectOf(document) {
    if (!hasSeveral() || document?.uri.scheme !== "file") return;
    await enterFolder(vscode.workspace.getWorkspaceFolder(document.uri)?.uri.fsPath).catch((err) => setProblem(err.message));
  }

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

  /**
   * Ask the language server what the names around the cursor are, and tell the daemon, so that the
   * model knows the fields of a variable whose type nobody wrote down.
   */
  async function lookUpNames(document, position) {
    if (!isEnabledFor(document) || !client.running) return;
    const { version, uri } = document;
    const params = { uri: keyOf(uri), position: toDaemonPosition(document, position) };
    const names = await client.request("pointer/unresolved", params).catch(() => []);
    const ask = async (kind, at) => {
      const found = await vscode.commands.executeCommand(`vscode.execute${kind}Provider`, uri, at);
      return Array.isArray(found) ? found[0] : undefined;
    };
    await Promise.all(
      names.map(async ({ name, position: place, is_call }) => {
        if (document.version !== version) return;
        const at = toEditorPosition(document, place);
        // The type of a variable, but the function itself when it is called.
        const found = (!is_call && (await ask("TypeDefinition", at))) || (await ask("Definition", at));
        const target = found?.targetUri ?? found?.uri;
        if (target?.scheme !== "file") return;
        const { start } = found.targetSelectionRange ?? found.targetRange ?? found.range;
        client.notify("pointer/didResolve", { uri: keyOf(document.uri), name, path: target.fsPath, line: start.line });
      })
    ).catch(() => {}); // A language server that fails is no reason to bother anyone.
  }

  function lookUpSoon(document, position) {
    clearTimeout(lookUpTimer);
    lookUpTimer = setTimeout(() => lookUpNames(document, position), LOOK_UP_AFTER_MS);
  }

  // --- The goal --------------------------------------------------------------------------------

  const goal = createGoal(vscode, {
    request: (method, params) => client.request(method, params),
    changed: () => renderStatus(),
    project: () => (hasSeveral() ? root : ""),
    enter: enterFolder,
  });

  const isBlank = (document) => !document.getText().trim();

  async function setGoal() {
    if (!client.running) return offerDaemon("it isn't running");
    await enterProjectOf(vscode.window.activeTextEditor?.document);
    try {
      if (!(await goal.ask())) return null;
    } catch (err) {
      return vscode.window.showWarningMessage(`Pointer: ${err.message}`);
    }
    return startOnGoal();
  }

  /** The goal is set, so on to the code. */
  async function startOnGoal() {
    // The chat may be what is active.
    const beside = vscode.window.visibleTextEditors.find((other) => isTracked(other.document));
    const editor = vscode.window.activeTextEditor ?? beside;
    if (editor && isTracked(editor.document)) {
      if (editor !== vscode.window.activeTextEditor) await vscode.window.showTextDocument(editor.document, editor.viewColumn);
      // Someone who came here from the status bar would press Tab there.
      await vscode.commands.executeCommand("workbench.action.focusActiveEditorGroup");
      vscode.window.setStatusBarMessage("Pointer: suggestions go by your goal now", 4000);
      return isBlank(editor.document) ? writeFirstDraft(editor) : null;
    }
    const make = "New File…";
    const how = "Suggestions go by your goal now. Make a file, such as main.go, and Tab writes a first version of it.";
    if ((await vscode.window.showInformationMessage(how, make)) !== make) return null;
    return vscode.commands.executeCommand("explorer.newFile");
  }

  /** Every model of every provider that can be used now. The daemon asks them, which takes a moment. */
  const offeredModels = () => client.request("pointer/models", {});

  const chatModels = () => client.request("pointer/chatModels", { backend: settings.chatBackend });

  const chat = createGoalChat(vscode, {
    request: (method, params) => client.request(method, params),
    async model() {
      const { active } = await chatModels();
      return active ? { backend: active, label: modelLabel(active) } : {};
    },
    async chooseModel() {
      const { active, available } = await chatModels();
      const title = "Which model should you work out the goal with? A bigger one can take its time here.";
      const keys = async () => JSON.stringify(await storedKeys(context.secrets));
      const before = await keys();
      const offered = offeredModels().then(({ providers }) => ({
        providers: providers.map((provider) => ({ ...provider, models: provider.models.filter((model) => model.can_chat) })),
      }));
      const backend = await chooseModel(vscode, { available, active, offered, secrets: context.secrets, title });
      if (!backend) return false;
      settings.chatBackend = backend;
      await vscode.workspace.getConfiguration("pointer").update("chatBackend", backend, true);
      // The daemon reads its keys when it starts.
      if ((await keys()) !== before) await restart();
      return true;
    },
    goalNow: () => goal.text(),
    project: () => root,
    async use(text) {
      await goal.set(text);
      void startOnGoal();
    },
  });

  async function openChat() {
    if (!client.running) return offerDaemon("it isn't running");
    await enterProjectOf(vscode.window.activeTextEditor?.document);
    await goal.refresh();
    return chat.open();
  }

  /** A file with nothing in it is there to be written, and the goal says what for. */
  async function writeFirstDraft(editor) {
    if (!editor || !client?.running || !isReady) return null;
    if (!isEnabledFor(editor.document) || !isBlank(editor.document)) return null;
    await enterProjectOf(editor.document);
    if (!goal.text() || vscode.window.activeTextEditor !== editor || !isBlank(editor.document)) return null;
    return predictAndShow(editor, "automatic");
  }

  // --- What the user sees ----------------------------------------------------------------------

  function setContext(key, value) {
    vscode.commands.executeCommand("setContext", key, value);
  }

  function renderStatus() {
    if (!statusBarItem) return;
    const action = shown?.pred.action;
    const jump = action?.kind === "jump" ? action.target : null;
    const model = modelLabel(backendName);
    const about = [problem ?? jump?.reason ?? `Suggestions from ${model}`, goal.text() && `Goal: ${shorten(goal.text())}`];
    statusBarItem.tooltip = [...about, "Click for options"].filter(Boolean).join("\n");
    const language = vscode.window.activeTextEditor?.document.languageId;
    const isOff = !settings.enabled || settings.disabledLanguages.includes(language);
    if (isOff) statusBarItem.text = "$(circle-slash) Pointer";
    else if (!isReady) statusBarItem.text = `$(warning) Pointer: ${problem ? "model not working" : "choose a model"}`;
    else if (problem) statusBarItem.text = "$(warning) Pointer";
    else if (jump) statusBarItem.text = `$(arrow-right) Tab -> ${placeOf(jump)}`;
    else if (action?.next_jump) {
      statusBarItem.text = `$(sparkle) Pointer (${model}) · next: ${placeOf(action.next_jump)}`;
    } else statusBarItem.text = `$(sparkle) Pointer (${model})`;
    statusBarItem.show();
  }

  function setProblem(message) {
    if (problem === message) return;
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
    const withinLine = new Map();
    const others = [];
    for (const edit of edits) {
      const { start, end } = edit.range;
      if (start.line !== end.line || edit.newText.includes("\n")) others.push(edit);
      else withinLine.set(start.line, [...(withinLine.get(start.line) ?? []), edit]);
    }
    // A change within a line is drawn where it happens, with what it replaces struck out.
    for (const [line, changes] of withinLine) {
      for (const { from, to, newText } of inWholeWords(lineText(editor.document, line), changes)) {
        const range = new vscode.Range(new vscode.Position(line, from), new vscode.Position(line, to));
        if (from !== to) removed.push({ range });
        const contentText = newText.replaceAll(" ", "\u00a0");
        const after = new vscode.Range(range.end, range.end);
        if (newText) added.push({ range: after, renderOptions: { after: { contentText } } });
      }
    }
    for (const edit of others) {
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

  function drawHint(editor, text, sign = "⇥ ") {
    const line = editor.selection.active.line;
    const eol = new vscode.Position(line, lineText(editor.document, line).length);
    editor.setDecorations(decorations.hint, [
      { range: new vscode.Range(eol, eol), renderOptions: { after: { contentText: `  ${sign}${text}` } } },
    ]);
  }

  function drawJump(editor, target) {
    drawHint(editor, `Tab -> ${placeOf(target)}${target.reason ? ` (${shorten(target.reason)})` : ""}`);
    renderStatus();
  }

  function isSameJump(pred, document) {
    const [now, next] = [shown?.pred.action, pred?.action];
    if (now?.kind !== "jump" || next?.kind !== "jump" || shown.version !== document.version) return false;
    return now.target.uri === next.target.uri && now.target.position.line === next.target.position.line;
  }

  /** Put a prediction on screen. Returns the items VS Code should draw as ghost text. */
  function show(pred, document, cursor) {
    const editor = vscode.window.activeTextEditor;
    if (isSameJump(pred, document) && editor?.document === document) {
      // Taking it down for a moment would let a Tab through to the text.
      if (shown.pred.id !== pred.id) client.notify("pointer/feedback", { id: shown.pred.id, outcome: "ignored" });
      shown.pred = pred;
      drawJump(editor, pred.action.target);
      return [];
    }
    const superseded = shown && shown.pred.id !== pred?.id;
    clearShown({ outcome: superseded ? "ignored" : undefined });
    const { action } = pred ?? {};
    if (!action || action.kind === "keep" || editor?.document !== document) return [];

    if (action.kind === "jump") {
      shown = { pred, document, version: document.version, edits: [], cursorLine: cursor.line };
      setContext("pointer.hasPrediction", true);
      setContext("pointer.hasJumpOrMultiEdit", true);
      drawJump(editor, action.target);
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
      if (!ghost?.newText.includes("\n")) drawHint(editor, `next: ${placeOf(action.next_jump)}`);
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
          arguments: [pred.id, drawn, ghost, hasNext(pred)],
        },
      },
    ];
  }

  // --- Requests --------------------------------------------------------------------------------

  async function predict(document, position, trigger, token = null) {
    if (hasSeveral()) await enterProjectOf(document);
    asking += 1;
    try {
      const pred = await client.requestWithCancel(
        "pointer/predict",
        { uri: keyOf(document.uri), position: toDaemonPosition(document, position), trigger },
        token
      );
      if (!isReady) {
        isReady = true;
        renderStatus();
      }
      setProblem(null);
      return pred;
    } catch (err) {
      if (client.running) setProblem(err.problem ? `${err.problem}\n${err.message}` : err.message);
      return null;
    } finally {
      asking -= 1;
    }
  }

  /** A whole file takes a model several seconds. Say what is going on, unless it is there at once. */
  function sayIfWriting(editor) {
    const { document } = editor;
    const { version } = document;
    const isWanted = goal.text() || created.has(String(document.uri));
    if (!isWanted || !isBlank(document)) return () => {};
    const draws = () => !shown && document.version === version && vscode.window.activeTextEditor === editor;
    const timer = setTimeout(() => {
      if (draws()) drawHint(editor, `Pointer is writing ${path.basename(document.uri.fsPath)}…`, "");
    }, SAY_WRITING_AFTER_MS);
    return () => {
      clearTimeout(timer);
      if (!shown) editor.setDecorations(decorations.hint, []);
    };
  }

  /** Ask for a prediction and draw it, unless the user has moved on by the time it arrives. */
  async function predictAndShow(editor, trigger, { mayMove = false } = {}) {
    const { document } = editor;
    if (!isEnabledFor(document)) return null;
    const { version } = document;
    let cursor = editor.selection.active;
    const done = sayIfWriting(editor);
    const pred = await predict(document, cursor, trigger).finally(done);
    const now = editor.selection.active;
    if (document.version !== version || now.line !== cursor.line || now.character !== cursor.character) {
      return null;
    }
    const { action } = pred ?? {};
    if (trigger === "diagnostics" && shown && (shown.pred.action.kind !== "jump" || action?.kind !== "jump")) {
      // With no other place to go to, the reason to go to this one is gone.
      if (shown.pred.action.kind === "jump" && action) clearShown({ outcome: "ignored" });
      return null;
    }
    if (mayMove && action?.kind === "edit" && action.uri === keyOf(document.uri)) {
      // New text is best read where it goes, and that takes the cursor being there.
      const [first] = toEditorEdits(document, action.edits);
      if (first?.range.isEmpty) moveCursor(editor, (cursor = first.range.start));
    }
    draw(pred, document, cursor);
    return pred;
  }

  /** Show a prediction that VS Code did not ask for. */
  function draw(pred, document, cursor) {
    show(pred, document, cursor);
    // The stable API only draws ghost text that VS Code itself asked for.
    if (!shown || isShownByUs()) return;
    followUp = { document, version: document.version, pred: Promise.resolve(pred) };
    vscode.commands.executeCommand("editor.action.inlineSuggest.trigger");
  }

  /**
   * Errors arrive well after the last key and the answer to it. When there was nothing to suggest,
   * they may show where to go next, or a better place than the one on offer.
   */
  function errorsChanged() {
    clearTimeout(errorsTimer);
    const sinceEdit = Date.now() - lastEditAt;
    if (sinceEdit > EDIT_SESSION_MS) return;
    errorsTimer = setTimeout(() => {
      if (asking > 0) return errorsChanged();
      const editor = vscode.window.activeTextEditor;
      if ((shown && shown.pred.action.kind !== "jump") || !client?.running || !isReady || !editor?.selection.isEmpty) return;
      void predictAndShow(editor, "diagnostics");
    }, Math.max(ERRORS_REST_MS, TYPING_REST_MS - sinceEdit));
  }

  /** Go to the next thing that the code uses and nobody has written yet. */
  async function goToMissing() {
    const editor = vscode.window.activeTextEditor;
    if (!editor || !isTracked(editor.document)) return null;
    // Where the cursor is at the place for it already, this is the code itself.
    const pred = await predictAndShow(editor, "missing");
    if (pred?.action.kind === "keep") {
      vscode.window.setStatusBarMessage("Pointer: everything that your open files use is there", 4000);
    }
    if (pred?.action.kind !== "jump") return pred;
    clearShown();
    client.notify("pointer/feedback", { id: pred.id, outcome: "accepted" });
    return predictAndShow(await jumpTo(pred.action.target), "automatic", { mayMove: true });
  }

  /** Someone who asks for a suggestion gets an answer, even when there is none. */
  async function askForSuggestion() {
    const editor = vscode.window.activeTextEditor;
    if (!editor) return null;
    const say = (text) => void vscode.window.setStatusBarMessage(`Pointer: ${text}`, 4000);
    const { document } = editor;
    if (!settings.enabled) say("suggestions are off");
    else if (!isTracked(document)) say("this file is never sent to a model");
    else if (!isEnabledFor(document)) say(`suggestions are off for ${document.languageId}`);
    else {
      const asking = vscode.window.setStatusBarMessage("$(loading~spin) Pointer is thinking…");
      const pred = await predictAndShow(editor, "explicit").finally(() => asking.dispose());
      if (pred?.action.kind === "keep") say("no suggestion here");
      else if (problem) say(problem.split("\n")[0]);
      return pred;
    }
    return null;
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

  const hasNext = (pred) => Boolean(pred.action.next_jump || pred.has_more);

  /** After an accept, look for the next step at once, and let VS Code's own request share it. */
  function continueFrom(editor, { hasNext = false, apply = async () => true } = {}) {
    // A quick second Tab is meant for the next step, and must not type a tab.
    if (hasNext) setContext("pointer.hasJumpOrMultiEdit", true);
    const step = apply().then((isDone) => (isDone ? lookForNext(editor) : null)).finally(() => {
      if (nextStep !== step) return;
      nextStep = null;
      if (!shown) setContext("pointer.hasJumpOrMultiEdit", false);
    });
    nextStep = hasNext ? step : null;
    return step;
  }

  function lookForNext(editor) {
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

  const exists = (uri) => vscode.workspace.fs.stat(uri).then(() => true, () => false);

  /** Create an empty file. Closing it while it is still empty takes it away again. */
  async function createFile(uri) {
    const folders = [];
    for (let at = path.dirname(uri.fsPath); !(await exists(vscode.Uri.file(at))); at = path.dirname(at)) folders.push(at);
    const edit = new vscode.WorkspaceEdit();
    edit.createFile(uri, { ignoreIfExists: true });
    if (await vscode.workspace.applyEdit(edit)) created.set(String(uri), folders);
  }

  /** A file that we made and nobody wrote anything in is only in the way. So are its folders. */
  async function removeIfUnused(uri) {
    const folders = created.get(String(uri));
    if (!folders) return;
    created.delete(String(uri));
    const document = vscode.workspace.textDocuments.find((d) => String(d.uri) === String(uri));
    if (document?.getText().trim()) return;
    // VS Code holds on to a document for a while after its tab has gone.
    client.notify("pointer/didClose", { uri: keyOf(uri) });
    if ((await vscode.workspace.fs.stat(uri)).size > 0) return;
    await vscode.workspace.fs.delete(uri);
    // This refuses to take away a folder with something in it.
    for (const folder of folders) await vscode.workspace.fs.delete(vscode.Uri.file(folder), { recursive: false });
  }

  async function jumpTo(target) {
    isJumping = true;
    try {
      return await openAt(target);
    } finally {
      isJumping = false;
    }
  }

  async function openAt(target) {
    const fsPath = toFsPath(root, target.uri);
    const uri = target.uri.startsWith("untitled:")
      ? vscode.Uri.parse(target.uri)
      : vscode.Uri.file(fsPath);
    if (target.is_new) await createFile(uri);
    const document = await vscode.workspace.openTextDocument(uri);
    const editor = await vscode.window.showTextDocument(document, { preview: !target.is_new });
    if (target.is_new) openDocument(document); // It may be one that VS Code still had.
    moveCursor(editor, toEditorPosition(document, target.position));
    return editor;
  }

  async function acceptOrJump() {
    const editor = vscode.window.activeTextEditor;
    if (nextStep && !shown) {
      await nextStep;
      if (!shown) return vscode.commands.executeCommand("tab");
    }
    if (!shown || !editor) return null;
    const { pred, document, version, edits } = shown;
    if (editor.document !== document || document.version !== version) {
      clearShown({ outcome: "ignored" });
      return null;
    }

    if (pred.action.kind === "jump") {
      clearShown();
      client.notify("pointer/feedback", { id: pred.id, outcome: "accepted" });
      return predictAndShow(await jumpTo(pred.action.target), "automatic", { mayMove: true });
    }

    const start = sortEditsDescending(edits).at(-1).range.start;
    if (!isOnScreen(editor, start.line)) {
      moveCursor(editor, start);
      draw(pred, document, start);
      return pred;
    }
    clearShown();
    const apply = async () => {
      if (!(await applyEdits(editor, edits))) return false;
      moveCursor(editor, endOfEdits(edits));
      client.notify("pointer/feedback", { id: pred.id, outcome: "accepted" });
      return true;
    };
    return continueFrom(editor, { hasNext: hasNext(pred), apply });
  }

  async function didAcceptInline(predId, otherEdits, ghost, isNotLast) {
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
    return editor ? continueFrom(editor, { hasNext: isNotLast }) : null;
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
      daemonPath: cfg.get("daemonPath") || findDaemon(),
      backend: cfg.get("backend") || undefined,
      chatBackend: cfg.get("chatBackend") || undefined,
      configPath: cfg.get("configPath") || undefined,
      calibratorPath: cfg.get("calibratorPath") || undefined,
      enabled: cfg.get("enabled") ?? true,
      disabledLanguages: cfg.get("disabledLanguages") ?? [],
      disabledFiles: cfg.get("disabledFiles") ?? [],
      predictOnCursorMove: cfg.get("predictOnCursorMove") ?? true,
    };
  }

  async function connect() {
    client.command = settings.daemonPath;
    client.options.env = { ...process.env, ...(await storedKeys(context.secrets)) };
    client.start();
    const init = await client.request("pointer/initialize", {
      workspace_root: root,
      ignored_files: settings.disabledFiles,
      config_path: settings.configPath,
      calibrator_path: settings.calibratorPath,
      backend: settings.backend,
    });
    backendName = init.active_backend;
    goal.take(init.goal);
    setProblem(null);
    renderStatus();
    for (const document of vscode.workspace.textDocuments) openDocument(document);
    if (init.untrusted_config) void offerProjectConfig(init.untrusted_config);
    else void checkModel().then(() => goal.askIfStill(context.globalState));
  }

  async function restart() {
    clearShown();
    await client.stop();
    await connect();
  }

  /** Before the first suggestion fails, see whether there is a model at all. */
  async function checkModel() {
    const report = await client.request("pointer/doctor", {}).catch(() => null);
    const active = report?.backends?.find((backend) => backend.active);
    if (!active) return;
    isReady = active.ready;
    renderStatus();
    const asked = "pointer.offeredSetUp";
    if (isReady || context.globalState?.get(asked)) return;
    await context.globalState?.update(asked, true);
    const choose = "Choose a Model";
    const question = "Pointer needs a model before it can suggest anything.";
    if ((await vscode.window.showInformationMessage(question, choose)) === choose) await setUp();
  }

  /** Pick a model, start using it, and show that it works. */
  async function setUp() {
    if (!client.running) return offerDaemon("it isn't running");
    const backend = await pickModel();
    return backend ? useModel(backend) : null;
  }

  async function pickModel() {
    const { available_backends: available } = await client.request("pointer/status", {});
    return chooseModel(vscode, { available, active: backendName, offered: offeredModels(), secrets: context.secrets });
  }

  async function useModel(backend) {
    await vscode.workspace.getConfiguration("pointer").update("backend", backend, true);
    settings.backend = backend;
    // The daemon reads its keys when it starts.
    await restart();
    return tryModel();
  }

  async function tryModel() {
    const label = modelLabel(backendName);
    const result = await vscode.window.withProgress(
      { location: 15 /* Notification */, title: `Pointer: trying ${label}…` },
      () => client.request("pointer/test", {})
    );
    isReady = result.ok;
    setProblem(result.ok ? null : `${result.problem}\n${result.detail ?? ""}`.trim());
    renderStatus();
    if (result.ok) {
      const how = "Suggestions appear as you type. Tab accepts, Escape dismisses.";
      void vscode.window.showInformationMessage(`${label} works and answered in ${result.latency_ms} ms. ${how}`);
      return result;
    }
    const needsKey = keyOfModel(backendName);
    const buttons = ["Try Again", ...(needsKey ? ["Change Key"] : []), "Choose Another Model"];
    void vscode.window.showWarningMessage(`${label}: ${result.problem}`, ...buttons).then(async (button) => {
      if (button === "Try Again") await tryModel();
      else if (button === "Choose Another Model") await setUp();
      else if (button === "Change Key" && (await askForKey(vscode, needsKey, context.secrets))) {
        await useModel(backendName);
      }
    });
    return result;
  }

  /** The daemon can't be started: help find it. */
  async function offerDaemon(reason) {
    const find = "Find pointerd…";
    const question = `Pointer's own program, pointerd, can't be used: ${reason}. Build it with \`cargo build --release\`, or show me where it is.`;
    if ((await vscode.window.showWarningMessage(question, find)) !== find) return null;
    const [file] = (await vscode.window.showOpenDialog({ title: "Where is pointerd?", openLabel: "Use This" })) ?? [];
    if (!file) return null;
    await vscode.workspace.getConfiguration("pointer").update("daemonPath", file.fsPath, true);
    settings.daemonPath = file.fsPath;
    restarts = 0;
    return connect().catch((err) => setProblem(err.message));
  }

  /** Everything a click on the status bar offers. */
  async function openMenu() {
    const language = vscode.window.activeTextEditor?.document.languageId;
    const isLanguageOff = settings.disabledLanguages.includes(language);
    const config = vscode.workspace.getConfiguration("pointer");
    const languages = isLanguageOff
      ? settings.disabledLanguages.filter((id) => id !== language)
      : [...settings.disabledLanguages, language];
    const items = [
      { label: "$(target) Goal", description: shorten(goal.text()) || "say what you're building, and suggestions go by it", run: setGoal },
      { label: "$(comment-discussion) Work out the goal in a chat", description: "a model asks what is unclear and writes it down", run: openChat },
      { label: `$(sparkle) Change model`, description: modelLabel(backendName), run: setUp },
      { label: "$(arrow-right) Write what's missing", description: "go to the next thing your code uses that isn't there yet", run: goToMissing },
      { label: "$(play) Test the model", description: problem?.split("\n")[0], run: tryModel },
      { label: settings.enabled ? "$(circle-slash) Turn off" : "$(check) Turn on", run: toggle },
      language && {
        label: `$(${isLanguageOff ? "check" : "circle-slash"}) Turn ${isLanguageOff ? "on" : "off"} for ${language}`,
        run: () => config.update("disabledLanguages", languages, true),
      },
      { label: "$(graph) How it's doing", run: showStats },
      { label: "$(gear) Settings", run: () => vscode.commands.executeCommand("workbench.action.openSettings", "pointer.") },
    ].filter(Boolean);
    const picked = await vscode.window.showQuickPick(items, { title: "Pointer" });
    return picked?.run();
  }

  async function toggle() {
    settings.enabled = !settings.enabled;
    clearShown();
    await vscode.workspace.getConfiguration("pointer").update("enabled", settings.enabled, true);
  }

  async function showStats() {
    const stats = await client.request("pointer/telemetry", {});
    const judged = stats.accepted_count + stats.rejected_count;
    const lines = judged
      ? [
          `Accepted ${stats.accepted_count} of the ${judged} suggestions you accepted or dismissed.`,
          `Half of the model's answers took under ${stats.p50_latency_ms} ms, and 95% under ${stats.p95_latency_ms} ms.`,
          `${stats.speculative_cache_hits + stats.prefetch_hits} suggestions were there at once.`,
        ]
      : ["No suggestions accepted or dismissed yet."];
    void vscode.window.showInformationMessage(lines.join(" "));
    return stats;
  }

  /** A project can bring settings that run programs, so the user sees what they do and decides. */
  async function offerProjectConfig({ path: file, effects }) {
    offeredConfigOf.add(root);
    const look = "See What They Do";
    const use = "Use Them";
    const question = "This project has its own Pointer settings, which are not in use.";
    if ((await vscode.window.showWarningMessage(question, look)) !== look) return;
    const detail = `${file}\n\nThey can:\n${effects.map((effect) => `• ${effect}`).join("\n")}`;
    const title = "Use this project's Pointer settings?";
    if ((await vscode.window.showWarningMessage(title, { modal: true, detail }, use)) !== use) return;
    try {
      const init = await client.request("pointer/trustConfig", { path: file, backend: settings.backend });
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
    if (wait === undefined || /ENOENT|EACCES/.test(reason)) {
      await offerDaemon(/ENOENT/.test(reason) ? "it wasn't found" : reason);
      return;
    }
    await delay(wait);
    if (client) await connect().catch((err) => setProblem(err.message));
  }

  function cursorMoved(editor) {
    clearTimeout(restTimer);
    const { document } = editor;
    lookUpSoon(document, editor.selection.active);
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

  async function activate(extensionContext) {
    context = extensionContext;
    readSettings();
    const open = vscode.window.activeTextEditor?.document.uri;
    root = ((open && vscode.workspace.getWorkspaceFolder(open)) ?? vscode.workspace.workspaceFolders?.[0])?.uri.fsPath;
    const output = vscode.window.createOutputChannel("Pointer");
    const color = (id) => new vscode.ThemeColor(id);
    decorations = {
      removed: vscode.window.createTextEditorDecorationType({
        backgroundColor: color("diffEditor.removedTextBackground"),
        textDecoration: "line-through",
      }),
      added: vscode.window.createTextEditorDecorationType({
        after: { color: color("editorGhostText.foreground"), backgroundColor: color("diffEditor.insertedTextBackground") },
      }),
      hint: vscode.window.createTextEditorDecorationType({
        after: { color: color("editorGhostText.foreground"), fontStyle: "italic" },
      }),
    };
    statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
    statusBarItem.name = "Pointer";
    statusBarItem.command = "pointer.menu";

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
      goal.register(),
      ...Object.values(decorations),
      vscode.workspace.onDidOpenTextDocument(openDocument),
      vscode.workspace.onDidCloseTextDocument((document) => {
        if (isTracked(document)) client.notify("pointer/didClose", { uri: keyOf(document.uri) });
      }),
      vscode.window.tabGroups.onDidChangeTabs(({ closed }) => {
        // It may be gone already.
        for (const { input } of closed) if (input?.uri) void removeIfUnused(input.uri).catch(() => {});
      }),
      vscode.workspace.onDidChangeTextDocument(({ document, contentChanges }) => {
        if (!isTracked(document) || contentChanges.length === 0) return;
        if (!applyingEdit) lastEditAt = Date.now();
        void enterProjectOf(document);
        if (shown?.document === document && shown.pred.action.kind === "jump") {
          // Tab types again until there is an answer for the new text, so nothing may promise more.
          clearShown({ outcome: "ignored" });
        } else if (shown?.document === document) {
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
      vscode.workspace.onWillSaveTextDocument(({ document, reason }) => {
        savedByHand.set(document, reason === 1 /* Manual */);
      }),
      vscode.workspace.onDidSaveTextDocument((document) => {
        if (!isTracked(document)) return;
        const byHand = savedByHand.get(document) ?? true;
        client.notify("pointer/didSave", { uri: keyOf(document.uri), by_hand: byHand });
        // Tidying the code on the way takes what was on offer off the screen.
        if (byHand) errorsChanged();
        void goal.refresh();
      }),
      vscode.workspace.onDidChangeConfiguration((event) => {
        if (!event.affectsConfiguration("pointer")) return;
        const { disabledFiles } = settings;
        readSettings();
        if (String(disabledFiles) !== String(settings.disabledFiles) && client.running) {
          // So that the daemon forgets what it has read of them.
          void restart().catch((err) => setProblem(err.message));
        }
        if (!settings.enabled) clearShown();
        renderStatus();
      }),
      vscode.window.onDidChangeActiveTextEditor((editor) => {
        renderStatus();
        if (!isJumping) void writeFirstDraft(editor);
      }),
      vscode.window.onDidChangeWindowState(({ focused }) => {
        if (focused && client?.running) void goal.refresh();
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
      vscode.languages.onDidChangeDiagnostics(({ uris }) => {
        uris.forEach(sendDiagnostics);
        errorsChanged();
      }),
      vscode.languages.registerInlineCompletionItemProvider({ pattern: "**" }, provider),

      command("pointer._didAcceptInline", didAcceptInline),
      command("pointer.acceptOrJump", acceptOrJump),
      command("pointer.acceptWord", () => acceptPart("word")),
      command("pointer.acceptLine", () => acceptPart("line")),
      command("pointer.dismiss", () => {
        clearShown({ outcome: "rejected" });
        return vscode.commands.executeCommand("editor.action.inlineSuggest.hide");
      }),
      command("pointer.trigger", askForSuggestion),
      command("pointer.nextMissing", goToMissing),
      command("pointer.menu", openMenu),
      command("pointer.setGoal", setGoal),
      command("pointer.editGoal", async () => {
        await enterProjectOf(vscode.window.activeTextEditor?.document);
        return goal.edit();
      }),
      command("pointer.chat", openChat),
      command("pointer.setUp", setUp),
      command("pointer.testModel", tryModel),
      command("pointer.toggle", toggle),
      command("pointer.switchBackend", async (name) => {
        const target = name || (await pickModel());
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
      command("pointer.stats", showStats),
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
    clearTimeout(lookUpTimer);
    clearTimeout(errorsTimer);
    const stopping = client;
    client = null;
    await stopping?.stop();
  }

  return { activate, deactivate };
}
