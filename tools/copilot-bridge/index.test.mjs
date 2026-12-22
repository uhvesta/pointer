import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import readline from "node:readline";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

/** Stands in for the SDK. It reports every session that is opened, closed and deleted. */
const sdk = `
  let count = 0;
  const log = (event, id) => process.stdout.write(JSON.stringify({ event, session: id }) + "\\n");
  export class CopilotClient {
    async start() {}
    async stop() {}
    async createSession() {
      const sessionId = "s" + ++count;
      log("open", sessionId);
      return {
        sessionId,
        sendAndWait: async ({ prompt }) => ({ data: { content: prompt.toUpperCase() } }),
        disconnect: async () => log("close", sessionId),
      };
    }
    async deleteSession(id) { log("delete", id); }
  }`;
const hook = `export const resolve = (s, c, next) => s === "@github/copilot-sdk"
  ? { url: ${JSON.stringify(`data:text/javascript,${encodeURIComponent(sdk)}`)}, shortCircuit: true } : next(s, c);`;
const register = `import { register } from "node:module";
  register(${JSON.stringify(`data:text/javascript,${encodeURIComponent(hook)}`)});`;

test("no session is left behind, because the SDK saves the user's code with it", async () => {
  const bridge = spawn(process.execPath, [
    "--import",
    `data:text/javascript,${encodeURIComponent(register)}`,
    fileURLToPath(new URL("index.mjs", import.meta.url)),
  ]);
  const lines = [];
  const output = readline.createInterface({ input: bridge.stdout });
  const answered = new Promise((resolve) =>
    output.on("line", (line) => {
      lines.push(JSON.parse(line));
      if (lines.at(-1).id === 1) resolve();
    })
  );
  bridge.stdin.write(`${JSON.stringify({ id: 1, model: "m", system: "s", prompt: "hi" })}\n`);
  await answered;
  assert.deepEqual(lines.find((l) => l.id === 1), { id: 1, text: "HI" });
  bridge.stdin.end();
  await once(bridge, "exit");
  const sessions = (event) => lines.filter((l) => l.event === event).map((l) => l.session).sort();
  assert.deepEqual(sessions("open"), ["s1", "s2"]);
  assert.deepEqual(sessions("close"), ["s1", "s2"]);
  assert.deepEqual(sessions("delete"), ["s1", "s2"]);
});
