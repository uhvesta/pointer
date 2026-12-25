import { shorten } from "./text.mjs";

const SCHEME = "pointer-goal";
/** After this long the work may well have moved on. */
const DAYS_UNTIL_ASKED = 7;
/** An input box has one line, so anything longer is edited as text. */
const LONGEST_IN_A_BOX = 200;

/**
 * What the user says they are working on, which every suggestion goes by. The daemon keeps it, and
 * `request` asks the daemon. `changed` is called whenever the goal is another than before. Where a
 * window holds several projects, `project` names the one in use and `enter` turns to another.
 */
export function createGoal(vscode, { request, changed, project = () => "", enter = async () => {} }) {
  /** `{ text, days }`, or null for none. */
  let goal = null;

  function take(next) {
    const isNew = next?.text !== goal?.text;
    goal = next ?? null;
    if (isNew) changed();
    return goal;
  }

  /** It can have changed in another window, or with the branch. */
  const refresh = () => request("pointer/goal", {}).then(take, () => goal);

  const set = async (text) => take(await request("pointer/setGoal", { text }));

  /** The goal as a file, for more than fits on a line. Saving the file sets it. */
  const files = {
    onDidChangeFile: () => ({ dispose() {} }),
    watch: () => ({ dispose() {} }),
    stat: () => ({ type: 1, ctime: 0, mtime: Date.now(), size: Buffer.byteLength(goal?.text ?? "") }),
    readDirectory: () => [],
    async readFile(uri) {
      await enter(uri?.query);
      return Buffer.from((await refresh())?.text ?? "");
    },
    async writeFile(uri, content) {
      await enter(uri?.query);
      return set(Buffer.from(content).toString("utf8"));
    },
    createDirectory() {},
    delete() {},
    rename() {},
  };

  async function edit() {
    const sheet = vscode.Uri.from({ scheme: SCHEME, path: "/Goal.md", query: project() });
    return vscode.window.showTextDocument(await vscode.workspace.openTextDocument(sheet), { preview: false });
  }

  /** Ask for the goal. Resolves to whether there is a new one. */
  async function ask() {
    const now = (await refresh())?.text ?? "";
    if (now.includes("\n") || now.length > LONGEST_IN_A_BOX) {
      await edit();
      return false;
    }
    const text = await vscode.window.showInputBox({
      title: "What are you building or changing?",
      placeHolder: "a todo server in Go, with SQLite in dev and PostgreSQL in prod",
      prompt: "A sentence or two. Every suggestion goes by it. Leave it empty for no goal.",
      value: now,
      ignoreFocusOut: true,
    });
    if (text === undefined || text.trim() === now) return false;
    await set(text);
    return Boolean(goal);
  }

  /** Whether an old goal still holds is for the user to say. Ask once a week at most. */
  async function askIfStill(memory) {
    const key = "pointer.askedAboutGoal";
    const week = DAYS_UNTIL_ASKED * 24 * 60 * 60 * 1000;
    if (!goal || goal.days < DAYS_UNTIL_ASKED || Date.now() - (memory?.get(key) ?? 0) < week) return;
    await memory?.update(key, Date.now());
    const question = `Are you still working on this? "${shorten(goal.text)}"`;
    const answer = await vscode.window.showInformationMessage(question, "Yes", "Change It", "No Goal");
    if (answer === "Yes") await set(goal.text);
    else if (answer === "Change It") await ask();
    else if (answer === "No Goal") await set("");
  }

  return {
    ask,
    askIfStill,
    edit,
    refresh,
    set,
    take,
    text: () => goal?.text ?? "",
    register: () => vscode.workspace.registerFileSystemProvider(SCHEME, files, { isCaseSensitive: true }),
  };
}
