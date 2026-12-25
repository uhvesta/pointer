import { existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

/** The models to offer first. `backend` is the name in Pointer's own config. */
export const MODELS = [
  {
    backend: "zeta",
    label: "Zeta 2.1 on this computer",
    description: "free, and your code stays here",
    detail: "Made for this kind of completion. Needs a GPU with about 16 GB, and a server such as vLLM on port 8000.",
  },
  {
    backend: "claude-haiku",
    label: "Claude Haiku 5.5",
    description: "Anthropic, with your API key",
    key: "ANTHROPIC_API_KEY",
  },
  { backend: "openai", label: "GPT-6 Luna", description: "OpenAI, with your API key", key: "OPENAI_API_KEY" },
  {
    backend: "gemini-flash",
    label: "Gemini 3.5 Flash-Lite",
    description: "Google, with your API key",
    key: "GEMINI_API_KEY",
  },
  {
    backend: "ollama-qwen",
    label: "Qwen 2.5 Coder in Ollama",
    description: "free, and your code stays here",
    detail: "Lighter than Zeta, but it only fills in text at the cursor.",
  },
  {
    backend: "copilot-sdk",
    label: "GitHub Copilot",
    description: "with your Copilot plan",
    detail: "Slower than the others. Needs a checkout of Pointer: run `npm install` in tools/copilot-bridge there.",
  },
];

const KEYS = MODELS.flatMap((model) => model.key ?? []);
const secretName = (key) => `pointer.${key}`;

/** Keys that the user gave to VS Code, to put in the daemon's environment. */
export async function storedKeys(secrets) {
  const entries = await Promise.all(KEYS.map(async (key) => [key, await secrets?.get(secretName(key))]));
  return Object.fromEntries(entries.filter(([, value]) => value));
}

/** The daemon that comes with the extension, or that was built in the same checkout. */
export function findDaemon(exists = existsSync) {
  const binary = process.platform === "win32" ? "pointerd.exe" : "pointerd";
  const extension = fileURLToPath(new URL("..", import.meta.url));
  const places = ["bin", "../../target/release", "../../target/debug"];
  return places.map((folder) => path.join(extension, folder, binary)).find(exists) ?? "pointerd";
}

/** Let the user pick a model, and ask for its key if there is none. Returns the backend's name. */
export async function chooseModel(vscode, { available, active, secrets, env = process.env, title = "Which model should Pointer use?" }) {
  const known = MODELS.filter((model) => available.includes(model.backend));
  const others = available
    .filter((name) => name !== "mock" && !MODELS.some((model) => model.backend === name))
    .map((name) => ({ backend: name, label: name, description: "from your config" }));
  const items = [...known, ...others].map((model) => ({
    ...model,
    label: model.backend === active ? `$(check) ${model.label}` : model.label,
  }));
  const picked = await vscode.window.showQuickPick(items, {
    title,
    placeHolder: "You can change this at any time",
    ignoreFocusOut: true,
  });
  if (!picked) return null;
  const { key } = picked;
  if (key && !env[key] && !(await secrets?.get(secretName(key))) && !(await askForKey(vscode, picked, secrets))) {
    return null;
  }
  return picked.backend;
}

/** Ask for an API key and keep it in the system's password store, never in the settings file. */
export async function askForKey(vscode, { label, key }, secrets) {
  const value = await vscode.window.showInputBox({
    title: `Your API key for ${label.replace("$(check) ", "")}`,
    prompt: "It is kept in your system's password store and sent only to the model's provider.",
    password: true,
    ignoreFocusOut: true,
    validateInput: (text) => (/\s/.test(text.trim()) ? "An API key has no spaces in it." : undefined),
  });
  if (!value?.trim()) return false;
  await secrets.store(secretName(key), value.trim());
  return true;
}

export const modelLabel = (backend) => MODELS.find((model) => model.backend === backend)?.label ?? backend;
export const keyOfModel = (backend) => MODELS.find((model) => model.backend === backend && model.key);
