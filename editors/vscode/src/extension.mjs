import { PointerClient } from "./client.mjs";

const SEVERITY_MAP = {
  0: "error",
  1: "warning",
  2: "information",
  3: "hint",
};

function sortEditsDescending(edits) {
  return [...edits].sort((a, b) => {
    if (a.range.start.line !== b.range.start.line) {
      return b.range.start.line - a.range.start.line;
    }
    return b.range.start.column - a.range.start.column;
  });
}

/**
 * Create the Pointer VS Code controller bound to a `vscode`-compatible API object.
 * Separating `createPointerExtension(vscode)` makes the exact same extension code
 * testable both inside real VS Code and in automated E2E UX harnesses.
 */
export function createPointerExtension(vscode) {
  let client = null;
  let activePrediction = null;
  let statusBarItem = null;
  let jumpDecorationType = null;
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

  function setContextKeys(pred) {
    const hasPrediction = Boolean(pred?.action && pred.action.kind !== "keep");
    const hasJumpOrMultiEdit = Boolean(
      pred?.action &&
        (pred.action.kind === "jump" ||
          (pred.action.kind === "edit" && Array.isArray(pred.action.edits) && pred.action.edits.length > 1))
    );
    try {
      vscode.commands.executeCommand("setContext", "pointer.hasPrediction", hasPrediction);
      vscode.commands.executeCommand("setContext", "pointer.hasJumpOrMultiEdit", hasJumpOrMultiEdit);
    } catch {
      // Host may not implement `setContext`.
    }
  }

  function updateDecoration(pred) {
    const editor = vscode.window.activeTextEditor;
    if (!jumpDecorationType || !editor || typeof editor.setDecorations !== "function") return;
    if (pred?.action?.kind === "jump") {
      const t = pred.action.target;
      const line = editor.selection?.active?.line ?? 0;
      const pos = new vscode.Position(line, 0);
      editor.setDecorations(jumpDecorationType, [
        {
          range: new vscode.Range(pos, pos),
          renderOptions: {
            after: {
              contentText: `  ⇥ Tab -> ${t.uri}:${t.position.line + 1}${t.reason ? ` (${t.reason})` : ""}`,
            },
          },
        },
      ]);
    } else if (pred?.action?.kind === "edit" && pred.action.next_jump) {
      const t = pred.action.next_jump;
      const line = editor.selection?.active?.line ?? 0;
      const pos = new vscode.Position(line, 0);
      editor.setDecorations(jumpDecorationType, [
        {
          range: new vscode.Range(pos, pos),
          renderOptions: {
            after: {
              contentText: `  ⇥ next: ${t.uri}:${t.position.line + 1}`,
            },
          },
        },
      ]);
    } else {
      editor.setDecorations(jumpDecorationType, []);
    }
  }

  function updateJumpHint(pred) {
    setContextKeys(pred);
    updateDecoration(pred);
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

  async function applyPartial(granularity) {
    if (!activePrediction?.id) return null;
    const editor = vscode.window.activeTextEditor;
    if (!editor) return null;
    const res = await client.request("pointer/partialAccept", {
      id: activePrediction.id,
      granularity,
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
  }

  async function activate(context) {
    const cfg = vscode.workspace.getConfiguration("pointer");
    const daemonPath = cfg.get("daemonPath") || "pointerd";
    const backend = cfg.get("backend") || undefined;
    const configPath = cfg.get("configPath") || undefined;
    const calibratorPath = cfg.get("calibratorPath") || undefined;

    client = new PointerClient(daemonPath, ["--stdio"]);
    client.start();
    const init = await client.request("pointer/initialize", {
      workspace_root: vscode.workspace.workspaceFolders?.[0]?.uri?.fsPath,
      config_path: configPath,
      calibrator_path: calibratorPath,
      backend,
    });

    if (typeof vscode.window.createTextEditorDecorationType === "function") {
      jumpDecorationType = vscode.window.createTextEditorDecorationType({
        after: { margin: "0 0 0 1rem", fontStyle: "italic" },
      });
    }

    statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
    statusBarItem.text = `$(sparkle) Pointer (${init.active_backend})`;
    statusBarItem.show();
    setContextKeys(null);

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

    if (typeof vscode.workspace.onDidSaveTextDocument === "function") {
      disposables.push(
        vscode.workspace.onDidSaveTextDocument((doc) => {
          client.notify("pointer/didSave", { uri: uriKey(doc) });
        })
      );
    }

    if (typeof vscode.window.onDidChangeTextEditorVisibleRanges === "function") {
      disposables.push(
        vscode.window.onDidChangeTextEditorVisibleRanges((ev) => {
          const doc = ev.textEditor?.document;
          const vr = ev.visibleRanges?.[0];
          if (!doc || !vr) return;
          client.notify("pointer/didView", {
            uri: uriKey(doc),
            start_line: vr.start.line,
            end_line: vr.end.line + 1,
          });
        })
      );
    }

    // InlineCompletionItemProvider for native VS Code ghost text + multi-hunk follow-up edits!
    const provider = {
      async provideInlineCompletionItems(document, position, inlineContext, token) {
        const uri = uriKey(document);
        const trigger = inlineContext?.triggerKind === 1 ? "explicit" : "automatic";
        const pred = await client.requestWithCancel(
          "pointer/predict",
          {
            uri,
            position: { line: position.line, column: position.character },
            trigger,
          },
          token
        );
        if (token?.isCancellationRequested) {
          return { items: [] };
        }
        activePrediction = pred;
        updateJumpHint(pred);

        if (!pred || pred.action.kind !== "edit" || !pred.action.edits?.length) {
          return { items: [] };
        }
        const [firstEdit, ...extraEdits] = pred.action.edits;
        const range = new vscode.Range(
          new vscode.Position(firstEdit.range.start.line, firstEdit.range.start.column),
          new vscode.Position(firstEdit.range.end.line, firstEdit.range.end.column)
        );
        return {
          items: [
            {
              insertText: firstEdit.new_text,
              range,
              command: {
                command: "pointer._didAcceptInline",
                title: "Pointer Accepted",
                arguments: [pred.id, extraEdits],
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
      vscode.commands.registerCommand("pointer._didAcceptInline", async (predId, extraEdits) => {
        const editor = vscode.window.activeTextEditor;
        if (editor && Array.isArray(extraEdits) && extraEdits.length > 0) {
          await editor.edit((eb) => {
            for (const e of sortEditsDescending(extraEdits)) {
              eb.replace(
                new vscode.Range(
                  new vscode.Position(e.range.start.line, e.range.start.column),
                  new vscode.Position(e.range.end.line, e.range.end.column)
                ),
                e.new_text
              );
            }
          });
        }
        await client.request("pointer/feedback", { id: predId, outcome: "accepted" });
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
      vscode.commands.registerCommand("pointer.trigger", async () => {
        const editor = vscode.window.activeTextEditor;
        if (!editor) return null;
        const pos = editor.selection.active;
        const pred = await client.request("pointer/predict", {
          uri: uriKey(editor.document),
          position: { line: pos.line, column: pos.character },
          trigger: "explicit",
        });
        activePrediction = pred;
        updateJumpHint(pred);
        return pred;
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.acceptOrJump", async () => {
        const pred = activePrediction;
        if (!pred || pred.action.kind === "keep") return null;
        activePrediction = null;
        updateJumpHint(null);

        if (pred.action.kind === "edit") {
          const editor = vscode.window.activeTextEditor;
          if (!editor) return null;
          await editor.edit((editBuilder) => {
            for (const e of sortEditsDescending(pred.action.edits)) {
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
        let target = name;
        if (!target && typeof vscode.window.showQuickPick === "function") {
          const st = await client.request("pointer/status", {});
          target = await vscode.window.showQuickPick(st.available_backends || [], {
            placeHolder: `Active: ${st.status?.active_backend || "unknown"} — select Pointer backend`,
          });
        }
        if (!target) return null;
        const res = await client.request("pointer/switchBackend", { name: target });
        if (statusBarItem) {
          statusBarItem.text = `$(sparkle) Pointer (${res.active_backend})`;
        }
        return res;
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.acceptWord", () => applyPartial("word"))
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.acceptLine", () => applyPartial("line"))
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
      vscode.commands.registerCommand("pointer.doctor", async () => {
        return client.request("pointer/doctor", {});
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

    disposables.push(
      vscode.commands.registerCommand("pointer.stats", async () => {
        return client.request("pointer/telemetry", {});
      })
    );

    disposables.push(
      vscode.commands.registerCommand("pointer.didYank", async (uri, text) => {
        return client.notify("pointer/didYank", { uri, text });
      })
    );

    if (context?.subscriptions) {
      context.subscriptions.push(...disposables, statusBarItem);
      if (jumpDecorationType) context.subscriptions.push(jumpDecorationType);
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
