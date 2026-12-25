//! Finds what code already uses but nobody has written yet: a module that an import names, a
//! function that is called, a method on a type. For people who write from the top down.
//!
//! Offering to create a file that should not be there is worse than offering nothing. So whatever
//! may come from a library, be generated, or be a typo is left alone.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use crate::context::parse_declaration_name;
use crate::known::{is_function_everywhere, is_go_package, is_python_library};
use crate::manifest::{Manifest, covers};
use crate::types::{Diagnostic, DiagnosticSeverity, DocumentUri, Position};
use crate::words::{code_only, is_keyword, is_script, lines_of_code};
use crate::workspace_index::WorkspaceIndex;

/// Code that something else in the project waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missing {
    /// The file where it belongs.
    pub uri: DocumentUri,
    /// That file doesn't exist yet.
    pub is_new: bool,
    /// Where in the file to write it.
    pub position: Position,
    /// What is used from it.
    pub names: Vec<String>,
    /// Where: `(file, line)`, the lines that import it included.
    pub uses: Vec<(DocumentUri, usize)>,
    /// The line of `uses` in each file that uses it first, apart from imports.
    first_use: usize,
}

impl Missing {
    /// Add what another file uses from the same place.
    pub(crate) fn join(&mut self, other: Self) {
        let names: Vec<String> = other.names.into_iter().filter(|name| !self.names.contains(name)).collect();
        self.names.extend(names);
        self.uses.extend(other.uses);
        self.first_use = self.first_use.min(other.first_use);
    }
}

const MOST_CALLS: usize = 20;

/// What there is to look in.
pub struct Project<'a> {
    pub index: &'a WorkspaceIndex,
    pub manifests: &'a BTreeMap<DocumentUri, Manifest>,
    /// The text of a file, as it is in the editor if it is open there.
    pub lines_of: &'a dyn Fn(&str) -> Option<&'a [String]>,
}

/// A module of the project that code asks for by name.
struct Wanted {
    import: Range<usize>,
    /// The files that are that module, of those the project has.
    found: Vec<DocumentUri>,
    /// Where to create it.
    create: DocumentUri,
    /// What stands in front of its names, such as `store.`.
    qualifier: Option<String>,
    /// Names that are imported: what the module calls them, and what they are called here.
    names: Vec<(String, String)>,
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Where `word` stands on its own in `text`.
pub(crate) fn places_of<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word).map(|(at, _)| at).filter(move |&at| {
        !text[..at].ends_with(is_word) && !text[at + word.len()..].starts_with(is_word)
    })
}

/// Where the word at the end of `text` begins.
fn last_word_start(text: &str) -> usize {
    text.trim_end_matches(is_word).len()
}

fn word_at(text: &str) -> &str {
    &text[..text.find(|c| !is_word(c)).unwrap_or(text.len())]
}

fn extension(uri: &str) -> &str {
    uri.rsplit(['/', '\\']).next().and_then(|name| name.rsplit_once('.')).map_or("", |(_, extension)| extension)
}

fn folder(uri: &str) -> &str {
    uri.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
}

/// `relative` seen from `folder`, or `None` when it leads out of the project.
fn resolve(folder: &str, relative: &str) -> Option<String> {
    let mut parts: Vec<&str> = folder.split('/').filter(|part| !part.is_empty()).collect();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    let path = parts.join("/");
    Some(if folder.starts_with('/') { format!("/{path}") } else { path })
}

fn camel_case(name: &str) -> String {
    let parts = name.split(['_', '-']).filter(|part| !part.is_empty());
    parts.map(|part| part[..1].to_uppercase() + &part[1..]).collect()
}

