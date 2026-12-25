import { randomBytes } from "node:crypto";

/**
 * A panel to work out the goal in, together with a model. The goal so far is always in view and can
 * be changed by hand. Suggestions go by it only once the user presses the button for that.
 *
 * `request` asks the daemon, `model` tells which one answers as `{ backend, label }`, `chooseModel`
 * lets the user pick another, and `use` makes a goal the one in use. The panel is about the project
 * that `project` names.
 */
export function createGoalChat(vscode, { request, model, chooseModel, goalNow, use, project = () => "" }) {
  let panel = null;
  /**
   * By project: `said` holds `{ who, text }`, for drawing it again after the panel was closed, and
   * `draft` the goal as it reads in the panel.
   */
  const talks = new Map();
  function here() {
    if (!talks.has(project())) talks.set(project(), { said: [], draft: goalNow() });
    return talks.get(project());
  }

  const post = (message) => panel?.webview.postMessage(message);

  async function draw() {
    const { label } = await model().catch(() => ({}));
    const { said, draft } = here();
    post({ type: "draw", talk: said, goal: draft, inUse: goalNow(), model: label ?? null });
  }

  async function say({ text, goal }) {
    const talk = here();
    const isHere = () => here() === talk;
    talk.draft = goal;
    talk.said.push({ who: "you", text });
    const { backend } = await model().catch(() => ({}));
    try {
      const answer = await request("pointer/chat", { text, goal, backend });
      talk.said.push({ who: "pointer", text: answer.text });
      talk.draft = answer.goal ?? talk.draft;
      if (isHere()) post({ type: "answer", text: answer.text, goal: answer.goal ?? null });
    } catch (err) {
      // They can send it again, so it doesn't stay as something that was said.
      talk.said.pop();
      if (isHere()) post({ type: "failed", text, problem: err.problem ?? err.message });
    }
  }

  const answers = {
    ready: draw,
    say,
    keep: ({ goal }) => void (here().draft = goal),
    async use({ goal }) {
      here().draft = goal;
      try {
        await use(goal);
        post({ type: "inUse", goal: goalNow() });
      } catch (err) {
        post({ type: "failed", problem: err.message });
      }
    },
    async model() {
      if (await chooseModel()) await draw();
    },
    async startOver() {
      talks.delete(project());
      await request("pointer/resetChat", {});
      await draw();
    },
  };

  /** Open the panel. A talk that was closed goes on, and otherwise it starts from the goal in use. */
  function open() {
    if (panel) return panel.reveal();
    if (here().said.length === 0) here().draft = goalNow();
    panel = vscode.window.createWebviewPanel("pointer.goalChat", "Work Out the Goal", -2 /* Beside */, {
      enableScripts: true,
      retainContextWhenHidden: true,
      localResourceRoots: [],
    });
    panel.webview.onDidReceiveMessage((message) => answers[message.type]?.(message));
    panel.onDidDispose(() => (panel = null));
    panel.webview.html = page(randomBytes(16).toString("base64"));
    return panel;
  }

  return { open, projectChanged: () => panel && draw() };
}

