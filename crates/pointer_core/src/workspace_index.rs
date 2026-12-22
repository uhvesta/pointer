//! Fast, zero-dependency on-disk workspace indexer for cross-file intent inference.
//!
//! Cursor Tab feels magical across files because it knows about callers, types, and
//! implementations even in files you haven't opened yet. `WorkspaceIndex` scans a
//! workspace root (skipping build/VCS directories and large/binary files), extracts:
//! 1. Compact symbol outlines (`struct`, `fn`, `class`, `interface`, `type`, `def`, `func`)
//! 2. An inverted identifier index (`symbol -> Vec<SymbolHit>`) for sub-millisecond
//!    cross-file reference lookup when `EditHistory` detects a changed symbol.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::context::{parse_declaration_name, split_lines};
use crate::history::extract_identifiers;

const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_HITS_PER_SYMBOL: usize = 128;
/// When more lines than this change at once, the whole file is indexed again.
const MAX_LINES_AT_ONCE: usize = 40;
const MAX_INDEXED_FILES: usize = 2_000;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    ".next",
    ".venv",
    "venv",
    "__pycache__",
    "vendor",
    "upstream",
    ".cache",
];

const SOURCE_EXTS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "c", "h", "cc", "cpp", "hpp",
    "java", "kt", "swift", "rb", "lua", "zig", "cs", "php",
];

/// A single indexed file on disk.
#[derive(Clone, Debug)]
pub struct IndexedFile {
    pub relative_uri: String,
    pub lines: Vec<String>,
    /// Compact signature/outline lines `(0-indexed line, trimmed signature)`.
    pub outline: Vec<(usize, String)>,
}

/// A symbol occurrence in an indexed workspace file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolHit {
    pub uri: String,
    pub line: usize,
}

/// In-memory inverted index over workspace source files.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceIndex {
    root: Option<PathBuf>,
    files: HashMap<String, IndexedFile>,
    /// Tracks symbols indexed per file so re-indexing removes stale hits in O(file symbols).
    file_symbols: HashMap<String, Vec<String>>,
    /// Maps identifier -> list of `(uri, 0-indexed line)` hits.
    inverted: HashMap<String, Vec<SymbolHit>>,
    /// Maps the name of a type or function to the places that declare it.
    declarations: HashMap<String, Vec<SymbolHit>>,
}

