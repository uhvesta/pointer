/**
 * A stand-in VS Code window for tests. It copies the parts of the API that decide whether a
 * suggestion is usable: typed `Uri`s, UTF-16 columns, the numeric trigger kinds, and the rule that
 * ghost text is drawn only on the cursor's line.
 */
import path from "node:path";
import { isGhostText } from "../src/text.mjs";

class Emitter {
  #listeners = new Set();
  event = (fn) => {
    this.#listeners.add(fn);
    return { dispose: () => this.#listeners.delete(fn) };
  };
  fire(value) {
    for (const fn of [...this.#listeners]) fn(value);
  }
}

class Position {
  constructor(line, character) {
    Object.assign(this, { line, character });
  }
}

class Range {
  constructor(start, end) {
    Object.assign(this, { start, end });
  }
  get isEmpty() {
    return this.start.line === this.end.line && this.start.character === this.end.character;
  }
}

class Selection extends Range {
  constructor(anchor, active) {
    super(anchor, active);
    Object.assign(this, { anchor, active });
  }
}

class Uri {
  constructor(scheme, fsPath) {
    Object.assign(this, { scheme, fsPath, path: fsPath });
  }
  static file = (p) => new Uri("file", p);
  static from = ({ scheme, path, query }) => Object.assign(new Uri(scheme, path), { query });
  static parse = (s) => new Uri(s.slice(0, s.indexOf(":")), s.slice(s.indexOf(":") + 1));
  toString() {
    return `${this.scheme}:${this.fsPath}`;
  }
}

function replaceRange(text, { start, end }, newText) {
  const lines = text.split("\n");
  const head = lines[start.line].slice(0, start.character);
  const tail = lines[end.line].slice(end.character);
  lines.splice(start.line, end.line - start.line + 1, ...`${head}${newText}${tail}`.split("\n"));
  return lines.join("\n");
}

export function createHost({ root, folders = [root], settings = {}, visibleLines = 40 }) {
  const events = Object.fromEntries(
    ["open", "close", "change", "willSave", "save", "config", "select", "visible", "active", "diagnostics", "tabs", "focus"].map((n) => [n, new Emitter()])
  );
  const documents = new Map();
  const diagnostics = new Map();
  const commands = new Map();
  const contextKeys = new Map();
  const warnings = [];
  let provider = null;
  let activeEditor = null;
  let ghost = null;
  let quickPick = null;
  let listed = [];
  let fileSystem = null;
  let statusBarItem = null;
  const panels = [];
  const pressed = [];
  const answers = new Map();
  const answerFor = (kind) => async (uri, position) => {
    const { text } = documents.get(String(uri)).lineAt(position.line);
    return answers.get(text.slice(position.character).match(/^\w+/)?.[0])?.[kind] ?? [];
  };
  const picks = [];
  const typed = [];
  const informed = [];
  const said = [];
  const answer = (messages, message, rest) => {
    messages.push(message);
    const options = typeof rest[0] === "object" ? rest.shift() : {};
    if (options.detail) messages.push(options.detail);
    return rest.includes(pressed[0]) ? pressed.shift() : undefined;
  };

  function addDocument(name, languageId, text, scheme = "file") {
    const uri = new Uri(scheme, path.isAbsolute(name) ? name : path.join(root, name));
    const document = {
      uri,
      languageId,
      version: 1,
      text,
      getText: () => document.text,
      get lineCount() {
        return document.text.split("\n").length;
      },
      lineAt: (line) => ({ text: document.text.split("\n")[line] }),
    };
    documents.set(String(uri), document);
    return document;
  }

  function change(document, text) {
    document.text = text;
    document.version += 1;
    events.change.fire({ document, contentChanges: [{ text }] });
  }

  function createEditor(document) {
    const decorations = new Map();
    let selection = new Selection(new Position(0, 0), new Position(0, 0));
    let top = 0;
    const editor = {
      document,
      get selection() {
        return selection;
      },
      set selection(value) {
        selection = value;
        events.select.fire({ textEditor: editor, selections: [value] });
      },
      get visibleRanges() {
        return [new Range(new Position(top, 0), new Position(top + visibleLines - 1, 0))];
      },
      revealRange(range) {
        if (range.start.line < top || range.start.line >= top + visibleLines) top = range.start.line;
      },
      setDecorations: (type, list) => decorations.set(type, list),
      /** Every label currently drawn beside the code. */
      labels: () =>
        [...decorations.values()].flat().flatMap((d) => d.renderOptions?.after?.contentText ?? []),
      async edit(build) {
        const edits = [];
        build({ replace: (range, newText) => edits.push({ range, newText }) });
        change(document, edits.reduce((text, e) => replaceRange(text, e.range, e.newText), document.text));
        return true;
      },
    };
    return editor;
  }

  const vscode = {
    Position,
    Range,
    Selection,
    Uri,
    WorkspaceEdit: class {
      files = [];
      createFile(uri) {
        this.files.push(uri);
      }
    },
    ThemeColor: class {},
    StatusBarAlignment: { Left: 1, Right: 2 },
    InlineCompletionTriggerKind: { Invoke: 0, Automatic: 1 },
    workspace: {
      workspaceFolders: folders.map((folder) => ({ uri: Uri.file(folder) })),
      getWorkspaceFolder: (uri) => vscode.workspace.workspaceFolders.find((folder) => uri.fsPath.startsWith(`${folder.uri.fsPath}/`)),
      get textDocuments() {
        return [...documents.values()];
      },
      getConfiguration: () => ({
        get: (key) => settings[key],
        async update(key, value) {
          settings[key] = value;
          events.config.fire({ affectsConfiguration: () => true });
        },
      }),
      registerFileSystemProvider(_scheme, files) {
        fileSystem = files;
        return { dispose() {} };
      },
      onDidOpenTextDocument: events.open.event,
      onDidCloseTextDocument: events.close.event,
      onDidChangeTextDocument: events.change.event,
      onWillSaveTextDocument: events.willSave.event,
      onDidSaveTextDocument: events.save.event,
      onDidChangeConfiguration: events.config.event,
      async applyEdit({ files }) {
        for (const uri of files) if (!documents.has(String(uri))) addDocument(uri.fsPath, "plaintext", "");
        return true;
      },
      fs: {
        async stat(uri) {
          const document = documents.get(String(uri));
          const isFolder = [...documents.values()].some((d) => d.uri.fsPath.startsWith(`${uri.fsPath}/`));
          if (!document && !isFolder && uri.fsPath !== root) throw new Error(`no such file: ${uri}`);
          return { size: document?.text.length ?? 0 };
        },
        delete: async (uri) => void documents.delete(String(uri)),
      },
      async openTextDocument(uri) {
        const document = documents.get(String(uri));
        if (!document) throw new Error(`no such document: ${uri}`);
        return document;
      },
    },
    window: {
      tabGroups: { onDidChangeTabs: events.tabs.event },
      get activeTextEditor() {
        return activeEditor;
      },
      get visibleTextEditors() {
        return activeEditor ? [activeEditor] : [];
      },
      onDidChangeWindowState: events.focus.event,
      onDidChangeActiveTextEditor: events.active.event,
      onDidChangeTextEditorSelection: events.select.event,
      onDidChangeTextEditorVisibleRanges: events.visible.event,
      createOutputChannel: () => ({ append() {}, appendLine() {}, show() {}, dispose() {} }),
      createStatusBarItem: () => (statusBarItem = { text: "", show() {}, dispose() {} }),
      createTextEditorDecorationType: () => ({ dispose() {} }),
      showWarningMessage: async (message, ...rest) => answer(warnings, message, rest),
      showInformationMessage: async (message, ...rest) => answer(informed, message, rest),
      setStatusBarMessage: (text) => {
        said.push(text);
        return { dispose() {} };
      },
      showInputBox: async () => typed.shift(),
      createWebviewPanel(viewType, title) {
        const [toUs, closed] = [new Emitter(), new Emitter()];
        const posted = [];
        const webview = { html: "", onDidReceiveMessage: toUs.event, postMessage: (message) => posted.push(message) };
        const panel = { viewType, title, webview, posted, reveal() {}, onDidDispose: closed.event };
        panels.push({ ...panel, webview, posted, say: (message) => toUs.fire(message), close: () => closed.fire() });
        return panel;
      },
      showOpenDialog: async () => undefined,
      withProgress: async (_options, task) => task(),
      showQuickPick: async (items) => {
        const wanted = picks.shift();
        if (wanted) return items.find((item) => item.label.includes(wanted));
        return quickPick ?? items[0];
      },
      /** What is picked comes from `pickLabels`, as soon as it is on the list. */
      createQuickPick() {
        const on = {};
        let items = [];
        const pick = {
          selectedItems: [],
          onDidAccept: (then) => (on.accept = then),
          onDidHide: (then) => (on.hide = then),
          show: () => (pick.isShown = true) && look(),
          hide: () => (pick.isShown = false) || on.hide(),
          dispose() {},
          get items() {
            return items;
          },
          set items(next) {
            listed = items = next;
            look();
          },
        };
        const look = () => {
          const wanted = items.find((item) => item.backend && picks[0] && item.label.includes(picks[0]));
          if (!pick.isShown || !wanted) return;
          picks.shift();
          pick.selectedItems = [wanted];
          on.accept();
        };
        return pick;
      },
      async showTextDocument(document) {
        if (activeEditor?.document !== document) {
          activeEditor = createEditor(document);
          events.active.fire(activeEditor);
        }
        return activeEditor;
      },
    },
    languages: {
      onDidChangeDiagnostics: events.diagnostics.event,
      getDiagnostics: (uri) => diagnostics.get(String(uri)) ?? [],
      registerInlineCompletionItemProvider(_selector, p) {
        provider = p;
        return { dispose() {} };
      },
    },
    commands: {
      registerCommand(name, fn) {
        commands.set(name, fn);
        return { dispose() {} };
      },
      async executeCommand(name, ...args) {
        if (name === "setContext") return void contextKeys.set(args[0], args[1]);
        if (name === "vscode.executeTypeDefinitionProvider") return answerFor("type")(...args);
        if (name === "vscode.executeDefinitionProvider") return answerFor("definition")(...args);
        if (name === "editor.action.inlineSuggest.trigger") return requestGhost(0);
        if (name === "workbench.action.focusActiveEditorGroup") return undefined;
        if (name === "editor.action.inlineSuggest.hide") return void (ghost = null);
        if (!commands.has(name)) throw new Error(`command not found: ${name}`);
        return commands.get(name)(...args);
      },
    },
  };

  /** Ask the provider the way VS Code does, and keep only what VS Code would draw. */
  async function requestGhost(triggerKind, token) {
    const { document, selection } = activeEditor;
    const { items } = await provider.provideInlineCompletionItems(
      document,
      selection.active,
      { triggerKind },
      token
    );
    ghost = items.find((item) => {
      const edit = { range: item.range, newText: item.insertText };
      return isGhostText(document.lineAt(item.range.start.line).text, edit, selection.active);
    });
    return ghost;
  }

  return {
    vscode,
    addDocument,
    change,
    contextKeys,
    warnings,
    events,
    /** What a language server answers: `answers.get("name")` is `{ type, definition }`. */
    answers,
    editor: () => activeEditor,
    ghost: () => ghost?.insertText ?? null,
    informed,
    said,
    settings,
    fileSystem: () => fileSystem,
    statusTooltip: () => statusBarItem.tooltip,
    panels,
    /** Choose the items with these labels, one per list that comes up. */
    pickLabels: (...labels) => picks.push(...labels),
    typeNext: (...texts) => typed.push(...texts),
    pressNext: (...buttons) => pressed.push(...buttons),
    /** What the last list to choose from had on it. */
    listed: () => listed.map((item) => item.label),
    pickNext: (value) => (quickPick = value),
    async open(name) {
      const document = documents.get(String(Uri.file(path.join(root, name))));
      return vscode.window.showTextDocument(document);
    },
    names: () => [...documents.values()].map((d) => path.relative(root, d.uri.fsPath)),
    async closeTab(name) {
      events.tabs.fire({ closed: [{ input: { uri: Uri.file(path.join(root, name)) } }] });
      await new Promise((resolve) => setTimeout(resolve, 10));
    },
    /** Save the file on screen, which a formatter turns into `text`. */
    save(text, reason = 1) {
      const { document } = activeEditor;
      events.willSave.fire({ document, reason });
      if (text !== document.text) change(document, text);
      events.save.fire(document);
    },
    moveTo(line, character) {
      const position = new Position(line, character);
      activeEditor.selection = new Selection(position, position);
    },
    setDiagnostics(name, list) {
      const uri = Uri.file(path.join(root, name));
      diagnostics.set(
        String(uri),
        list.map((d) => ({ ...d, range: new Range(new Position(...d.from), new Position(...d.to)) }))
      );
      events.diagnostics.fire({ uris: [uri] });
    },
    /** Type `text` at the cursor, then ask for ghost text as VS Code does after a keystroke. */
    async type(text, token) {
      const { document, selection } = activeEditor;
      ghost = null;
      const at = selection.active;
      change(document, replaceRange(document.text, selection, text));
      const lines = text.split("\n");
      const column = (lines.length === 1 ? at.character : 0) + lines.at(-1).length;
      this.moveTo(at.line + lines.length - 1, column);
      return requestGhost(1, token);
    },
    requestGhost,
    /** Press Tab. VS Code takes it for ghost text; otherwise the extension's keybinding applies. */
    async tab() {
      if (ghost) {
        const { insertText, range, command } = ghost;
        ghost = null;
        await activeEditor.edit((b) => b.replace(range, insertText));
        const lines = insertText.split("\n");
        const column = (lines.length === 1 ? range.start.character : 0) + lines.at(-1).length;
        this.moveTo(range.start.line + lines.length - 1, column);
        return vscode.commands.executeCommand(command.command, ...command.arguments);
      }
      if (!contextKeys.get("pointer.hasJumpOrMultiEdit")) return "typed a tab";
      return vscode.commands.executeCommand("pointer.acceptOrJump");
    },
  };
}
