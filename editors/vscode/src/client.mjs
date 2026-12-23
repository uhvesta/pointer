import { spawn } from "node:child_process";
import readline from "node:readline";

/**
 * Stdio JSON-RPC 2.0 client for `pointerd`.
 *
 * `onExit(reason)` runs once each time the daemon stops without `stop()` having been called,
 * including when the binary is missing. `onStderr(text)` receives its diagnostics.
 */
export class PointerClient {
  constructor(command, args = ["--stdio"], { env = process.env, cwd, onExit, onStderr } = {}) {
    this.command = command;
    this.args = args;
    this.options = { env, cwd };
    this.onExit = onExit;
    this.onStderr = onStderr;
    this.child = null;
    this.stopping = false;
    this.nextId = 1;
    this.pending = new Map();
  }

  get running() {
    return this.child !== null;
  }

  start() {
    if (this.child) return;
    this.stopping = false;
    const child = spawn(this.command, this.args, { stdio: ["pipe", "pipe", "pipe"], windowsHide: true, ...this.options });
    this.child = child;

    const rl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
    rl.on("line", (line) => this.#receive(line));
    // An unread stderr pipe fills up and blocks the daemon.
    child.stderr.on("data", (chunk) => this.onStderr?.(String(chunk)));
    // Writing to a daemon that has just died must not throw in the extension host.
    child.stdin.on("error", () => {});
    child.on("error", (err) => this.#lost(child, err.message));
    child.on("exit", (code, signal) =>
      this.#lost(child, `pointerd exited (${signal ?? `code ${code}`})`)
    );
  }

  #receive(line) {
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      return;
    }
    const waiter = this.pending.get(msg.id);
    if (!waiter) return;
    this.pending.delete(msg.id);
    if (msg.error) {
      const error = new Error(msg.error.message || "pointerd RPC error");
      waiter.reject(Object.assign(error, { problem: msg.error.data?.problem }));
    }
    else waiter.resolve(msg.result);
  }

  #lost(child, reason) {
    if (this.child !== child) return;
    this.child = null;
    for (const { reject } of this.pending.values()) reject(new Error(reason));
    this.pending.clear();
    if (!this.stopping) this.onExit?.(reason);
  }

  #send(message) {
    if (!this.child) return false;
    this.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
    return true;
  }

  request(method, params = {}) {
    return this.requestWithCancel(method, params, null);
  }

  requestWithCancel(method, params = {}, token = null) {
    const id = this.nextId++;
    const subscription = token?.onCancellationRequested?.(() =>
      this.notify("$/cancelRequest", { id })
    );
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      if (!this.#send({ id, method, params })) {
        this.pending.delete(id);
        reject(new Error("pointerd is not running"));
      }
    }).finally(() => subscription?.dispose?.());
  }

  notify(method, params = {}) {
    this.#send({ method, params });
  }

  async stop() {
    if (!this.child) return;
    this.stopping = true;
    const child = this.child;
    try {
      await this.request("pointer/shutdown", {});
    } catch {
      // Already gone.
    }
    child.kill();
    this.child = null;
  }
}