impl WorkspaceIndex {
    /// Scan and index source files under `root`.
    pub fn index_directory(&mut self, root: &Path) {
        self.root = Some(root.to_path_buf());
        self.files.clear();
        self.file_symbols.clear();
        self.inverted.clear();
        self.declarations.clear();

        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if self.files.len() >= MAX_INDEXED_FILES {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if !name_str.starts_with('.') && !SKIP_DIRS.contains(&name_str.as_ref()) {
                        stack.push(path);
                    }
                } else if meta.is_file()
                    && meta.len() <= MAX_FILE_BYTES
                    && is_source_file(&path)
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    self.index_file_content(rel, &text);
                }
            }
        }
    }

    /// Add or refresh a single file in the index. Most keys change one line, and then only that line
    /// is looked at again.
    pub fn index_file_content(&mut self, relative_uri: String, text: &str) {
        let lines = split_lines(text);
        let outline = extract_outline(&lines);
        if let Some(file) = self.files.get_mut(&relative_uri).filter(|file| file.lines.len() == lines.len()) {
            let changed: Vec<usize> = (0..lines.len()).filter(|&i| file.lines[i] != lines[i]).collect();
            if changed.len() <= MAX_LINES_AT_ONCE {
                let old = std::mem::replace(&mut file.lines, lines);
                let new: Vec<String> = changed.iter().map(|&i| file.lines[i].clone()).collect();
                file.outline = outline;
                for (at, new) in changed.into_iter().zip(&new) {
                    self.replace_line(&relative_uri, at, &old[at], new);
                }
                return;
            }
        }
        self.forget_symbols(&relative_uri);
        let mut seen_syms = BTreeSet::new();

        for (line_idx, line) in lines.iter().enumerate() {
            if let Some(name) = declared_name(line) {
                let hit = SymbolHit { uri: relative_uri.clone(), line: line_idx };
                seen_syms.insert(name.clone());
                self.declarations.entry(name).or_default().push(hit);
            }
            let idents = extract_identifiers(std::slice::from_ref(line));
            for ident in idents {
                seen_syms.insert(ident.clone());
                let entry = self.inverted.entry(ident).or_default();
                if entry.len() < MAX_HITS_PER_SYMBOL {
                    entry.push(SymbolHit {
                        uri: relative_uri.clone(),
                        line: line_idx,
                    });
                }
            }
        }

        self.file_symbols
            .insert(relative_uri.clone(), seen_syms.into_iter().collect());
        self.files.insert(
            relative_uri.clone(),
            IndexedFile {
                relative_uri,
                lines,
                outline,
            },
        );
    }

    fn replace_line(&mut self, uri: &str, line: usize, old: &str, new: &str) {
        let hit = SymbolHit { uri: uri.to_owned(), line };
        let forget = |index: &mut HashMap<String, Vec<SymbolHit>>, name: &str| {
            if let Some(hits) = index.get_mut(name) {
                hits.retain(|h| *h != hit);
                if hits.is_empty() {
                    index.remove(name);
                }
            }
        };
        // In the order of the lines, as if the whole file had been read again.
        let place = |hits: &[SymbolHit]| {
            let later = |h: &SymbolHit| h.uri == uri && h.line > line;
            hits.iter().position(later).unwrap_or(hits.len())
        };
        if let Some(name) = declared_name(old) {
            forget(&mut self.declarations, &name);
        }
        let (gone, come) = (extract_identifiers(&[old.to_owned()]), extract_identifiers(&[new.to_owned()]));
        for name in gone.difference(&come) {
            forget(&mut self.inverted, name);
        }
        let mut names: Vec<String> = Vec::new();
        for name in come.difference(&gone) {
            let hits = self.inverted.entry(name.clone()).or_default();
            if hits.len() < MAX_HITS_PER_SYMBOL {
                hits.insert(place(hits), hit.clone());
            }
            names.push(name.clone());
        }
        if let Some(name) = declared_name(new) {
            let hits = self.declarations.entry(name.clone()).or_default();
            hits.insert(place(hits), hit.clone());
            names.push(name);
        }
        let known = self.file_symbols.entry(uri.to_owned()).or_default();
        for name in names {
            if !known.contains(&name) {
                known.push(name);
            }
        }
    }

    /// Remove a file and all of its inverted symbol hits from the index.
    pub fn remove_file(&mut self, relative_uri: &str) {
        self.files.remove(relative_uri);
        self.forget_symbols(relative_uri);
    }

    fn forget_symbols(&mut self, uri: &str) {
        for symbol in self.file_symbols.remove(uri).unwrap_or_default() {
            for index in [&mut self.inverted, &mut self.declarations] {
                if let Some(hits) = index.get_mut(&symbol) {
                    hits.retain(|h| h.uri != uri);
                    if hits.is_empty() {
                        index.remove(&symbol);
                    }
                }
            }
        }
    }

    /// Where `name` is declared as a type, a function or a constant.
    pub fn declarations_of(&self, name: &str) -> &[SymbolHit] {
        self.declarations.get(name).map_or(&[], Vec::as_slice)
    }

    /// Return deterministic compact outlines `(uri, outline)` for unopened files whose
    /// filename stem matches `imports`.
    pub fn find_imported_outlines(
        &self,
        imports: &BTreeSet<String>,
        exclude_uris: &BTreeSet<String>,
        max_files: usize,
    ) -> Vec<(String, String)> {
        if imports.is_empty() || max_files == 0 {
            return Vec::new();
        }
        let mut uris: Vec<&String> = self.files.keys().collect();
        uris.sort();
        let mut out = Vec::new();
        for uri in uris {
            if exclude_uris.contains(uri.as_str()) {
                continue;
            }
            let stem = uri
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(uri.as_str())
                .split('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if stem.len() >= 3 && imports.contains(&stem) && let Some(outline) = self.format_outline(uri, 12) {
                out.push((uri.clone(), outline));
                if out.len() >= max_files {
                    break;
                }
            }
        }
        out
    }

    /// Find occurrences of any symbol in `symbols`, excluding `exclude_uris`.
    pub fn find_symbol_hits(
        &self,
        symbols: &BTreeSet<String>,
        exclude_uris: &BTreeSet<String>,
        limit: usize,
    ) -> Vec<(String, SymbolHit)> {
        let mut results = Vec::new();
        for sym in symbols {
            if let Some(hits) = self.inverted.get(sym) {
                for hit in hits {
                    if exclude_uris.contains(&hit.uri) {
                        continue;
                    }
                    results.push((sym.clone(), hit.clone()));
                    if results.len() >= limit {
                        return results;
                    }
                }
            }
        }
        results
    }

    pub fn file(&self, uri: &str) -> Option<&IndexedFile> {
        self.files.get(uri)
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Return a compact outline (type/function signatures) for a file if indexed.
    pub fn format_outline(&self, uri: &str, max_lines: usize) -> Option<String> {
        let file = self.files.get(uri)?;
        if file.outline.is_empty() {
            return None;
        }
        let mut out = String::new();
        for (line_idx, sig) in file.outline.iter().take(max_lines) {
            out.push_str(&format!("{:>4} | {sig}\n", line_idx + 1));
        }
        Some(out)
    }
}

