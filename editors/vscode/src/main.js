/** Entry point that VS Code loads. All behaviour lives in `extension.mjs`. */
import * as vscode from "vscode";
import { createPointerExtension } from "./extension.mjs";

const extension = createPointerExtension(vscode);

export const activate = (context) => extension.activate(context);
export const deactivate = () => extension.deactivate();