/// Whether one slip of the finger turns `a` into `b`. A plural or another number is no slip.
fn is_typo_of(a: &str, b: &str) -> bool {
    if a.len().abs_diff(b.len()) > 4 || a.get(..1) != b.get(..1) && a.get(1..) != b.get(1..) && a.get(2..) != b.get(2..) {
        return false;
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a == b || a.len().min(b.len()) < 4 || a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let end = a[start..].iter().rev().zip(b[start..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[start..a.len() - end], &b[start..b.len() - end]);
    match (x, y) {
        ([one], []) | ([], [one]) => *one != 's' && !one.is_ascii_digit(),
        ([one], [other]) => !one.is_ascii_digit() && !other.is_ascii_digit(),
        ([p, q], [r, s]) => p == s && q == r,
        _ => false,
    }
}

impl<'a> Project<'a> {
    fn lines(&self, uri: &str) -> Option<&'a [String]> {
        (self.lines_of)(uri)
    }

    /// Whether the project has a file at `uri` with something in it.
    fn has(&self, uri: &str) -> bool {
        self.lines(uri).is_some_and(|lines| lines.iter().any(|line| !line.trim().is_empty()))
    }

    fn having(&self, candidates: impl IntoIterator<Item = String>) -> Vec<DocumentUri> {
        candidates.into_iter().filter(|uri| self.has(uri)).collect()
    }

    /// The files right in `folder` whose names end in `end`.
    fn files_in(&self, folder: &str, end: &str) -> Vec<DocumentUri> {
        let is_in = |uri: &&String| self::folder(uri) == folder && uri.ends_with(end) && self.has(uri);
        self.index.uris().filter(is_in).cloned().collect()
    }

    fn is_on_disk(&self, path: &str) -> bool {
        let at = Path::new(path);
        self.index.root().map(|root| root.join(at)).is_some_and(|at| at.exists())
    }

    /// Whether there is source code of the kind `end` right in `folder`, known or not.
    fn has_on_disk(&self, folder: &str, end: &str) -> bool {
        let entries = self.index.root().map(|root| std::fs::read_dir(root.join(folder)));
        let mut entries = entries.into_iter().flatten().flatten().flatten();
        entries.any(|entry| {
            let is_empty = entry.metadata().is_ok_and(|meta| meta.len() == 0);
            entry.file_name().to_string_lossy().ends_with(end) && !is_empty
        })
    }

    fn manifest_for(&self, uri: &str) -> Option<(&str, &Manifest)> {
        let above = self.manifests.iter().filter(|(at, _)| covers(at, uri));
        above.max_by_key(|(at, _)| at.len()).map(|(at, manifest)| (at.as_str(), manifest))
    }
}

/// What the code in `uri` uses and the project doesn't have, in the order in which it is used.
/// `errors` are those that the editor shows in that file.
pub fn find_missing(project: &Project, uri: &str, errors: &[Diagnostic]) -> Vec<Missing> {
    let Some(lines) = project.lines(uri) else { return Vec::new() };
    let code = lines_of_code(lines, uri);
    let wanted = match extension(uri) {
        "go" => go_imports(project, uri, lines, &code),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => script_imports(project, uri, lines),
        "py" => python_imports(project, uri, &code),
        "rs" => rust_modules(project, uri, &code),
        "java" | "kt" => java_imports(project, uri, &code),
        "rb" => ruby_requires(project, uri, lines),
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" => c_includes(project, uri, lines, &code),
        _ => Vec::new(),
    };
    let mut found: Vec<Missing> = Vec::new();
    let mut add = |missing: Missing| match found.iter_mut().find(|m| m.uri == missing.uri) {
        Some(earlier) => earlier.join(missing),
        None => found.push(missing),
    };
    for wanted in wanted {
        if let Some(missing) = unmet(project, uri, &code, wanted) {
            add(missing);
        }
    }
    if ["go", "py", "rs"].contains(&extension(uri)) || is_script(extension(uri)) {
        for (name, uses) in undeclared_calls(project, uri, &code) {
            add(in_file(project, uri, name, uri, uses));
        }
    }
    for (name, at, owner) in errors.iter().filter_map(name_in_error) {
        let uses = vec![at];
        match owner {
            Some(owner) => {
                let [declared] = project.index.declarations_of(&owner) else { continue };
                let mut missing = in_file(project, &declared.uri, name, uri, uses);
                let home = project.lines(&declared.uri).unwrap_or_default();
                if let Some(inside) = end_of_type(&declared.uri, home, declared.line, &owner) {
                    missing.position = inside;
                }
                add(missing);
            }
            None if project.index.declarations_of(&name).is_empty() && !is_near_known(project, &name) => {
                // An unknown package is not something to declare in this file.
                let is_called = |line: &String| places_of(line, &name).any(|at| !line[at + name.len()..].starts_with(['.', ':']));
                if code.get(at).is_some_and(is_called) {
                    add(in_file(project, uri, name, uri, uses));
                }
            }
            None => {}
        }
    }
    found.sort_by_key(|missing| missing.first_use);
    found
}

/// Something to write in `home`, which the project has.
fn in_file(project: &Project, home: &str, name: String, user: &str, uses: Vec<usize>) -> Missing {
    let lines = project.lines(home).unwrap_or_default();
    Missing {
        uri: home.to_owned(),
        is_new: false,
        position: place_for(home, lines, &uses),
        names: vec![name],
        first_use: uses.first().copied().unwrap_or(0),
        uses: uses.into_iter().map(|line| (user.to_owned(), line)).collect(),
    }
}

/// The end of the last line within the type `owner`, declared on line `at`, where its methods are.
/// Go has them outside.
fn end_of_type(uri: &str, lines: &[String], at: usize, owner: &str) -> Option<Position> {
    let code = lines_of_code(lines, uri);
    let is_last_impl = |line: &String| line.starts_with("impl") && !line.contains(" for ") && places_of(line, owner).next().is_some();
    let start = match extension(uri) {
        "go" => return None,
        "rs" => code.iter().rposition(is_last_impl)?,
        _ => at,
    };
    let indent = |line: &str| line.len() - line.trim_start().len();
    let end = if extension(uri) == "py" {
        let is_outside = |line: &String| !line.trim().is_empty() && indent(line) <= indent(&code[start]);
        code[start + 1..].iter().position(is_outside).map_or(lines.len(), |after| start + 1 + after)
    } else {
        let mut depth = 0;
        let mut is_close = |line: &String| {
            let before = depth;
            depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
            before > 0 && depth <= 0
        };
        start + code[start..].iter().position(&mut is_close)?
    };
    let last = lines[..end].iter().rposition(|line| !line.trim().is_empty()).filter(|last| *last >= start)?;
    Some(Position::new(last, lines[last].chars().count()))
}

/// The end of the line after which to add to a file: its last one, unless that is part of something
/// that comes last for a reason.
fn place_for(uri: &str, lines: &[String], uses: &[usize]) -> Position {
    let is_last_part = |(i, line): (usize, &String)| match extension(uri) {
        // What a script does at the top level needs its functions above it.
        "py" => line.starts_with("if __name__") || (uses.contains(&i) && !line.starts_with([' ', '\t'])),
        "rs" => line.starts_with("#[cfg(test)]"),
        _ => false,
    };
    let end = lines.iter().enumerate().position(is_last_part).unwrap_or(lines.len());
    let last = lines[..end].iter().rposition(|line| !line.trim().is_empty()).unwrap_or(0);
    Position::new(last, lines.get(last).map_or(0, |line| line.chars().count()))
}

/// What `wanted` is used for in `code`, if some of that is not there.
fn unmet(project: &Project, uri: &str, code: &[String], wanted: Wanted) -> Option<Missing> {
    let is_import = |line: usize| wanted.import.contains(&line);
    let mut used: Vec<(String, usize)> = Vec::new();
    for (i, line) in code.iter().enumerate().filter(|(i, _)| !is_import(*i)) {
        if let Some(qualifier) = &wanted.qualifier {
            used.extend(members(line, qualifier).into_iter().map(|name| (name, i)));
        }
        for (name, local) in &wanted.names {
            if places_of(line, local).any(|at| !line[..at].ends_with('.')) {
                used.push((name.clone(), i));
            }
        }
    }
    if !wanted.found.is_empty() {
        let texts: Vec<&[String]> = wanted.found.iter().filter_map(|uri| project.lines(uri)).collect();
        let passes_on = |line: &String| {
            let line = line.trim();
            line.starts_with("export *") || (line.starts_with("from ") && line.ends_with("import *"))
                || (line.starts_with("pub use") && line.ends_with("*;")) || line.contains("module.exports")
                || line.contains("__getattr__")
        };
        let all = || texts.iter().copied().flatten();
        if all().any(passes_on) {
            return None;
        }
        // Any mention will do: there are more ways to declare a name than are worth knowing.
        used.retain(|(name, _)| !all().any(|line| places_of(line, name).next().is_some()));
        let words: BTreeSet<&str> = all().flat_map(|line| line.split(|c| !is_word(c))).collect();
        used.retain(|(name, _)| !words.iter().any(|word| is_typo_of(name, word)));
    }
    let first_use = used.first()?.1;
    let mut names: Vec<String> = Vec::new();
    let mut uses: Vec<(DocumentUri, usize)> = Vec::new();
    for (name, line) in used {
        if !names.contains(&name) {
            names.push(name);
        }
        if !uses.iter().any(|(_, at)| *at == line) {
            uses.push((uri.to_owned(), line));
        }
    }
    let Some(home) = wanted.found.last() else {
        uses.extend(wanted.import.map(|line| (uri.to_owned(), line)));
        let is_known = project.lines(&wanted.create).is_some();
        if !is_known && (project.is_on_disk(&wanted.create) || has_near_name(project, &wanted.create)) {
            return None;
        }
        return Some(Missing { uri: wanted.create, is_new: !is_known, position: Position::default(), names, uses, first_use });
    };
    let position = place_for(home, project.lines(home)?, &[]);
    Some(Missing { uri: home.clone(), is_new: false, position, names, uses, first_use })
}

/// Whether a file next to `uri` has nearly the same name.
fn has_near_name(project: &Project, uri: &str) -> bool {
    let stem = |uri: &str| uri[folder(uri).len()..].trim_start_matches('/').split('.').next().unwrap_or_default().to_owned();
    project.index.uris().any(|other| folder(other) == folder(uri) && is_typo_of(&stem(uri), &stem(other)))
}

fn is_near_known(project: &Project, name: &str) -> bool {
    project.index.declared_names().any(|known| is_typo_of(name, known))
}

/// The names behind `qualifier` in `line`: `Open` for `store.Open(…)`, `A` and `B` for `store::{A, B}`.
fn members(line: &str, qualifier: &str) -> Vec<String> {
    let own = qualifier.trim_end_matches(['.', ':']);
    let mut found = Vec::new();
    for at in places_of(line, own) {
        let (before, after) = (&line[..at], &line[at + own.len()..]);
        let Some(rest) = after.strip_prefix(&qualifier[own.len()..]) else { continue };
        if before.ends_with('.') || (before.ends_with("::") && !before.ends_with("crate::") && !before.ends_with("self::")) {
            continue;
        }
        if let Some((list, _)) = rest.strip_prefix('{').and_then(|rest| rest.split_once('}')) {
            found.extend(list.split(',').map(|item| word_at(item.trim()).to_owned()));
        } else {
            found.push(word_at(rest).to_owned());
        }
    }
    found.retain(|name| !name.is_empty() && name != "self" && !name.starts_with("__"));
    found
}

/// Go: packages below the module that `go.mod` names, and those that are used but not imported yet.
fn go_imports(project: &Project, uri: &str, lines: &[String], code: &[String]) -> Vec<Wanted> {
    let Some((at, Manifest { name: Some(module), .. })) = project.manifest_for(uri) else { return Vec::new() };
    let root = folder(at);
    let mut wanted = Vec::new();
    let mut imported = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut in_block = false;
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim();
        in_block = (in_block || line.starts_with("import (")) && !line.starts_with(')');
        let spec = line.strip_prefix("import ").or(in_block.then_some(line));
        let Some((alias, rest)) = spec.and_then(|spec| spec.split_once('"')) else { continue };
        let Some((path, _)) = rest.split_once('"') else { continue };
        let is_version = |part: &str| part.strip_prefix('v').is_some_and(|n| n.parse::<u32>().is_ok());
        let last = path.rsplit('/').find(|part| !is_version(part)).unwrap_or(path);
        let name = if alias.trim().is_empty() { last } else { alias.trim() };
        imported.insert(name.to_owned());
        let Some(below) = path.strip_prefix(module.as_str()).and_then(|rest| rest.strip_prefix('/')) else { continue };
        if name == "_" || name == "." {
            continue;
        }
        wanted.extend(go_package(project, join(root, below), name, i..i + 1));
    }
    // `config.Load()` before anyone thought of the import, which Go's tools add on saving.
    for (i, line) in code.iter().enumerate() {
        for (at, _) in line.match_indices('.') {
            let start = last_word_start(&line[..at]);
            let name = &line[start..at];
            let is_exported = line[at + 1..].starts_with(|c: char| c.is_ascii_uppercase());
            let is_plain = name.starts_with(|c: char| c.is_ascii_lowercase()) && !line[..start].ends_with(['.', ')', ']']);
            if !is_exported || !is_plain || name.len() < 2 || imported.contains(name) || is_go_package(name) || is_keyword(name) || !seen.insert(name) {
                continue;
            }
            // Anything else it can be is mentioned without a dot somewhere, such as where it gets its value.
            let is_bare = |line: &String| places_of(line, name).any(|at| !line[at + name.len()..].starts_with('.'));
            let is_dependency = project.manifest_for(uri).is_some_and(|(_, manifest)| {
                let parts = |d: &String| d.split(['/', ' ', '-', '.']).any(|part| part.eq_ignore_ascii_case(name));
                manifest.dependencies.iter().any(parts)
            });
            if code.iter().any(is_bare) || is_dependency || !project.index.declarations_of(name).is_empty() {
                continue;
            }
            imported.insert(name.to_owned());
            let is_it = |folder: &str| folder.rsplit('/').next() == Some(name);
            let there = project.index.uris().map(|uri| folder(uri)).find(|folder| is_it(folder));
            let has_internal = project.index.uris().any(|uri| uri.starts_with(&join(root, "internal/")));
            let new = if has_internal { join(root, &format!("internal/{name}")) } else { join(root, name) };
            wanted.extend(go_package(project, there.map_or(new, str::to_owned), name, i..i));
        }
    }
    wanted
}

