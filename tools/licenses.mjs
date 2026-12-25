/** The licences of the crates that a build for `triple` holds. Most ask to come along with it. */

import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

export function licenses(triple) {
  const cargo = (...args) => execFileSync("cargo", [...args, "--locked"], { cwd: root, encoding: "utf8", maxBuffer: 1 << 28 });
  const tree = cargo("tree", "--workspace", "--target", triple, "--edges", "normal", "--prefix", "none", "--format", "{p}");
  const used = new Set(tree.split("\n").map((line) => line.split(" ").slice(0, 2).join(" ")));
  const { packages } = JSON.parse(cargo("metadata", "--format-version", "1", "--filter-platform", triple));
  const parts = packages
    .filter((one) => one.source && used.has(`${one.name} v${one.version}`))
    .map((one) => {
      const folder = path.dirname(one.manifest_path);
      const files = readdirSync(folder).filter((name) => /^(licen[cs]e|copying|notice|copyright)/i.test(name)).sort();
      const texts = files.flatMap((name) => {
        try {
          return [`--- ${name}\n${readFileSync(path.join(folder, name), "utf8").trim()}`];
        } catch {
          return []; // A folder of licences, which the files next to it name.
        }
      });
      return [`${one.name} ${one.version} (${one.license ?? "see below"})`, one.repository ?? "", ...texts].join("\n");
    });
  return `pointer is made with these crates.\n\n${parts.join(`\n\n${"=".repeat(80)}\n\n`)}\n`;
}
