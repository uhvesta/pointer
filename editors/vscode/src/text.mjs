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

/** Where Tab leads: `src/a.ts:12`, or `new file src/b.ts` for one that it will create. */
export const placeOf = ({ uri, position, is_new }) => (is_new ? `new file ${uri}` : `${uri}:${position.line + 1}`);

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

const isWordAt = (text, at) => at >= 0 && at < text.length && /[\p{L}\p{N}_$]/u.test(text[at]);

/**
 * Restate edits within one line in whole words, for drawing them: `userId` becoming `accountId`
 * reads better than `user` becoming `account`. Edits of the same word become one.
 */
export function inWholeWords(lineText, edits) {
  const ordered = sortEditsDescending(edits).reverse();
  const words = ordered.map(({ range, newText }) => {
    let [from, to] = [range.start.character, range.end.character];
    if (from === to && !isWordAt(lineText, from - 1) && !isWordAt(lineText, to)) return { from, to, newText };
    if (isWordAt(newText, 0) || isWordAt(lineText, from)) while (isWordAt(lineText, from - 1)) from--;
    if (isWordAt(newText, newText.length - 1) || isWordAt(lineText, to - 1)) while (isWordAt(lineText, to)) to++;
    const before = lineText.slice(from, range.start.character);
    return { from, to, newText: before + newText + lineText.slice(range.end.character, to), range };
  });
  const merged = [];
  for (const [i, word] of words.entries()) {
    const last = merged.at(-1);
    if (!last || last.to <= word.from) {
      merged.push({ ...word, edits: [ordered[i]] });
      continue;
    }
    last.edits.push(ordered[i]);
    last.to = Math.max(last.to, word.to);
    let at = last.from;
    last.newText = "";
    for (const { range, newText } of last.edits) {
      last.newText += lineText.slice(at, range.start.character) + newText;
      at = range.end.character;
    }
    last.newText += lineText.slice(at, last.to);
  }
  return merged.map(({ from, to, newText }) => ({ from, to, newText }));
}

/** The start of `text`, on one line, for a label beside the code. */
export function shorten(text, length = 60) {
  const line = text.replaceAll(/\s+/g, " ").trim();
  return line.length <= length ? line : `${line.slice(0, length - 1).trimEnd()}…`;
}

/** One-line label for a proposed edit, so the user can see what Tab will do. */
export function describeEdit(edit) {
  const lines = edit.newText.split("\n");
  if (edit.newText === "") return "delete";
  const first = lines.find((l) => l.trim() !== "") ?? "";
  const extra = lines.filter((l) => l.trim() !== "").length - 1;
  return extra > 0 ? `${first.trim()}  (+${extra} more line${extra === 1 ? "" : "s"})` : first;
}