/// The name that `line` gives to a type, a function or a constant that other code may use.
fn declared_name(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.starts_with("impl") {
        return None;
    }
    if let Some(name) = parse_declaration_name(trimmed) {
        return Some(name);
    }
    if let Some(name) = method_name(trimmed) {
        return Some(name);
    }
    // At the top level only: inside a function these are nobody else's business.
    let rest = line.strip_prefix("export ").or_else(|| line.strip_prefix("pub ")).unwrap_or(line);
    let rest = rest.strip_prefix("const ").or_else(|| rest.strip_prefix("static "))?;
    let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    (!name.is_empty()).then_some(name)
}

/// The name in `public static String shortDate(Instant when) {` or `apply(code: string): void {`.
fn method_name(line: &str) -> Option<String> {
    const NOT_NAMES: [&str; 14] = [
        "if", "for", "while", "switch", "match", "catch", "return", "new", "else", "do", "with", "using", "function",
        "sizeof",
    ];
    let (before, _) = line.strip_suffix('{')?.split_once('(')?;
    let is_plain = |c: char| c.is_ascii_alphanumeric() || " _<>[],*&:?".contains(c);
    let words: Vec<&str> = before.split_whitespace().collect();
    let name = words.last()?.trim_start_matches(['*', '&']);
    let is_name = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let is_code = before.chars().all(is_plain) && words.iter().all(|w| !NOT_NAMES.contains(w));
    (is_name && !name.is_empty() && is_code).then(|| name.to_owned())
}

