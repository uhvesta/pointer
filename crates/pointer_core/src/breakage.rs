//! Finds the places that an edit left broken, without a compiler: calls that no longer match a
//! function's parameters, and values built without a field that was just added.
//!
//! A language server finds these too, but only after the user saves, or not at all. These are the
//! jumps that can be offered whichever model is behind pointer.

use crate::context::{enclosing_declaration, parse_declaration_name};
use crate::history::EditHunk;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Breakage {
    /// Calls to `name` need between `required` and `total` arguments now (`None`: any number more).
    Calls { name: String, required: usize, total: Option<usize> },
    /// Values of `name` need `field` now.
    Values { name: String, field: String },
}

/// What `hunk` broke, given the lines of its file as they are now.
pub fn find_breakages(hunk: &EditHunk, lines: &[String]) -> Vec<Breakage> {
    let mut found = Vec::new();
    for line in &hunk.new_lines {
        let Some(name) = parse_declaration_name(line.trim()) else { continue };
        let Some(now) = arity(line, &name) else { continue };
        let before = hunk.old_lines.iter().find_map(|old| {
            (parse_declaration_name(old.trim()).as_ref() == Some(&name)).then(|| arity(old, &name))?
        });
        if before.is_some_and(|before| before != now) {
            found.push(Breakage::Calls { name, required: now.0, total: now.1 });
        }
    }

    if let Some(head) = enclosing_declaration(lines, hunk.start_line)
        && (has_word(head, "struct") || has_word(head, "interface"))
        && let Some(name) = parse_declaration_name(head.trim())
    {
        let had: Vec<&str> = hunk.old_lines.iter().filter_map(|line| required_field(line)).collect();
        let has: Vec<&str> = hunk.new_lines.iter().filter_map(|line| required_field(line)).collect();
        // A renamed field is a rename, and handled as one.
        if had.iter().all(|field| has.contains(field)) {
            let added = has.into_iter().filter(|field| !had.contains(field));
            found.extend(added.map(|field| Breakage::Values { name: name.clone(), field: field.to_owned() }));
        }
    }
    found
}

impl Breakage {
    pub fn name(&self) -> &str {
        match self {
            Self::Calls { name, .. } | Self::Values { name, .. } => name,
        }
    }

    /// Whether `line` is a call or value of this kind, or has the new field.
    pub fn is_mentioned_in(&self, line: &str) -> bool {
        has_word(line, self.name()) || matches!(self, Self::Values { field, .. } if has_word(line, field))
    }

    /// Whether `lines[at]` is one of the places that is broken.
    pub fn is_at(&self, lines: &[String], at: usize) -> bool {
        let Some(line) = lines.get(at) else { return false };
        match self {
            Self::Calls { name, required, total } => {
                parse_declaration_name(line.trim()).as_ref() != Some(name)
                    && list_after(line, name, false)
                        .is_some_and(|args| args.len() < *required || total.is_some_and(|total| args.len() > total))
            }
            Self::Values { name, field } => {
                let opens = line.trim_end().ends_with('{') || line.contains('}');
                let is_value = line.contains(&format!("{name} {{")) || line.contains(&format!(": {name} = {{"));
                if !opens || !is_value || ["struct", "impl", "fn", "interface"].iter().any(|w| has_word(line, w)) {
                    return false;
                }
                let Some(body) = braces_after(lines, at, name) else { return false };
                !has_word(&body, field) && !body.contains("..")
            }
        }
    }
}

fn has_word(line: &str, word: &str) -> bool {
    line.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == word)
}

/// How many arguments a declaration needs, and how many it takes at most.
fn arity(line: &str, name: &str) -> Option<(usize, Option<usize>)> {
    let params = list_after(line, name, true)?;
    let is_receiver = |p: &str| {
        let p = p.trim_start_matches(['&', ' ']).trim_start_matches("mut ");
        p == "self" || p == "cls" || p.starts_with("self:") || p.starts_with("this:")
    };
    let params: Vec<&String> = params.iter().filter(|p| !is_receiver(p)).collect();
    let takes_more = |p: &&String| p.starts_with('*') || p.starts_with("...") || p.contains("...");
    let is_optional = |p: &&String| takes_more(p) || p.contains('=') || p.contains("?:");
    let required = params.iter().filter(|p| !is_optional(p)).count();
    let total = (!params.iter().any(takes_more)).then_some(params.len());
    Some((required, total))
}