/** Everything that the model or the user wrote is put in as text, never as HTML. */
const page = (nonce) => `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'nonce-${nonce}'; script-src 'nonce-${nonce}'">
<style nonce="${nonce}">
  body { display: flex; flex-direction: column; height: 100vh; margin: 0; padding: 12px 16px; box-sizing: border-box; }
  #talk { flex: 1; overflow-y: auto; min-height: 60px; }
  .said { white-space: pre-wrap; line-height: 1.45; margin: 0 0 12px; }
  .you { background: var(--vscode-textBlockQuote-background); padding: 6px 10px; border-radius: 4px; }
  .problem { color: var(--vscode-errorForeground); }
  .quiet { color: var(--vscode-descriptionForeground); }
  label { display: block; font-weight: 600; margin: 10px 0 4px; }
  textarea { width: 100%; box-sizing: border-box; resize: vertical; font: inherit; padding: 6px 8px; border-radius: 2px;
    color: var(--vscode-input-foreground); background: var(--vscode-input-background);
    border: 1px solid var(--vscode-input-border, var(--vscode-panel-border)); }
  button { font: inherit; border: none; border-radius: 2px; padding: 5px 12px; cursor: pointer; margin: 6px 8px 0 0;
    color: var(--vscode-button-foreground); background: var(--vscode-button-background); }
  button.second { color: var(--vscode-button-secondaryForeground); background: var(--vscode-button-secondaryBackground); }
  button.link { color: var(--vscode-textLink-foreground); background: none; padding: 5px 0; }
  button:disabled { opacity: 0.5; cursor: default; }
  :focus-visible { outline: 1px solid var(--vscode-focusBorder); }
</style>
</head>
<body>
<div id="talk" role="log" aria-live="polite"></div>
<label for="say">Your message</label>
<textarea id="say" rows="3" placeholder="What do you want to build or change?"></textarea>
<div>
  <button id="send">Send</button>
  <button id="model" class="link"></button>
</div>
<label for="goal">The goal so far</label>
<textarea id="goal" rows="7" placeholder="It is written down here as you talk. You can change it at any time."></textarea>
<div>
  <button id="use">Use This Goal</button>
  <button id="startOver" class="second">Start Over</button>
  <span id="state" class="quiet"></span>
</div>
<script nonce="${nonce}">
  const host = acquireVsCodeApi();
  const $ = (id) => document.getElementById(id);
  let inUse = "";
  let sentWith = null;

  function add(who, text) {
    const said = document.createElement("div");
    said.className = "said " + who;
    said.textContent = text;
    $("talk").append(said);
    said.scrollIntoView();
    return said;
  }
  function tidy() {
    const goal = $("goal").value.trim();
    $("use").disabled = !goal || goal === inUse;
    $("state").textContent = !goal ? "" : goal === inUse ? "Suggestions go by this goal." : "Not in use yet.";
    $("send").disabled = sentWith !== null || !$("say").value.trim();
  }
  function send() {
    const text = $("say").value.trim();
    if (!text || sentWith !== null) return;
    for (const old of document.querySelectorAll(".problem")) old.remove();
    add("you", text);
    add("waiting quiet", "Thinking…");
    $("say").value = "";
    sentWith = $("goal").value;
    host.postMessage({ type: "say", text, goal: sentWith });
    tidy();
  }
  function stopWaiting() {
    for (const waiting of document.querySelectorAll(".waiting")) waiting.remove();
    sentWith = null;
  }
  const on = {
    draw({ talk, goal, inUse: used, model }) {
      stopWaiting();
      $("talk").replaceChildren();
      for (const { who, text } of talk) add(who, text);
      $("goal").value = goal;
      inUse = used.trim();
      $("model").textContent = model ? "Answers come from " + model + ". Change" : "Choose a model to talk with";
      $("say").focus();
    },
    answer({ text, goal }) {
      // What they have changed meanwhile counts.
      const isTheirs = $("goal").value !== sentWith;
      stopWaiting();
      add("pointer", text);
      if (goal !== null && !isTheirs) $("goal").value = goal;
      host.postMessage({ type: "keep", goal: $("goal").value });
    },
    failed({ text, problem }) {
      stopWaiting();
      if (text) {
        document.querySelector(".you:last-of-type")?.remove();
        $("say").value = text;
      }
      add("problem", problem);
    },
    inUse({ goal }) {
      inUse = goal.trim();
    },
  };
  addEventListener("message", ({ data }) => {
    on[data.type]?.(data);
    tidy();
  });
  $("send").onclick = send;
  $("say").onkeydown = (event) => {
    if (event.key !== "Enter" || event.shiftKey || event.isComposing) return;
    event.preventDefault();
    send();
  };
  $("say").oninput = tidy;
  $("goal").oninput = tidy;
  $("goal").onchange = () => host.postMessage({ type: "keep", goal: $("goal").value });
  $("use").onclick = () => host.postMessage({ type: "use", goal: $("goal").value });
  $("model").onclick = () => host.postMessage({ type: "model" });
  $("startOver").onclick = () => host.postMessage({ type: "startOver" });
  host.postMessage({ type: "ready" });
</script>
</body>
</html>`;