fn go_package(project: &Project, folder: String, name: &str, import: Range<usize>) -> Option<Wanted> {
    let mut found = project.files_in(&folder, ".go");
    found.retain(|uri| !uri.ends_with("_test.go"));
    let last = folder.rsplit('/').next().unwrap_or(name).to_owned();
    let own = join(&folder, &format!("{last}.go"));
    // The file that the package is named after comes last, which is where to add things.
    found.sort_by_key(|uri| *uri == own);
    let is_elsewhere = found.is_empty() && project.has_on_disk(&folder, ".go");
    let qualifier = Some(format!("{name}."));
    (!is_elsewhere).then_some(Wanted { import, found, create: own, qualifier, names: Vec::new() })
}

/// JavaScript and TypeScript: `import … from "./store"` and `require("./store")`.
fn script_imports(project: &Project, uri: &str, lines: &[String]) -> Vec<Wanted> {
    const EXTENSIONS: [&str; 13] =
        ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "d.ts", "json", "vue", "svelte", "astro"];
    const LONGEST_IMPORT: usize = 40;
    let mut wanted = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim_start();
        let is_require = line.contains("require(") && ["const ", "let ", "var "].iter().any(|start| line.starts_with(start));
        if !line.starts_with("import ") && !line.starts_with("import{") && !is_require {
            continue;
        }
        let mut statement = String::new();
        let mut end = i;
        for (j, line) in lines.iter().enumerate().skip(i).take(LONGEST_IMPORT) {
            statement.push_str(line.trim());
            statement.push(' ');
            end = j + 1;
            if line.contains(['"', '\'']) {
                break;
            }
        }
        let Some((clause, from)) = statement.split_once(['"', '\'']) else { continue };
        let Some((path, _)) = from.split_once(['"', '\'']) else { continue };
        let Some(base) = path.starts_with('.').then(|| resolve(folder(uri), path)).flatten() else { continue };
        let clause = clause.trim_start_matches("import").trim_start_matches(" type ");
        let clause = clause.trim_start_matches("const ").trim_start_matches("let ").trim_start_matches("var ");
        let clause = clause.trim_end().trim_end_matches('(').trim_end_matches("require").trim_end().trim_end_matches(['=', ' ']);
        let clause = clause.trim_end_matches("from").trim();
        let (mut names, mut qualifier) = (Vec::new(), None);
        let (outside, list) = match clause.split_once('{') {
            Some((outside, rest)) => (outside, rest.split('}').next().unwrap_or_default()),
            None => (clause, ""),
        };
        for item in list.split(',').map(str::trim).filter(|item| !item.is_empty()) {
            let item = item.trim_start_matches("type ");
            let (name, local) = item.split_once(" as ").or_else(|| item.split_once(':')).unwrap_or((item, item));
            names.push((name.trim().to_owned(), local.trim().to_owned()));
        }
        for item in outside.split(',').map(str::trim).filter(|item| !item.is_empty()) {
            match item.strip_prefix("* as ") {
                Some(name) => qualifier = Some(format!("{}.", name.trim())),
                None if is_require => qualifier = Some(format!("{item}.")),
                None => names.push(("default".to_owned(), item.to_owned())),
            }
        }

        let (stem, given) = match extension(&base) {
            given @ ("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx") => (&base[..base.len() - given.len() - 1], given),
            // Styles, pictures and data are not code.
            "" => (base.as_str(), ""),
            other if ["css", "scss", "sass", "less", "svg", "png", "jpg", "jpeg", "gif", "webp", "ico", "json", "html", "md",
                "txt", "wasm", "graphql", "gql", "vue", "svelte", "astro", "yaml", "yml", "node", "sql"].contains(&other) => continue,
            _ => (base.as_str(), ""),
        };
        let candidates = EXTENSIONS.iter().map(|e| format!("{stem}.{e}"));
        let in_folder = EXTENSIONS.iter().map(|e| format!("{stem}/index.{e}"));
        let candidates: Vec<String> = candidates.chain(in_folder).collect();
        let is_blank = |uri: &&String| project.lines(uri).is_some() && !project.has(uri);
        let blank = candidates.iter().find(is_blank).cloned();
        let is_elsewhere = candidates.iter().any(|c| project.lines(c).is_none() && project.is_on_disk(c));
        if is_elsewhere || stem.is_empty() || base.ends_with('/') {
            continue;
        }
        let own = extension(uri);
        let is_component = |(_, local): &(String, String)| lines.iter().any(|line| line.contains(&format!("<{local}")) && !line.contains(&format!("{local}>(")));
        let kind = match own {
            "tsx" | "jsx" if names.iter().any(is_component) => own,
            "tsx" => "ts",
            "jsx" => "js",
            own if given == "mjs" || given == "ts" || given == "tsx" => if given == "mjs" && own.ends_with("ts") { "mts" } else { given },
            own => own,
        };
        let create = blank.unwrap_or_else(|| format!("{stem}.{kind}"));
        wanted.push(Wanted { import: i..end, found: project.having(candidates), create, qualifier, names });
    }
    wanted
}

