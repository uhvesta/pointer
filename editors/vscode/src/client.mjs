import { spawn } from "node:child_process";
import readline from "node:readline";

/**
 * Stdio JSON-RPC 2.0 client for `pointerd`.
 */
export class PointerClient {
  constructor(command, args = ["--stdio"], env = process.env) {
    this.command = command;
    this.args = args;
    this.env = env;
    this.child = null;
    this.nextId = 1;
    this.pending = new Map();
  }

  start() {
    if (this.child) return;
    this.child = spawn(this.command, this.args, {
      stdio: ["pipe", "pipe", "pipe"],
      env: this.env,
    });

    const rl = readline.createInterface({
      input: this.child.stdout,
      crlfDelay: Infinity,
    });

    rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let msg;
      try {
        msg = JSON.parse(trimmed);
      } catch {
        return;
      }
      if (msg.id !== undefined && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) {
          reject(new Error(msg.error.message || "pointerd RPC error"));
        } else {
          resolve(msg.result);
        }
      }
    });

    this.child.on("exit", () => {
      for (const { reject } of this.pending.values()) {
        reject(new Error("pointerd exited"));
      }
      this.pending.clear();
      this.child = null;
    });
  }

  request(method, params = {}) {
    if (!this.child) this.start();
    const id = this.nextId++;
    const payload = JSON.stringify({ jsonrpc: "2.0", id, method, params });
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.child.stdin.write(`${payload}\n`);
    });
  }

  requestWithCancel(method, params = {}, token = null) {
    if (!this.child) this.start();
    const id = this.nextId++;
    let disposable = null;
    if (token && typeof token.onCancellationRequested === "function") {
      disposable = token.onCancellationRequested(() => {
        this.notify("$/cancelRequest", { id });
      });
    }
    const payload = JSON.stringify({ jsonrpc: "2.0", id, method, params });
    return new Promise((resolve, reject) => {
      this.pending.set(id, {
        resolve: (val) => {
          disposable?.dispose?.();
          resolve(val);
        },
        reject: (err) => {
          disposable?.dispose?.();
          reject(err);
        },
      });
      this.child.stdin.write(`${payload}\n`);
    });
  }

  notify(method, params = {}) {
    if (!this.child) this.start();
    const payload = JSON.stringify({ jsonrpc: "2.0", method, params });
    this.child.stdin.write(`${payload}\n`);
  }

  async stop() {
    if (!this.child) return;
    try {
      await this.request("pointer/shutdown", {});
    } catch {
      // ignore
    }
    if (this.child) {
      this.child.kill();
      this.child = null;
    }
  }
}
