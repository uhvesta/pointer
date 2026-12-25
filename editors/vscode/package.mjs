/**
 * Build `pointer-<platform>.vsix`, which holds the extension and the release build of `pointerd`:
 *
 *   npm run package
 *   code --install-extension pointer-*.vsix
 */

import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { licenses } from "../../tools/licenses.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "../..");
const isWindows = process.platform === "win32";
const run = (command, args, cwd) => execFileSync(command, args, { cwd, stdio: "inherit", shell: isWindows });

/** Package the extension for `platform`, such as `darwin-arm64`, with a `pointerd` built for `triple`. */
export function packageExtension({ platform, triple, pointerd, folder = here }) {
  const bin = path.join(here, "bin");
  rmSync(bin, { recursive: true, force: true });
  mkdirSync(bin);
  const to = path.join(bin, platform.startsWith("win32") ? "pointerd.exe" : "pointerd");
  copyFileSync(pointerd, to);
  chmodSync(to, 0o755);
  copyFileSync(path.join(root, "LICENSE.txt"), path.join(here, "LICENSE.txt"));
  writeFileSync(path.join(here, "LICENSES-OF-CRATES.txt"), licenses(triple));
  const file = path.relative(here, path.join(folder, `pointer-${platform}.vsix`));
  run("npx", ["--yes", "@vscode/vsce@4.1.1", "package", "--target", platform, "--out", file, "--no-dependencies"], here);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  run("cargo", ["build", "--release", "--locked", "--package", "pointer_daemon"], root);
  const [, triple] = /^host: (.*)$/m.exec(execFileSync("rustc", ["-vV"], { encoding: "utf8" }));
  packageExtension({
    platform: `${process.platform}-${process.arch}`,
    triple: triple.trim(),
    pointerd: path.join(root, "target/release", isWindows ? "pointerd.exe" : "pointerd"),
  });
}