/// Python: `from store import Store`, `from .store import Store`, `import app.store`.
fn python_imports(project: &Project, uri: &str, code: &[String]) -> Vec<Wanted> {
    let mut wanted = Vec::new();
    let mut want = |module: &str, import: Range<usize>, qualifier: Option<String>, names: Vec<(String, String)>| {
        let dots = module.chars().take_while(|c| *c == '.').count();
        let path = module[dots..].replace('.', "/");
        let own = folder(uri);
        let base = if dots > 0 {
            let Some(base) = resolve(own, &"../".repeat(dots - 1)) else { return };
            base
        } else {
            let first = path.split('/').next().unwrap_or_default();
            if is_python_library(first) {
                return;
            }
            // Python looks from where the outermost package is, not from the folder of the file.
            let mut top = own;
            while project.lines(&join(top, "__init__.py")).is_some() {
                top = folder(top);
            }
            let is_there = |base: &&str| {
                let at = join(base, first);
                let is_part = |uri: &String| uri.strip_prefix(&at).is_some_and(|rest| rest.starts_with('/') || rest == ".py");
                project.index.uris().any(is_part) || project.is_on_disk(&at) || project.is_on_disk(&format!("{at}.py"))
            };
            if let Some(base) = [top, own, "", "src"].iter().find(|base| is_there(base)) {
                (*base).to_owned()
            } else {
                let name = first.to_lowercase();
                let is_declared = project.manifests.values().any(|manifest| manifest.imported_names().any(|n| n.contains(&name)));
                if is_declared || is_installed(project, first) {
                    return;
                }
                let is_test = ["test", "tests"].contains(&own.rsplit('/').next().unwrap_or_default());
                if is_test { String::new() } else { top.to_owned() }
            }
        };
        if path.is_empty() {
            // `from . import store`: each name may be a file.
            for (name, local) in names {
                let create = join(&base, &format!("{name}.py"));
                let package = join(&base, "__init__.py");
                let is_exported = project.lines(&package).unwrap_or_default().iter().any(|l| places_of(l, &name).next().is_some());
                if is_exported || project.is_on_disk(&join(&base, &name)) {
                    continue;
                }
                let found = project.having([create.clone()]);
                wanted.push(Wanted { import: import.clone(), found, create, qualifier: Some(format!("{local}.")), names: Vec::new() });
            }
            return;
        }
        let at = join(&base, &path);
        let create = format!("{at}.py");
        let is_folder = project.is_on_disk(&at) || project.index.uris().any(|uri| uri.starts_with(&format!("{at}/")));
        let found = project.having([create.clone()]);
        if !is_folder || !found.is_empty() {
            wanted.push(Wanted { import, found, create, qualifier, names });
        }
    };
    let mut i = 0;
    while i < code.len() {
        let start = i;
        let mut statement = code[i].trim().to_owned();
        i += 1;
        if !statement.starts_with("from ") && !statement.starts_with("import ") {
            continue;
        }
        // Someone who tries an import has another way in mind.
        let indent = |line: &String| line.len() - line.trim_start().len();
        let above = code[..start].iter().rev().find(|line| !line.trim().is_empty() && indent(line) < indent(&code[start]));
        let is_try = above.is_some_and(|line| line.trim().starts_with("try:") || line.trim().starts_with("except"));
        while statement.contains('(') && !statement.contains(')') && i < code.len() && i - start < 40 {
            statement.push_str(code[i].trim());
            i += 1;
        }
        if let Some((module, names)) = statement.strip_prefix("from ").and_then(|rest| rest.split_once(" import ")) {
            let names = names.trim_matches(['(', ')', ' ']).split(',').map(str::trim).filter(|name| !name.is_empty());
            let names: Vec<(String, String)> = names
                .map(|item| item.split_once(" as ").unwrap_or((item, item)))
                .map(|(name, local)| (name.trim().to_owned(), local.trim().to_owned()))
                .collect();
            if !is_try && !names.iter().any(|(name, _)| name == "*") {
                want(module.trim(), start..i, None, names);
            }
        } else if let Some(modules) = statement.strip_prefix("import ") {
            for item in modules.split(',').filter(|_| !is_try) {
                let (module, local) = item.trim().split_once(" as ").unwrap_or((item.trim(), item.trim()));
                want(module, start..i, Some(format!("{}.", local.trim())), Vec::new());
            }
        }
    }
    wanted
}