/// The items between the brackets that follow `name`, when they close on the same line.
fn list_after(line: &str, name: &str, is_declaration: bool) -> Option<Vec<String>> {
    let mut from = 0;
    let open = loop {
        let at = from + line[from..].find(name)?;
        let starts_a_word = !line[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
        let rest = &line[at + name.len()..];
        // Generic parameters come in between.
        let skip = if is_declaration && rest.starts_with('<') { rest.find('>')? + 1 } else { 0 };
        if starts_a_word && rest[skip..].starts_with('(') {
            break at + name.len() + skip;
        }
        from = at + name.len();
    };
    let (mut items, mut item, mut depth, mut quote) = (Vec::new(), String::new(), 1_i32, None);
    let mut previous = ' ';
    for c in line[open + 1..].chars() {
        let is_escaped = previous == '\\';
        match (quote, c) {
            (Some(q), _) if c == q && !is_escaped => quote = None,
            (Some(_), _) => {}
            // A lone ' is a Rust lifetime.
            (None, '"' | '`') => quote = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, '<') if is_declaration => depth += 1,
            (None, '>') if is_declaration && previous != '-' && previous != '=' => depth -= 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, ',') if depth == 1 => {
                items.push(std::mem::take(&mut item).trim().to_owned());
                previous = c;
                continue;
            }
            _ => {}
        }
        if depth == 0 {
            items.push(item.trim().to_owned());
            items.retain(|item| !item.is_empty());
            return Some(items);
        }
        item.push(c);
        previous = c;
    }
    None
}

/// The text between the braces that open after `name` on `lines[at]`.
fn braces_after(lines: &[String], at: usize, name: &str) -> Option<String> {
    let start = lines[at].find(name)?;
    let (mut depth, mut body) = (0_i32, String::new());
    for (i, line) in lines[at..].iter().take(60).enumerate() {
        for c in line[if i == 0 { start } else { 0 }..].chars() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            if depth == 0 && c == '}' {
                return Some(body);
            }
            if depth > 0 {
                body.push(c);
            }
        }
        body.push('\n');
    }
    None
}

/// The name in `pub name: Type,` or `name: type;`, unless the field is optional.
fn required_field(line: &str) -> Option<&str> {
    let line = line.trim().trim_start_matches("pub ").trim_start_matches("readonly ");
    let (name, rest) = line.split_once(':')?;
    let is_name = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    (is_name && !rest.starts_with(':')).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_owned).collect()
    }

    /// What replacing the line `old` by `new` in `text` (which has `new`) breaks.
    fn breakages(text: &str, old: &str, new: &str) -> Vec<Breakage> {
        let text = lines(text);
        let start_line = text.iter().position(|l| l == new.split('\n').next().unwrap()).unwrap();
        let hunk = EditHunk {
            uri: "a".into(),
            start_line,
            old_lines: if old.is_empty() { vec![] } else { lines(old) },
            new_lines: lines(new),
            ..EditHunk::default()
        };
        find_breakages(&hunk, &text)
    }

    fn broken_lines(breakage: &Breakage, text: &str) -> Vec<usize> {
        let text = lines(text);
        (0..text.len()).filter(|&i| breakage.is_at(&text, i)).collect()
    }

    #[test]
    fn calls_with_too_few_or_too_many_arguments() {
        let new = "pub fn load(path: &Path, map: HashMap<String, u8>) -> u8 {";
        let found = breakages(new, "pub fn load(path: &Path) -> u8 {", new);
        assert_eq!(found, [Breakage::Calls { name: "load".into(), required: 2, total: Some(2) }]);
        let calls = "load(p);\nload(p, m);\nreload(p);\nload(f(a, b), \"x, y\");\nload(\n    p\n);\nfn load(p: P) {}\nload();";
        assert_eq!(broken_lines(&found[0], calls), [0, 8]);
    }

    #[test]
    fn a_new_optional_parameter_breaks_nothing() {
        let new = "def fetch(self, url, timeout=5.0, **rest):";
        let found = breakages(new, "def fetch(self, url):", new);
        assert_eq!(found, [Breakage::Calls { name: "fetch".into(), required: 1, total: None }]);
        assert!(broken_lines(&found[0], "client.fetch(url)\nclient.fetch(url, 3, x=1)").is_empty());
        let new = "export function run(a: string, b?: number) {";
        assert!(broken_lines(&breakages(new, "export function run(a: string) {", new)[0], "run(a)").is_empty());
        // A changed body or return type is no change to the parameters.
        assert!(breakages("fn f(a: u8) -> u8 {", "fn f(a: u8) {", "fn f(a: u8) -> u8 {").is_empty());
    }

    #[test]
    fn values_without_the_new_field() {
        let text = "struct Options {\n    verbose: bool,\n    dry_run: bool,\n}";
        let found = breakages(text, "", "    dry_run: bool,");
        assert_eq!(found, [Breakage::Values { name: "Options".into(), field: "dry_run".into() }]);
        let uses = "let a = Options { verbose: true };\nlet b = Options {\n    verbose: true,\n    dry_run: false,\n};\n\
                    let c = Options { verbose: true, ..d };\nimpl Options {\nfn f() -> Options {\nlet e = Options {\n    verbose: true,\n};";
        assert_eq!(broken_lines(&found[0], uses), [0, 8]);

        let text = "export interface Invoice {\n  id: string;\n  currency: string;\n}";
        let found = breakages(text, "", "  currency: string;");
        assert_eq!(broken_lines(&found[0], "const a: Invoice = {\n  id: \"\",\n};\nf(a: Invoice) {"), [0]);
        assert!(breakages("interface A {\n  b?: string;\n}", "", "  b?: string;").is_empty());
    }
}
