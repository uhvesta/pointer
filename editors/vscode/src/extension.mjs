import { PointerClient } from "./client.mjs";

const SEVERITY_MAP = {
  0: "error",
  1: "warning",
  2: "information",
  3: "hint",
};

/**
 * Create the Pointer VS Code controller bound to a `vscode`-compatible API object.
 * Separating `createPointerExtension(vscode)` makes the exact same extension code
 * testable both inside real VS Code and in automated E2E UX harnesses.
 */
export function createPointerExtension(vscode) {
  let client = null;
  let activePrediction = null;
  let statusBarItem = null;
  const docVersions = new Map();

  function uriKey(doc) {
    return doc.uri.fsPath || doc.uri.path || String(doc.uri);
  }

  function mapDiagnostics(diags) {
    return diags.map((d) => ({
      range: {
        start: { line: d.range.start.line, column: d.range.start.character },
        end: { line: d.range.end.line, column: d.range.end.character },
      },
      severity: SEVERITY_MAP[d.severity] || "warning",
      message: d.message,
      code: d.code ? String(d.code) : null,
    }));
  }

  function updateJumpHint(pred) {
    if (!statusBarItem) return;
    if (pred?.action?.kind === "jump") {
      const t = pred.action.target;
      statusBarItem.text = `$(arrow-right) Tab -> ${t.uri}:${t.position.line + 1}`;
      statusBarItem.tooltip = t.reason || "Press Tab to jump to next predicted edit";
      statusBarItem.show();
    } else if (pred?.action?.kind === "edit" && pred.action.next_jump) {
      const t = pred.action.next_jump;
      statusBarItem.text = `$(sparkle) Pointer (${pred.backend}) · next: ${t.uri}:${t.position.line + 1}`;
      statusBarItem.show();
    } else {
      statusBarItem.text = "$(sparkle) Pointer";
      statusBarItem.show();
    }
  }

  async function activate(context) {
    const cfg = vscode.workspace.getConfiguration("pointer");
    const daemonPath = cfg.get("daemonPath") || "pointerd";
    const backend = cfg.get("backend") || undefined;
    const configPath = cfg.get("configPath") || undefined;

    client = new PointerClient(daemonPath, ["--stdio"]);
    client.start();
    const init = await client.request("pointer/initialize", {
      workspace_root: vscode.workspace.workspaceFolders?.[0]?.uri?.fsPath,
      config_path: configPath,
      backend,
    });

    statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
    statusBarItem.text = `$(sparkle) Pointer (${init.active_backend})`;
    statusBarItem.show();

    const syncOpen = async (doc) => {
      const uri = uriKey(doc);
      const version = doc.version ?? 1;
      docVersions.set(uri, version);
      await client.request("pointer/didOpen", {
        uri,
        language_id: doc.languageId || "plaintext",
        text: doc.getText(),
        version,
      });
    };

    for (const doc of vscode.workspace.textDocuments || []) {
      await syncOpen(doc);
    }

    const disposables = [];
    disposables.push(
      vscode.workspace.onDidOpenTextDocument((doc) => {
        syncOpen(doc);
      })
    );

    disposables.push(
      vscode.workspace.onDidChangeTextDocument((ev) => {
        const uri = uriKey(ev.document);
        const version = ev.document.version ?? (docVersions.get(uri) || 1) + 1;
        docVersions.set(uri, version);
        client.notify("pointer/didChange", {
          uri,
          text: ev.document.getText(),
          version,
        });
      })
    );

    disposables.push(
      vscode.window.onDidChangeTextEditorSelection((ev) => {
        const doc = ev.textEditor?.document;
        const pos = ev.selections?.[0]?.active;
        if (!doc || !pos) return;
        client.notify("pointer/didMoveCursor", {
          uri: uriKey(doc),
          position: { line: pos.line, column: pos.character },
        });
      })
    );

    disposables.push(
      vscode.languages.onDidChangeDiagnostics((ev) => {
        for (const uri of ev.uris || []) {
          const diags = vscode.languages.getDiagnostics(uri) || [];
          client.notify("pointer/didUpdateDiagnostics", {
            uri: uri.fsPath || uri.path || String(uri),
            diagnostics: mapDiagnostics(diags),
          });
        }
      })
    );

    // InlineCompletionItemProvider for native VS Code ghost text!
    const provider = {
      async provideInlineCompletionItems(document, position, inlineContext) {
        const uri = uriKey(document);
        const trigger = inlineContext?.triggerKind === 1 ? "explicit" : "automatic";
        const pred = await client.request("pointer/predict", {
          uri,
          position: { line: position.line, column: position.character },
          trigger,
        });
        activePrediction = pred;
        updateJumpHint(pred);

        if (!pred || pred.action.kind !== "edit" || !pred.action.edits?.length) {
          return { items: [] };
        }
        const edit = pred.action.edits[0];
        const range = new vscode.Range(
          new vscode.Position(edit.range.start.line, edit.range.start.column),
          new vscode.Position(edit.range.end.line, edit.range.end.column)
        );
        return {
          items: [
            {
              insertText: edit.new_text,
              range,
              command: {
                command: "pointer._didAcceptInline",
                title: "Pointer Accepted",
                arguments: [pred.id],
              },
            },
          ],
        };
      },
    };

    disposables.push(
      vscode.languages.registerInlineCompletionItemProvider({ pattern: "**" }, provider)
    );

    disposables.push(
      vscode.commands.registerCommand("pointer._didAcceptInline", async (predId) => {
        await client.request("pointer/feedback", { id: predId, outcome: "accepted" });
        const editor = vscode.window.activeTextEditor;
        if (!editor) return null;
        const pos = editor.selection.active;
        const nextPred = await client.request("pointer/predict", {
          uri: uriKey(editor.document),
          position: { line: pos.line, column: pos.character },
          trigger: "after_accept",
        });
        activePrediction = nextPred;
        updateJumpHint(nextPred);
        return nextPred;
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.acceptOrJump", async () => {
        const pred = activePrediction;
        if (!pred || pred.action.kind === "keep") return null;
        activePrediction = null;

        if (pred.action.kind === "edit") {
          const editor = vscode.window.activeTextEditor;
          if (!editor) return null;
          await editor.edit((editBuilder) => {
            for (const e of pred.action.edits) {
              const r = new vscode.Range(
                new vscode.Position(e.range.start.line, e.range.start.column),
                new vscode.Position(e.range.end.line, e.range.end.column)
              );
              editBuilder.replace(r, e.new_text);
            }
          });
          await client.request("pointer/feedback", { id: pred.id, outcome: "accepted" });
          const pos = editor.selection.active;
          const nextPred = await client.request("pointer/predict", {
            uri: uriKey(editor.document),
            position: { line: pos.line, column: pos.character },
            trigger: "after_accept",
          });
          activePrediction = nextPred;
          updateJumpHint(nextPred);
          return nextPred;
        }

        if (pred.action.kind === "jump") {
          const target = pred.action.target;
          const doc = await vscode.workspace.openTextDocument(target.uri);
          const editor = await vscode.window.showTextDocument(doc);
          const pos = new vscode.Position(target.position.line, target.position.column);
          editor.selection = new vscode.Selection(pos, pos);
          await client.request("pointer/feedback", { id: pred.id, outcome: "accepted" });
          const nextPred = await client.request("pointer/predict", {
            uri: target.uri,
            position: target.position,
            trigger: "automatic",
          });
          activePrediction = nextPred;
          updateJumpHint(nextPred);
          return nextPred;
        }
        return null;
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.dismiss", async () => {
        if (activePrediction?.id) {
          await client.request("pointer/feedback", {
            id: activePrediction.id,
            outcome: "rejected",
          });
        }
        activePrediction = null;
        updateJumpHint(null);
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.switchBackend", async (name) => {
        const res = await client.request("pointer/switchBackend", { name });
        if (statusBarItem) {
          statusBarItem.text = `$(sparkle) Pointer (${res.active_backend})`;
        }
        return res;
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.acceptWord", async () => {
        if (!activePrediction?.id) return null;
        const editor = vscode.window.activeTextEditor;
        if (!editor) return null;
        const res = await client.request("pointer/partialAccept", {
          id: activePrediction.id,
          granularity: "word",
        });
        if (!res?.accepted_edit) return null;
        const e = res.accepted_edit;
        await editor.edit((eb) => {
          eb.replace(
            new vscode.Range(
              new vscode.Position(e.range.start.line, e.range.start.column),
              new vscode.Position(e.range.end.line, e.range.end.column)
            ),
            e.new_text
          );
        });
        activePrediction = res.remaining_prediction || null;
        updateJumpHint(activePrediction);
        return res;
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.prefetch", async () => {
        return client.request("pointer/prefetch", {});
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.configure", async (patch) => {
        return client.request("pointer/configure", patch || {});
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.exportTrajectories", async (outPath) => {
        return client.request("pointer/exportTrajectories", { path: outPath });
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.status", async () => {
        return client.request("pointer/status", {});
      })
    );

    if (context?.subscriptions) {
      context.subscriptions.push(...disposables, statusBarItem);
    }

    return {
      client,
      provider,
      getActivePrediction: () => activePrediction,
      getStatusBarText: () => statusBarItem?.text,
    };
  }

  async function deactivate() {
    if (client) {
      await client.stop();
      client = null;
    }
  }

  return { activate, deactivate };
}