/// Whether an environment inside the project has a Python library of this name.
fn is_installed(project: &Project, name: &str) -> bool {
    let Some(root) = project.index.root() else { return false };
    [".venv", "venv", "env"].iter().any(|environment| {
        let versions = std::fs::read_dir(root.join(environment).join("lib")).into_iter().flatten().flatten();
        let places = versions.map(|version| version.path().join("site-packages"));
        let on_windows = root.join(environment).join("Lib/site-packages");
        places.chain([on_windows]).any(|at| at.join(name).exists() || at.join(format!("{name}.py")).exists())
    })
}

/// Rust: `mod store;`, and `crate::store::…` for a module that is there.
fn rust_modules(project: &Project, uri: &str, code: &[String]) -> Vec<Wanted> {
    let name_of_file = uri.rsplit('/').next().unwrap_or(uri);
    let is_root = ["bin", "tests", "examples", "benches"].contains(&folder(uri).rsplit('/').next().unwrap_or_default());
    let own = if ["main.rs", "lib.rs", "mod.rs"].contains(&name_of_file) || is_root {
        folder(uri).to_owned()
    } else {
        uri.trim_end_matches(".rs").to_owned()
    };
    let mut wanted = Vec::new();
    let mut want = |folder: &str, name: &str, import: Range<usize>| {
        let (file, module) = (join(folder, &format!("{name}.rs")), join(folder, &format!("{name}/mod.rs")));
        // `core::fmt` is another one than `mod fmt`, and `fmt::Result` may be either.
        let is_other = |line: &String| {
            let line = line.trim_start().trim_start_matches("pub ");
            let path = line.strip_prefix("use ").filter(|path| !["crate::", "self::", "super::"].iter().any(|s| path.starts_with(s)));
            path.is_some_and(|path| places_of(path, name).any(|at| at > 0))
        };
        if code.iter().any(is_other) {
            return;
        }
        let is_elsewhere = [&file, &module].iter().any(|at| project.lines(at).is_none() && project.is_on_disk(at));
        let found = project.having([file.clone(), module]);
        if !is_elsewhere {
            wanted.push(Wanted { import, found, create: file, qualifier: Some(format!("{name}::")), names: Vec::new() });
        }
    };
    let mut declared = BTreeSet::new();
    for (i, line) in code.iter().enumerate() {
        let line = line.trim();
        let rest = line.strip_prefix("pub ").or_else(|| line.strip_prefix("pub(crate) ")).unwrap_or(line);
        let Some(name) = rest.strip_prefix("mod ").and_then(|rest| rest.strip_suffix(';')) else { continue };
        let is_moved = i > 0 && code[i - 1].trim_start().starts_with("#[path");
        if name.chars().all(is_word) && !is_moved {
            declared.insert(name.to_owned());
            want(&own, name, i..i + 1);
        }
    }
    // Other files get at a module by its path. It is there, but maybe not all of it.
    let Some(end) = uri.rfind("src/").map(|at| at + "src".len()) else { return wanted };
    for line in code {
        for (at, start) in line.match_indices("crate::") {
            let name = word_at(&line[at + start.len()..]);
            let files = [format!("{name}.rs"), format!("{name}/mod.rs")].map(|file| join(&uri[..end], &file));
            let is_there = files.iter().any(|file| project.has(file)) && !files.iter().any(|file| file == uri);
            if !name.is_empty() && is_there && declared.insert(name.to_owned()) {
                want(&uri[..end], name, 0..0);
            }
        }
    }
    wanted
}

/// Java and Kotlin: `import com.acme.store.Store;` where this file is in `com.acme` too.
fn java_imports(project: &Project, uri: &str, code: &[String]) -> Vec<Wanted> {
    let package = code.iter().find_map(|line| line.trim().strip_prefix("package "));
    let Some(package) = package.map(|package| package.trim_end_matches(';').trim()) else { return Vec::new() };
    let path = package.replace('.', "/");
    let Some(root) = folder(uri).strip_suffix(&path) else { return Vec::new() };
    let own: Vec<&str> = package.split('.').take(2).collect();
    let mut wanted = Vec::new();
    for (i, line) in code.iter().enumerate() {
        let Some(name) = line.trim().strip_prefix("import ") else { continue };
        let name = name.trim_end_matches(';').trim();
        let parts: Vec<&str> = name.split('.').collect();
        let class = parts.last().copied().unwrap_or_default();
        let is_ours = parts.len() > own.len() && parts.starts_with(&own) && own.len() == 2;
        if !is_ours || !class.starts_with(|c: char| c.is_ascii_uppercase()) || !project.index.declarations_of(class).is_empty() {
            continue;
        }
        let stem = format!("{root}{}", name.replace('.', "/"));
        if ["java", "kt"].iter().any(|e| project.is_on_disk(&format!("{stem}.{e}")) && project.lines(&format!("{stem}.{e}")).is_none()) {
            continue;
        }
        let create = format!("{stem}.{}", extension(uri));
        let names = vec![(class.to_owned(), class.to_owned())];
        wanted.push(Wanted { import: i..i + 1, found: project.having([create.clone()]), create, qualifier: None, names });
    }
    wanted
}

/// Ruby: `require_relative "store"`, where the file has a class or module of that name.
fn ruby_requires(project: &Project, uri: &str, lines: &[String]) -> Vec<Wanted> {
    let mut wanted = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let path = line.trim().strip_prefix("require_relative ").map(|path| path.trim_matches(['"', '\'', ' ']));
        let Some(at) = path.and_then(|path| resolve(folder(uri), path)) else { continue };
        let class = camel_case(at.trim_end_matches(".rb").rsplit('/').next().unwrap_or_default());
        let create = format!("{}.rb", at.trim_end_matches(".rb"));
        // What else is in the file can't be told from here, so one that is there is fine.
        if !project.has(&create) {
            let names = vec![(class.clone(), class)];
            wanted.push(Wanted { import: i..i + 1, found: Vec::new(), create, qualifier: None, names });
        }
    }
    wanted
}

/// C and C++: `#include "store.h"`, where names here begin with `store`.
fn c_includes(project: &Project, uri: &str, lines: &[String], code: &[String]) -> Vec<Wanted> {
    let mut wanted = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(path) = line.trim().strip_prefix("#include \"").and_then(|rest| rest.split('"').next()) else { continue };
        let Some(create) = resolve(folder(uri), path) else { continue };
        let name = path.rsplit('/').next().unwrap_or(path);
        // It may be found by way of another folder.
        if project.index.uris().any(|uri| uri.rsplit('/').next() == Some(name) && project.has(uri)) {
            continue;
        }
        let stem = name.split('.').next().unwrap_or_default().replace(['-', '_'], "").to_lowercase();
        let is_its = |word: &&str| !stem.is_empty() && word.replace('_', "").to_lowercase().starts_with(&stem);
        let words = code.iter().enumerate().filter(|(at, _)| *at != i).flat_map(|(_, line)| line.split(|c| !is_word(c)));
        let names: BTreeSet<&str> = words.filter(is_its).collect();
        let names = names.into_iter().filter(|name| project.index.declarations_of(name).is_empty());
        let names = names.map(|name| (name.to_owned(), name.to_owned())).collect();
        wanted.push(Wanted { import: i..i + 1, found: Vec::new(), create, qualifier: None, names });
    }
    wanted
}

