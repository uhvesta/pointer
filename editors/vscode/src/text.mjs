/** Pure text, position and path helpers. No `vscode` import, so plain Node can test them. */

import path from "node:path";

/** Convert a VS Code column (UTF-16 code units) to a `pointerd` column (Unicode code points). */
export function toDaemonColumn(lineText, utf16Column) {
  let points = 0;
  for (let i = 0; i < utf16Column && i < lineText.length; points++) {
    i += lineText.codePointAt(i) > 0xffff ? 2 : 1;
  }
  return points;
}

/** Convert a `pointerd` column (Unicode code points) to a VS Code column (UTF-16 code units). */
export function toEditorColumn(lineText, codePointColumn) {
  let units = 0;
  for (let points = 0; points < codePointColumn && units < lineText.length; points++) {
    units += lineText.codePointAt(units) > 0xffff ? 2 : 1;
  }
  return units;
}

/**
 * Name a file the way the daemon's workspace index does: relative to the root with forward
 * slashes, or absolute when it is outside the root. Using one name for both stops the open file
 * from also being treated as a separate, unopened one.
 */
export function toDaemonUri(root, fsPath, pathApi = path) {
  if (!root) return fsPath;
  const rel = pathApi.relative(root, fsPath);
  if (!rel || rel === ".." || rel.startsWith(`..${pathApi.sep}`) || pathApi.isAbsolute(rel)) {
    return fsPath;
  }
  return rel.split(pathApi.sep).join("/");
}

/** Resolve a daemon file name to an absolute path. */
export function toFsPath(root, uri, pathApi = path) {
  return !root || pathApi.isAbsolute(uri) ? uri : pathApi.join(root, uri);
}

/** Order edits last-first, so applying one never moves the next. */
export function sortEditsDescending(edits) {
  return [...edits].sort(
    (a, b) =>
      b.range.start.line - a.range.start.line || b.range.start.character - a.range.start.character
  );
}

function isSubsequence(needle, haystack) {
  let i = 0;
  for (const ch of haystack) {
    if (i < needle.length && needle[i] === ch) i++;
  }
  return i >= needle.length;
}

/**
 * Whether VS Code will draw `edit` as ghost text with the cursor at `cursor`.
 *
 * VS Code silently draws nothing for other edits: the range has to sit on the cursor's line, the
 * text before the cursor has to be unchanged, and the text after it has to survive in order.
 */
export function isGhostText(lineText, edit, cursor) {
  const { start, end } = edit.range;
  if (start.line !== cursor.line || end.line !== cursor.line) return false;
  if (start.character > cursor.character || end.character < cursor.character) return false;
  const before = lineText.slice(start.character, cursor.character);
  const after = lineText.slice(cursor.character, end.character);
  if (!edit.newText.startsWith(before)) return false;
  const inserted = edit.newText.slice(before.length);
  return inserted !== after && isSubsequence(after, inserted);
}

/** One-line label for a proposed edit, so the user can see what Tab will do. */
export function describeEdit(edit) {
  const lines = edit.newText.split("\n");
  if (edit.newText === "") return "delete";
  const first = lines.find((l) => l.trim() !== "") ?? "";
  const extra = lines.filter((l) => l.trim() !== "").length - 1;
  return extra > 0 ? `${first.trim()}  (+${extra} more line${extra === 1 ? "" : "s"})` : first;
}
