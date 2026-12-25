//! Places where someone left code out on purpose: `todo!()`, a body that only throws "not
//! implemented", or one that holds nothing but a comment with TODO in it. A TODO next to code that
//! does its work is a note for later, and no blank.

use crate::context::parse_declaration_name;

/// A place where code is still to be written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blank {
    pub line: usize,
    /// What the user wrote there about it, if anything.
    pub says: Option<String>,
    /// The function or type that it is in.
    pub name: Option<String>,
}

/// All blanks in the file `uri`. `code` is `lines` without what is in strings and comments.
pub fn find_blanks(lines: &[String], code: &[String], uri: &str) -> Vec<Blank> {
    let extension = uri.rsplit('.').next().unwrap_or_default();
    let mut found: Vec<Blank> = Vec::new();
    let mut last_body = None;
    for (line, (text, code_here)) in lines.iter().zip(code).enumerate() {
        let is_stub = is_stub_anywhere(code_here, extension);
        let says = said_in_todo(text, code_here);
        if !is_stub && says.is_none() && !stops_the_program(text, code_here) {
            continue;
        }
        let body = opening_of(code, line, extension);
        if !is_stub {
            // Several comments in one body are one blank.
            let Some(body) = body.filter(|body| last_body != Some(*body)) else { continue };
            let is_left_to_others = body > 0 && lines[body - 1].contains("abstractmethod");
            // An `else` that gives up is a guard, not a function to write.
            let is_guard = says.is_none() && parse_declaration_name(lines[body].trim()).is_none();
            if is_left_to_others || is_guard || !is_alone(code, line, extension) {
                continue;
            }
            last_body = Some(body);
        }
        let name = body.and_then(|body| parse_declaration_name(lines[body].trim()));
        found.push(Blank { line, says: says.flatten(), name });
    }
    found
}

/// What the language has for exactly this. It can stand anywhere, such as in one arm of a `match`.
fn is_stub_anywhere(code: &str, extension: &str) -> bool {
    match extension {
        "rs" => code.contains("todo!(") || code.contains("unimplemented!("),
        "kt" => code.contains("TODO("),
        _ => false,
    }
}

/// `Some` for a line with nothing but a comment that says TODO, with what comes after that word.
fn said_in_todo(text: &str, code: &str) -> Option<Option<String>> {
    if !code.trim().is_empty() {
        return None;
    }
    let at = ["TODO", "FIXME"].iter().filter_map(|word| Some(text.find(word)? + word.len())).min()?;
    let mut rest = &text[at..];
    if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    // Some say whose it is: TODO(sam)
    if let Some(after) = rest.strip_prefix('(').and_then(|rest| rest.split_once(')')) {
        rest = after.1;
    }
    let says = rest.trim_matches(|c: char| c.is_whitespace() || ":-*/>".contains(c));
    Some((!says.is_empty()).then(|| says.to_owned()))
}

fn stops_the_program(text: &str, code: &str) -> bool {
    let code = code.trim();
    if code.contains("raise NotImplementedError") {
        return true;
    }
    let stops = ["panic(", "throw ", "raise "].iter().any(|word| code.contains(word));
    let text = text.to_lowercase();
    stops && ["not implemented", "unimplemented", "notimplemented", "todo"].iter().any(|word| text.contains(word))
}

fn is_blank(code: &str) -> bool {
    // Quotes are left of a text that documents the function.
    code.trim_matches(['"', '\'', ' ', '\t']).is_empty()
}

fn indent(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// The line that opens the body which `line` is in, when nothing but comments is in between.
fn opening_of(code: &[String], line: usize, extension: &str) -> Option<usize> {
    if extension != "py" && opens_and_closes(&code[line]) {
        return Some(line);
    }
    let above = (0..line).rev().find(|i| !is_blank(&code[*i]))?;
    let opens = if extension == "py" { ':' } else { '{' };
    code[above].trim_end().ends_with(opens).then_some(above)
}

/// `func Load() { panic("todo") }`
fn opens_and_closes(code: &str) -> bool {
    code.find('{').zip(code.rfind('}')).is_some_and(|(open, close)| open < close)
}

/// Whether nothing else is in the body that `line` is in, from there on.
fn is_alone(code: &[String], line: usize, extension: &str) -> bool {
    if extension != "py" && opens_and_closes(&code[line]) {
        return true;
    }
    let is_filler = |code: &str| is_blank(code) || (extension == "py" && ["pass", "..."].contains(&code.trim()));
    match (line + 1..code.len()).find(|i| !is_filler(&code[*i])) {
        // A comment can be indented in any way, so go by the line that opens the body.
        Some(below) if extension == "py" => {
            opening_of(code, line, extension).is_some_and(|open| indent(&code[below]) <= indent(&code[open]))
        }
        Some(below) => code[below].trim_start().starts_with('}'),
        None => extension == "py",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::words::lines_of_code;

    fn blanks(uri: &str, text: &str) -> Vec<(usize, Option<String>, Option<String>)> {
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let found = find_blanks(&lines, &lines_of_code(&lines, uri), uri);
        found.into_iter().map(|blank| (blank.line, blank.name, blank.says)).collect()
    }

    fn some(text: &str) -> Option<String> {
        Some(text.to_owned())
    }

    #[test]
    fn what_stands_in_for_code_is_a_blank() {
        let go = "func Load() Config {\n\t// TODO: read PORT\n\t// TODO: read DATABASE\n}\n\n\
                  func Open(path string) (*Store, error) {\n\tpanic(\"not implemented\")\n}\n\nfunc Close() { panic(\"TODO\") }\n";
        assert_eq!(blanks("a.go", go), [
            (1, some("Load"), some("read PORT")),
            (6, some("Open"), None),
            (9, some("Close"), None),
        ]);
        let rust = "fn size(s: Shape) -> f64 {\n    match s {\n        Shape::Dot => 0.0,\n        _ => todo!(),\n    }\n}\n";
        assert_eq!(blanks("a.rs", rust), [(3, None, None)]);
        let python = "def load():\n    \"\"\"Read the settings.\"\"\"\n    raise NotImplementedError\n\n\
                      def save(x):\n    # TODO(sam) - write them back\n    pass\n\ndef drop():\n    # TODO: remove it\n    ...\n";
        assert_eq!(blanks("a.py", python), [
            (2, some("load"), None),
            (5, some("save"), some("write them back")),
            (9, some("drop"), some("remove it")),
        ]);
        let script = "export function load(): Config {\n  throw new Error(\"Not implemented\");\n}\n";
        assert_eq!(blanks("a.ts", script), [(1, some("load"), None)]);
    }

    #[test]
    fn notes_guards_and_abstract_methods_are_none() {
        let go = "// TODO: split this file\npackage main\n\nfunc main() {\n\trun()\n\t// TODO: stop gracefully\n}\n\n\
                  func size(k int) int {\n\tif k == 1 {\n\t\treturn 8\n\t}\n\tpanic(\"not implemented\")\n}\n";
        assert_eq!(blanks("a.go", go), []);
        let python = "class Store:\n    @abstractmethod\n    def load(self):\n        raise NotImplementedError\n\n\
                      def size(kind):\n    if kind == 1:\n        return 8\n    raise NotImplementedError(kind)\n";
        assert_eq!(blanks("a.py", python), []);
        assert_eq!(blanks("a.py", "if fast:\n    run()\nelse:\n    raise NotImplementedError\n"), []);
        assert_eq!(blanks("a.rs", "fn main() {\n    println!(\"todo!()\"); // todo!()\n}\n"), []);
    }
}
