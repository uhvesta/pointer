#!/usr/bin/env node
/**
 * What a release needs, on this computer or on GitHub's. It publishes nothing: .github/workflows/release.yml does.
 *
 *   node tools/release.mjs version 0.2.0            set the version everywhere
 *   node tools/release.mjs pack BINARIES            write release/ from BINARIES/<triple>/pointerd and pointer-tune
 *   node tools/release.mjs formula SHA256SUMS [URL] print the Homebrew formula for the archives with those sums
 */

import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { chmodSync, cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { packageExtension } from "../editors/vscode/package.mjs";
import { licenses } from "./licenses.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const HOME = "https://github.com/uhvesta/pointer";
const PLATFORMS = {
  "aarch64-apple-darwin": "darwin-arm64",
  "x86_64-apple-darwin": "darwin-x64",
  "aarch64-unknown-linux-gnu": "linux-arm64",
  "x86_64-unknown-linux-gnu": "linux-x64",
  "x86_64-pc-windows-msvc": "win32-x64",
};

const read = (file) => readFileSync(path.join(root, file), "utf8");
const VERSION = /^version = "(\d+\.\d+\.\d+)"$/m;

function currentVersion() {
  const [, version] = VERSION.exec(read("Cargo.toml"));
  const extension = JSON.parse(read("editors/vscode/package.json")).version;
  if (extension !== version) throw new Error(`Cargo.toml says ${version}, and VS Code's package.json says ${extension}`);
  return version;
}

function setVersion(version) {
  if (!/^\d+\.\d+\.\d+$/.test(version ?? "")) throw new Error("say which version, such as 0.2.0");
  const write = (file, text) => writeFileSync(path.join(root, file), text);
  write("Cargo.toml", read("Cargo.toml").replace(VERSION, `version = "${version}"`));
  write("editors/vscode/package.json", read("editors/vscode/package.json").replace(/("version": )"[^"]*"/, `$1"${version}"`));
  execFileSync("cargo", ["update", "--workspace"], { cwd: root, stdio: "inherit" });
}

function sum(file) {
  return createHash("sha256").update(readFileSync(file)).digest("hex");
}

function pack(binaries) {
  const version = currentVersion();
  const out = path.join(root, "release");
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out);
  for (const [triple, platform] of Object.entries(PLATFORMS)) {
    const from = path.resolve(binaries, triple);
    if (!existsSync(from)) {
      console.warn(`Left out ${triple}: ${from} is missing`);
      continue;
    }
    const isWindows = platform.startsWith("win32");
    packageExtension({ platform, triple, pointerd: path.join(from, isWindows ? "pointerd.exe" : "pointerd"), folder: out });
    if (isWindows) continue; // The extension is all there is for Windows.
    const name = `pointer-${version}-${triple}`;
    const folder = path.join(out, name);
    for (const program of ["pointerd", "pointer-tune"]) {
      cpSync(path.join(from, program), path.join(folder, "bin", program));
      chmodSync(path.join(folder, "bin", program), 0o755);
    }
    cpSync(path.join(out, `pointer-${platform}.vsix`), path.join(folder, "share/pointer/pointer.vsix"));
    cpSync(path.join(root, "editors/nvim"), path.join(folder, "share/pointer/nvim"), { recursive: true });
    for (const file of ["README.md", "LICENSE.txt"]) cpSync(path.join(root, file), path.join(folder, file));
    writeFileSync(path.join(folder, "LICENSES-OF-CRATES.txt"), licenses(triple));
    execFileSync("tar", ["-czf", `${name}.tar.gz`, name], { cwd: out });
    rmSync(folder, { recursive: true });
  }
  const sums = readdirSync(out).sort().map((file) => `${sum(path.join(out, file))}  ${file}\n`);
  writeFileSync(path.join(out, "SHA256SUMS"), sums.join(""));
  process.stdout.write(sums.join(""));
}

function formula(sums, url = `${HOME}/releases/download/v${currentVersion()}`) {
  const version = currentVersion();
  const fills = { HOME, URL: url, VERSION: version };
  for (const line of sums.trim().split("\n")) {
    const [digest, file] = line.split("  ");
    fills[file.replace(`pointer-${version}-`, "").replace(".tar.gz", "")] = digest;
  }
  return read("tools/pointer.rb.in").replace(/@([\w-]+)@/g, (_, name) => {
    if (!fills[name]) throw new Error(`there is no checksum for ${name}`);
    return fills[name];
  });
}

const [command, ...args] = process.argv.slice(2);
if (command === "version") setVersion(args[0]);
else if (command === "pack") pack(args[0]);
else if (command === "formula") process.stdout.write(formula(readFileSync(args[0], "utf8"), args[1]));
else throw new Error("say what to do: version, pack or formula");