/// Functions that `code` calls by their bare names, and that nothing in the project declares.
fn undeclared_calls(project: &Project, uri: &str, code: &[String]) -> Vec<(String, Vec<usize>)> {
    let own = extension(uri);
    let is_open_to_all = |line: &String| {
        let line = line.trim();
        line.ends_with("import *") || (line.starts_with("use ") && line.ends_with("*;")) || line.starts_with(". \"")
            || line.starts_with("import . ")
    };
    if code.iter().any(is_open_to_all) {
        return Vec::new();
    }
    let in_interface = if own == "go" { lines_of_interfaces(code) } else { BTreeSet::new() };
    let mut found: Vec<(String, Vec<usize>)> = Vec::new();
    let mut place: HashMap<&str, usize> = HashMap::new();
    for (i, line) in code.iter().enumerate().filter(|(i, _)| !in_interface.contains(i)) {
        for (open, _) in line.match_indices('(') {
            let start = last_word_start(&line[..open]);
            let name = &line[start..open];
            let is_called = is_call(line, start, name, own) && !(own == "rs" && line.trim_start().starts_with('#'));
            if !is_called || name.len() < 2 || name.starts_with("__") || is_keyword(name) || is_function_everywhere(name, own) {
                continue;
            }
            // In Rust that is a variant of an enum, or a struct without field names. In a script there
            // are many that come with it.
            if (own == "rs" || is_script(own)) && !name.starts_with(|c: char| c.is_ascii_lowercase()) {
                continue;
            }
            match place.get(name) {
                Some(&at) => found[at].1.push(i),
                None => {
                    place.insert(name, found.len());
                    found.push((name.to_owned(), vec![i]));
                }
            }
        }
    }
    if found.is_empty() {
        return found;
    }
    // A parameter, an import, a variable: whatever it is, it is mentioned without being called.
    let mut mentioned: HashSet<&str> = HashSet::new();
    for (i, line) in code.iter().enumerate() {
        let mut at = 0;
        while let Some(start) = line[at..].find(is_word).map(|start| at + start) {
            let word = word_at(&line[start..]);
            at = start + word.len();
            if in_interface.contains(&i) || !(is_call(line, start, word, own) || line[..start].ends_with('.')) {
                mentioned.insert(word);
            }
        }
    }
    let is_undeclared = |(name, _): &(String, Vec<usize>)| {
        let is_only_called = |line: &String| places_of(line, name).all(|at| is_call(line, at, name, own) || line[..at].ends_with('.'));
        let is_related = |other: &str| {
            let other = extension(other);
            other == own || (is_script(own) && is_script(other))
        };
        let elsewhere = project.index.places_of(name).iter().filter(|hit| hit.uri != uri && is_related(&hit.uri));
        let is_used_like_this = |hit: &crate::workspace_index::SymbolHit| {
            project.lines(&hit.uri).and_then(|lines| lines.get(hit.line)).is_none_or(|line| {
                is_only_called(&code_only(line, &hit.uri, &mut None))
            })
        };
        project.index.declarations_of(name).is_empty()
            && !mentioned.contains(name.as_str())
            && elsewhere.into_iter().all(is_used_like_this)
            && !is_near_known(project, name)
    };
    // Nobody writes more than this at once, and a file of generated code can have thousands.
    found.into_iter().filter(is_undeclared).take(MOST_CALLS).collect()
}


/// The lines of Go interfaces, where methods are declared that look like calls.
fn lines_of_interfaces(code: &[String]) -> BTreeSet<usize> {
    let mut found = BTreeSet::new();
    let mut depth = 0;
    for (i, line) in code.iter().enumerate() {
        if depth > 0 {
            found.insert(i);
        }
        if depth > 0 || line.trim_end().ends_with("interface {") {
            let starts = if depth > 0 { line.as_str() } else { "{" };
            depth += starts.matches('{').count() as i32 - starts.matches('}').count() as i32;
        }
    }
    found
}

/// What follows the brackets that `text` begins with, as far as they are closed on the same line.
fn behind_brackets(text: &str) -> &str {
    let mut open = 0;
    for (i, c) in text.char_indices() {
        match c {
            '(' => open += 1,
            ')' => open -= 1,
            _ => {}
        }
        if open == 0 {
            return &text[i + c.len_utf8()..];
        }
    }
    ""
}

/// Whether the `name` at `at` in `line` is called there, rather than declared or part of something.
fn is_call(line: &str, at: usize, name: &str, extension: &str) -> bool {
    let (before, after) = (&line[..at], &line[at + name.len()..]);
    if !after.starts_with('(') {
        return false;
    }
    let is_member = before.ends_with(['.', ':', '@', '$', '#', '!']);
    let word_before = before.trim_end().rsplit(|c| !is_word(c)).next().unwrap_or_default();
    let is_declared = before.ends_with(char::is_whitespace)
        && ["def", "func", "fn", "function", "class", "new", "get", "set", "static", "async", "macro_rules"].contains(&word_before)
        && word_before != "new";
    if extension == "go" && line.starts_with("func (") && before.trim_end().ends_with(')') {
        return false; // The name of a method, behind its receiver.
    }
    // `render() {` in a class, or `render(): void;` in an interface.
    let is_method = is_script(extension) && {
        let behind = behind_brackets(after).trim_start();
        behind.starts_with('{') || (behind.starts_with(':') && (before.trim().is_empty() || before.trim_end().ends_with(['{', ';', ','])))
    };
    !is_member && !is_declared && !is_method && parse_declaration_name(line.trim()).as_deref() != Some(name)
}