fn is_source_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| SOURCE_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Extract compact top-level / member declaration signatures across common languages.
pub fn extract_outline(lines: &[String]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
            continue;
        }
        let is_decl = trimmed.starts_with("pub fn ")
            || trimmed.starts_with("pub async fn ")
            || trimmed.starts_with("fn ")
            || trimmed.starts_with("async fn ")
            || trimmed.starts_with("pub struct ")
            || trimmed.starts_with("struct ")
            || trimmed.starts_with("pub enum ")
            || trimmed.starts_with("enum ")
            || trimmed.starts_with("pub trait ")
            || trimmed.starts_with("trait ")
            || trimmed.starts_with("impl ")
            || trimmed.starts_with("impl<")
            || trimmed.starts_with("export function ")
            || trimmed.starts_with("export async function ")
            || trimmed.starts_with("export interface ")
            || trimmed.starts_with("export type ")
            || trimmed.starts_with("export class ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with("interface ")
            || trimmed.starts_with("class ")
            || trimmed.starts_with("def ")
            || trimmed.starts_with("async def ")
            || trimmed.starts_with("func ")
            || trimmed.starts_with("type ");
        if is_decl {
            let sig = trimmed.trim_end_matches('{').trim().to_owned();
            out.push((idx, sig));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_unopened_workspace_files_and_finds_symbol_hits() {
        let mut index = WorkspaceIndex::default();
        index.index_file_content(
            "src/unopened_caller.rs".into(),
            "use crate::types::ButtonProps;\n\npub fn render_dialog() -> ButtonProps {\n    ButtonProps { label: \"OK\".into() }\n}\n",
        );

        let mut syms = BTreeSet::new();
        syms.insert("ButtonProps".into());
        let exclude = BTreeSet::new();

        let hits = index.find_symbol_hits(&syms, &exclude, 10);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].1.uri, "src/unopened_caller.rs");

        let outline = index.format_outline("src/unopened_caller.rs", 10).unwrap();
        assert!(outline.contains("pub fn render_dialog() -> ButtonProps"));
    }

    #[test]
    fn a_line_at_a_time_leads_to_the_same_index_as_the_whole_file() {
        let texts = [
            "fn alpha() {}\nlet total = compute(items);\nfn omega() {}\ntotal",
            "fn alpha() {}\nlet total = compute(other);\nfn omega() {}\ntotal",
            "fn alpha_two() {}\nlet total = compute(alpha);\nfn omega() {}\ntotal",
            "struct Gamma {\nlet total = compute(alpha);\nfn alpha() {}\ntotal compute",
            "\n\n\n",
            "fn alpha() {}\nlet total = compute(items);\nfn omega() {}\ntotal",
        ];
        let mut typed = WorkspaceIndex::default();
        typed.index_file_content("other.rs".into(), "fn compute() { alpha(); }");
        for text in texts {
            typed.index_file_content("a.rs".into(), text);
            let mut read = WorkspaceIndex::default();
            read.index_file_content("other.rs".into(), "fn compute() { alpha(); }");
            read.index_file_content("a.rs".into(), text);
            assert_eq!(typed.inverted, read.inverted);
            assert_eq!(typed.declarations, read.declarations);
            assert_eq!(typed.files["a.rs"].outline, read.files["a.rs"].outline);
        }
        typed.remove_file("a.rs");
        assert!(typed.inverted.values().chain(typed.declarations.values()).flatten().all(|h| h.uri == "other.rs"));
    }

    #[test]
    fn incremental_reindex_and_imported_outlines() {
        let mut index = WorkspaceIndex::default();
        index.index_file_content(
            "src/auth_utils.rs".into(),
            "pub fn old_helper() -> bool { true }\n",
        );
        index.index_file_content(
            "src/auth_utils.rs".into(),
            "pub fn verify_token(tok: &str) -> bool { !tok.is_empty() }\n",
        );
        let mut old_q = BTreeSet::new();
        old_q.insert("old_helper".into());
        assert!(index.find_symbol_hits(&old_q, &BTreeSet::new(), 8).is_empty());

        let mut imports = BTreeSet::new();
        imports.insert("auth_utils".into());
        let outlines = index.find_imported_outlines(&imports, &BTreeSet::new(), 3);
        assert_eq!(outlines.len(), 1);
        assert_eq!(outlines[0].0, "src/auth_utils.rs");
        assert!(outlines[0].1.contains("verify_token"));

        index.remove_file("src/auth_utils.rs");
        assert!(index.find_imported_outlines(&imports, &BTreeSet::new(), 3).is_empty());
    }
}
