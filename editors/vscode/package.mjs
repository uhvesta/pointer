/**
 * Build `pointer-<platform>.vsix`, which holds the extension and the release build of `pointerd`:
 *
 *   npm run package
 *   code --install-extension pointer-*.vsix
 */

import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "../..");
const isWindows = process.platform === "win32";
const binary = isWindows ? "pointerd.exe" : "pointerd";
const target = `${process.platform}-${process.arch}`;
const run = (command, args, cwd) => execFileSync(command, args, { cwd, stdio: "inherit", shell: isWindows });

run("cargo", ["build", "--release", "--locked", "--package", "pointer_daemon"], root);
mkdirSync(path.join(here, "bin"), { recursive: true });
copyFileSync(path.join(root, "target/release", binary), path.join(here, "bin", binary));
chmodSync(path.join(here, "bin", binary), 0o755);
copyFileSync(path.join(root, "LICENSE.txt"), path.join(here, "LICENSE.txt"));

const vsce = ["--yes", "@vscode/vsce@4.1.1", "package", "--target", target, "--out", `pointer-${target}.vsix`];
run("npx", [...vsce, "--no-dependencies"], here);