/// The name that an error says does not exist, its line, and the type that should have it.
fn name_in_error(error: &Diagnostic) -> Option<(String, usize, Option<String>)> {
    let message = error.message.as_str();
    if error.severity != DiagnosticSeverity::Error || message.to_lowercase().contains("did you mean") {
        return None;
    }
    let at = error.range.start.line;
    let quoted: Vec<&str> = message.split(['"', '\'', '`']).skip(1).step_by(2).collect();
    let plain = |name: &str| {
        let name = name.trim_start_matches(['*', '&']).rsplit(['.', ':']).next().unwrap_or_default();
        (!name.is_empty() && name.chars().all(is_word)).then(|| name.to_owned())
    };
    // gopls: `s.Close undefined (type *store.Store has no field or method Close)`.
    if let Some((_, rest)) = message.split_once("(type ") {
        let (owner, rest) = rest.split_once(" has no field or method ")?;
        return Some((plain(word_at(rest))?, at, Some(plain(owner)?)));
    }
    let belongs = ["does not exist on type", "Cannot access attribute", "no method named", "no function or associated item named"];
    if belongs.iter().any(|text| message.contains(text)) {
        let (name, owner) = (quoted.first()?, quoted.get(1)?);
        return Some((plain(name)?, at, Some(plain(owner)?)));
    }
    if let Some(rest) = message.strip_prefix("undefined: ") {
        let name = rest.split_whitespace().next()?;
        return (!name.contains('.')).then(|| plain(name)).flatten().map(|name| (name, at, None));
    }
    let is_unknown = ["Cannot find name", "is not defined", "cannot find function", "Undefined name", "was not declared in this scope",
        "undeclared identifier"];
    (is_unknown.iter().any(|text| message.contains(text)) && quoted.len() == 1 || message.starts_with("cannot find function"))
        .then(|| plain(quoted.first()?))
        .flatten()
        .map(|name| (name, at, None))
}

