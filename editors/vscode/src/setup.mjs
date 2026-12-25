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
    description: "with your Copilot plan, any model it has",
    detail: "Slower than the others. Needs a checkout of Pointer: run `npm install` in tools/copilot-bridge there.",
  },
];

/** Providers by what the names of their models start with, such as `copilot/gpt-6-luna`. */
const PROVIDERS = {
  copilot: { short: "Copilot" },
  openai: { short: "OpenAI", key: "OPENAI_API_KEY" },
  anthropic: { short: "Anthropic", key: "ANTHROPIC_API_KEY" },
  google: { short: "Google", key: "GEMINI_API_KEY" },
  ollama: { short: "Ollama" },
};

/** What the providers call their models, by backend. */
const labels = new Map();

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

/** What there is to choose from: a few to start with, and then all that each provider has. */
function modelItems(vscode, { available, active, providers }) {
  const copilot = providers.find((provider) => provider.prefix === "copilot");
  const known = MODELS.filter((model) => available.includes(model.backend))
    // Once we know which models the plan has, they say more than its name.
    .filter((model) => model.backend !== "copilot-sdk" || !copilot?.models.length)
    .map((model) => (model.backend === "copilot-sdk" && copilot?.problem ? { ...model, detail: copilot.problem } : model));
  const isKnown = (backend) => known.some((model) => model.backend === backend);
  const sections = providers.map(({ label, models, problem }) => ({
    label,
    models: models
      .filter((model) => !isKnown(model.backend))
      .map(({ backend, label, note }) => ({ backend, label, description: note })),
    problem,
  }));
  const isListed = (backend) => isKnown(backend) || sections.some(({ models }) => models.some((it) => it.backend === backend));
  const others = available
    .filter((name) => name !== "mock" && !isListed(name) && (name === active || !(name.split("/")[0] in PROVIDERS)))
    .map((name) => ({ backend: name, label: modelLabel(name), description: name.includes("/") ? "" : "from your config" }));
  const separator = (label) => ({ label, kind: vscode.QuickPickItemKind?.Separator ?? -1 });
  const failed = sections.filter(({ problem, label }) => problem && label !== copilot?.label);
  return [
    ...known,
    ...others,
    ...sections.flatMap(({ label, models }) => (models.length ? [separator(label), ...models] : [])),
    ...failed.flatMap(({ label, problem }) => [separator(label), { label: "$(warning) Not available", detail: problem }]),
  ].map((item) => (item.backend && item.backend === active ? { ...item, label: `$(check) ${item.label}` } : item));
}

/**
 * Let the user pick a model, and ask for its key if there is none. Returns the backend's name.
 * `offered` promises the providers with all of their models, which are added once they are known.
 */
export async function chooseModel(
  vscode,
  { available, active, offered, secrets, env = process.env, title = "Which model should Pointer use?" }
) {
  const picked = await new Promise((resolve) => {
    const pick = vscode.window.createQuickPick();
    const show = (providers) => {
      const at = pick.activeItems?.[0]?.backend;
      pick.items = modelItems(vscode, { available, active, providers });
      const same = pick.items.find((item) => at && item.backend === at);
      if (same) pick.activeItems = [same];
    };
    pick.title = title;
    pick.placeholder = "Looking for all the models that you can use…";
    pick.ignoreFocusOut = true;
    pick.matchOnDescription = true;
    pick.matchOnDetail = true;
    pick.keepScrollPosition = true;
    pick.busy = true;
    show([]);
    pick.onDidAccept(() => {
      const [item] = pick.selectedItems;
      if (!item?.backend) return;
      resolve(item);
      pick.hide();
    });
    pick.onDidHide(() => {
      resolve(null);
      pick.dispose();
    });
    pick.show();
    void Promise.resolve(offered)
      .catch(() => null)
      .then((answer) => {
        const providers = answer?.providers ?? [];
        for (const { prefix, label, models } of providers) {
          for (const model of models) labels.set(model.backend, `${model.label} (${PROVIDERS[prefix]?.short ?? label})`);
        }
        show(providers);
        pick.busy = false;
        pick.placeholder = "Type to search. You can change this at any time";
      });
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

export function modelLabel(backend) {
  const known = MODELS.find((model) => model.backend === backend);
  if (known && known.backend !== "copilot-sdk") return known.label;
  if (labels.has(backend)) return labels.get(backend);
  const [prefix, ...model] = backend?.split("/") ?? [];
  return known?.label ?? (model.length && PROVIDERS[prefix] ? `${model.join("/")} (${PROVIDERS[prefix].short})` : backend);
}

export function keyOfModel(backend) {
  const key = MODELS.find((model) => model.backend === backend)?.key ?? PROVIDERS[backend?.split("/")[0]]?.key;
  return key && { label: modelLabel(backend), key };
}