/// The name that `error` says nobody knows.
pub(crate) fn unknown_name(error: &Diagnostic) -> Option<String> {
    if let Some((name, ..)) = name_in_error(error) {
        return Some(name);
    }
    // gopls: `undefined: store.Open`.
    let name = error.message.strip_prefix("undefined: ")?.split_whitespace().next()?;
    Some(name.rsplit('.').next()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::split_lines;
    use crate::types::Range as At;

    /// What the first of `files` lacks, as `file: names`, with `+` for a new file.
    fn missing(files: &[(&str, &str)], errors: &[(usize, &str)]) -> Vec<String> {
        let mut index = WorkspaceIndex::default();
        let mut manifests = BTreeMap::new();
        for (uri, text) in files {
            if crate::manifest::is_manifest(uri) {
                manifests.insert((*uri).to_owned(), Manifest::parse(uri, text));
            } else {
                index.index_file_content((*uri).to_owned(), text);
            }
        }
        let lines_of = |uri: &str| index.file(uri).map(|file| file.lines.as_slice());
        let error = |(line, message): &(usize, &str)| Diagnostic {
            range: At::empty_at(Position::new(*line, 0)),
            severity: DiagnosticSeverity::Error,
            message: (*message).to_owned(),
            code: None,
        };
        let errors: Vec<Diagnostic> = errors.iter().map(error).collect();
        let project = Project { index: &index, manifests: &manifests, lines_of: &lines_of };
        let found = find_missing(&project, files[0].0, &errors);
        assert_eq!(split_lines(files[0].1), index.file(files[0].0).unwrap().lines);
        found.iter().map(|m| format!("{}{}: {}", if m.is_new { "+" } else { "" }, m.uri, m.names.join(" "))).collect()
    }

    const GO_MOD: (&str, &str) = ("go.mod", "module todo\n\nrequire github.com/jackc/pgx/v5 v5.9.1\n");
    const MAIN_GO: &str = "package main\n\nimport (\n\t\"log\"\n\t\"net/http\"\n\n\t\"github.com/jackc/pgx/v5\"\n\t\"todo/api\"\n\t\"todo/config\"\n\t\"todo/store\"\n)\n\nfunc main() {\n\tcfg := config.Load()\n\ts, err := store.Open(cfg.Path)\n\tif err != nil {\n\t\tlog.Fatal(err)\n\t}\n\tdefer s.Close()\n\tpgx.Connect(nil, \"\")\n\trun(http.ListenAndServe(cfg.Addr, api.New(s)))\n}\n";

    #[test]
    fn go_from_the_top_down() {
        let new = missing(&[("main.go", MAIN_GO), GO_MOD], &[]);
        assert_eq!(new, ["+config/config.go: Load", "+store/store.go: Open", "+api/api.go: New", "main.go: run"]);
        let store = ("store/sql.go", "package store\n\nfunc Open(path string) (*Store, error) {\n}\n");
        let config = ("config/config.go", "package config\n\nfunc Parse() Config {\n}\n");
        let some = missing(&[("main.go", MAIN_GO), GO_MOD, store, config], &[]);
        assert_eq!(some, ["config/config.go: Load", "+api/api.go: New", "main.go: run"]);
        // Without a go.mod nobody can say what is ours.
        assert_eq!(missing(&[("main.go", MAIN_GO)], &[]), ["main.go: run"]);
    }

    #[test]
    fn go_before_the_import_is_there() {
        let text = "package main\n\nfunc main() {\n\tcfg := config.Load()\n\tjson.Marshal(cfg)\n\tpgx.Connect()\n\tcfg.Run()\n}\n";
        assert_eq!(missing(&[("main.go", text), GO_MOD], &[]), ["+config/config.go: Load"]);
        let internal = ("internal/db/db.go", "package db\n");
        assert_eq!(missing(&[("main.go", text), GO_MOD, internal], &[]), ["+internal/config/config.go: Load"]);
    }

    #[test]
    fn typescript() {
        let text = "import express from \"express\";\nimport {\n  openStore,\n  type Todo as Item,\n} from \"./store\";\nimport { App } from \"./App\";\nimport \"./style.css\";\nimport { unused } from \"./unused\";\nimport api from './api.js';\n\nconst store = openStore();\nrender(<App />, api);\nconst x = parseInt(\"1\");\n";
        let new = missing(&[("src/main.tsx", text)], &[]);
        assert_eq!(new, ["+src/store.ts: openStore", "+src/App.tsx: App", "+src/api.ts: default", "src/main.tsx: render"]);
        let store = ("src/store/index.ts", "export function openDb() {}\n");
        let app = ("src/App.tsx", "export const App = () => null;\n");
        let api = ("src/api.ts", "export * from './v1';\n");
        assert_eq!(missing(&[("src/main.tsx", text), store, app, api], &[]), ["src/store/index.ts: openStore", "src/main.tsx: render"]);
        let typo = "import { a } from \"./stroe\";\na();\n";
        assert!(missing(&[("src/b.ts", typo), ("src/store.ts", "export const b = 1;")], &[]).is_empty());
        let node = "const { load } = require(\"./config\");\nload();\nclass A {\n  render() {\n    this.other();\n  }\n}\n";
        assert_eq!(missing(&[("app.js", node)], &[]), ["+config.js: load"]);
    }

    #[test]
    fn python() {
        let text = "import os\nimport requests\nfrom flask import Flask\nfrom store import (\n    Store,\n    open_store as opened,\n)\nfrom .config import load\nimport api.routes as routes\n\n\ndef main():\n    cfg = load(os.environ)\n    with opened(cfg) as s:\n        routes.serve(Flask(), s)\n        report(sorted([1]))\n\n\nif __name__ == \"__main__\":\n    main()\n";
        let new = missing(&[("app/main.py", text)], &[]);
        assert_eq!(new, ["+app/config.py: load", "+app/store.py: open_store", "+app/api/routes.py: serve", "app/main.py: report"]);
        // Libraries that a project depends on, whatever they are called.
        let deps = ("requirements.txt", "store-client\n");
        assert_eq!(missing(&[("app/main.py", text), deps], &[]).len(), 3);
    }

    #[test]
    fn rust() {
        let text = "mod config;\nmod store;\n#[cfg(test)]\nmod tests;\n\nuse store::{Store, Todo};\n\nfn main() {\n    let cfg = config::load();\n    let s = Store::open(&cfg.path);\n    run(s, Some(1), drop(2));\n}\n";
        let new = missing(&[("src/main.rs", text)], &[]);
        assert_eq!(new, ["+src/store.rs: Store Todo", "+src/config.rs: load", "src/main.rs: run"]);
        let store = ("src/store/mod.rs", "pub struct Store;\npub struct Todo;\n");
        let config = ("src/config.rs", "pub struct Config;\n");
        assert_eq!(missing(&[("src/main.rs", text), store, config], &[]), ["src/config.rs: load", "src/main.rs: run"]);
        let api = "use crate::store::{Store, Filter};\n\nfn list(s: &Store, f: Filter) {}\n";
        assert_eq!(missing(&[("src/api.rs", api), store], &[]), ["src/store/mod.rs: Filter"]);
    }

    #[test]
    fn other_languages() {
        let java = "package com.acme.app;\n\nimport com.acme.store.Store;\nimport com.google.common.Lists;\n\nclass Main {\n  Store store = new Store();\n}\n";
        assert_eq!(missing(&[("src/com/acme/app/Main.java", java)], &[]), ["+src/com/acme/store/Store.java: Store"]);
        let ruby = "require \"json\"\nrequire_relative \"lib/todo_store\"\n\nstore = TodoStore.new\n";
        assert_eq!(missing(&[("app.rb", ruby)], &[]), ["+lib/todo_store.rb: TodoStore"]);
        let c = "#include <stdio.h>\n#include \"store.h\"\n#include \"other.h\"\n\nint main(void) {\n  Store *s = store_open(\"a\");\n}\n";
        assert_eq!(missing(&[("src/main.c", c)], &[]), ["+src/store.h: Store store_open"]);
    }

    #[test]
    fn what_may_come_from_elsewhere_is_left_alone() {
        for (uri, text) in [
            // A parameter, a global of a test runner, a method, a macro, a name from a star import.
            ("a.ts", "function f(cb: () => void) {\n  cb();\n  expect(1);\n  a.missing();\n}\n"),
            ("a.py", "from tools import *\n\nhelper()\n"),
            ("a.rs", "use tools::*;\n\nfn a() {\n    helper();\n}\n"),
            ("b.rs", "fn a(f: impl Fn()) {\n    f();\n    vec![1];\n    println!(\"helper()\");\n    x.helper();\n    Point(1);\n}\n"),
            ("a.go", "package a\n\nfunc a(fn func()) {\n\tfn()\n\tcopy(a, b)\n\t// helper()\n\tint64(3)\n}\n"),
            ("b.ts", "interface A {\n  load(id: string): void;\n}\nif (a) {\n}\n"),
            // A slip of the finger.
            ("b.py", "def report():\n    pass\n\n\nreprot()\n"),
        ] {
            assert_eq!(missing(&[(uri, text)], &[]), Vec::<String>::new(), "{uri}");
        }
    }

    #[test]
    fn errors_name_members_and_types_that_are_missing() {
        let main = ("main.go", "package main\n\nfunc main() {\n\ts := open()\n\ts.Close()\n\tvar x Server\n}\n");
        let store = ("store/store.go", "package store\n\ntype Store struct{}\n");
        let errors = [
            (4, "s.Close undefined (type *store.Store has no field or method Close)"),
            (5, "undefined: Server"),
        ];
        assert_eq!(missing(&[main, store], &errors), ["main.go: open Server", "store/store.go: Close"]);
        let of = |message: &str| {
            let range = At::empty_at(Position::new(3, 0));
            name_in_error(&Diagnostic { range, severity: DiagnosticSeverity::Error, message: message.to_owned(), code: None })
                .map(|(name, _, owner)| format!("{}.{name}", owner.unwrap_or_default()))
        };
        assert_eq!(of("Property 'close' does not exist on type 'Store'.").unwrap(), "Store.close");
        assert_eq!(of("Cannot access attribute \"close\" for class \"Store\"").unwrap(), "Store.close");
        assert_eq!(of("no method named `close` found for struct `Store` in the current scope").unwrap(), "Store.close");
        assert_eq!(of("Cannot find name 'openStore'.").unwrap(), ".openStore");
        assert_eq!(of("\"open_store\" is not defined").unwrap(), ".open_store");
        assert_eq!(of("Cannot find name 'opneStore'. Did you mean 'openStore'?"), None);
        assert_eq!(of("Type 'string' is not assignable to type 'number'."), None);
        assert_eq!(of("undefined: store.Open"), None);
    }

    #[test]
    fn a_method_goes_inside_its_type() {
        let at = |uri: &str, text: &str, owner: &str| {
            let lines = split_lines(text);
            let line = lines.iter().position(|line| line.contains(owner)).unwrap();
            end_of_type(uri, &lines, line, owner).map(|at| (at.line, at.column))
        };
        assert_eq!(at("a.ts", "export class Store {\n  list() {\n    return [];\n  }\n}\n\nconst a = {};\n", "Store"), Some((3, 3)));
        assert_eq!(at("a.ts", "class Store {\n}\n", "Store"), Some((0, 13)));
        assert_eq!(at("a.py", "class Store:\n    def all(self):\n        return []\n\n\ndef main(): ...\n", "Store"), Some((2, 17)));
        let rust = "struct Store {\n    a: u8,\n}\n\nimpl Store {\n    fn a() {}\n}\n\nimpl Drop for Store {\n    fn drop() {}\n}\n";
        assert_eq!(at("a.rs", rust, "Store"), Some((5, 13)));
        assert_eq!(at("a.rs", "struct Store {\n    a: u8,\n}\n", "Store"), None);
        assert_eq!(at("a.go", "type Store struct {\n\ta int\n}\n", "Store"), None);
    }

    #[test]
    fn new_code_goes_above_what_has_to_come_last() {
        let place = |uri: &str, text: &str, uses: &[usize]| place_for(uri, &split_lines(text), uses).line;
        assert_eq!(place("a.go", "func a() {\n}\n\n", &[]), 1);
        assert_eq!(place("a.rs", "fn a() {}\n\n#[cfg(test)]\nmod tests {}\n", &[]), 0);
        assert_eq!(place("a.py", "import a\n\n\ndef b():\n    c()\n\n\nif __name__ == \"__main__\":\n    b()\n", &[4]), 4);
        assert_eq!(place("a.py", "import a\n\nc()\n", &[2]), 0);
    }
}
