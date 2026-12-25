//! Which words in a line of code are names that the project gave to something.

use std::collections::BTreeSet;

/// Names too common to say anything, apart from keywords.
const EVERYDAY: &[&str] = &[
    "args", "arr", "buf", "ctx", "data", "err", "error", "errors", "exists", "idx", "item", "items", "key", "kwargs",
    "len", "list", "log", "main", "map", "msg", "name", "obj", "out", "print", "println", "req", "res", "resp",
    "result", "row", "rows", "set", "test", "text", "tmp", "todo", "val", "value", "values",
];

/// The words of the languages that Pointer knows, with the types that come with them.
const KEYWORDS: &[&str] = &[
    "abstract", "and", "any", "append", "Arc", "as", "assert", "async", "auto", "await", "begin", "bool", "boolean", "Box",
    "break", "byte", "bytes", "cap", "case", "catch", "chan", "char", "class", "close", "complex", "const", "constexpr",
    "constructor", "continue", "copy", "crate", "debugger", "declare", "def", "default", "defer", "defined", "del", "delete",
    "dict", "double", "dyn", "elif", "else", "elsif", "end", "endif", "ensure", "enum", "Err", "except", "explicit",
    "export", "extends", "extern", "f32", "f64", "fallthrough", "false", "False", "final", "finally", "float", "float32",
    "float64", "fn", "for", "foreach", "friend", "from", "func", "function", "get", "global", "goto", "guard", "i128",
    "i16", "i32", "i64", "i8", "ifdef", "ifndef", "impl", "implements", "import", "include", "infer", "inline",
    "instanceof", "int", "int16", "int32", "int64", "int8", "interface", "internal", "isize", "keyof", "lambda", "let",
    "local", "long", "loop", "make", "match", "mod", "module", "move", "mut", "namespace", "native", "never", "new",
    "nil", "none", "None", "nonlocal", "not", "null", "nullptr", "number", "object", "Object", "Ok", "operator", "Option",
    "override", "package", "panic", "pass", "private", "protected", "pub", "public", "raise", "range", "readonly",
    "recover", "ref", "register", "require", "rescue", "Result", "return", "rune", "select", "self", "Self", "short",
    "signed", "sizeof", "Some", "static", "str", "string", "String", "struct", "super", "switch", "symbol",
    "synchronized", "template", "then", "this", "throw", "throws", "trait", "true", "True", "try", "type", "typedef",
    "typeof", "typename", "u128", "u16", "u32", "u64", "u8", "uint", "uint16", "uint32", "uint64", "uint8", "undefined",
    "union", "unknown", "unless", "unsafe", "unsigned", "until", "use", "using", "usize", "val", "var", "Vec", "virtual",
    "void", "volatile", "when", "where", "while", "with", "yield",
];

pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word)
}

/// Whether `word` says so little that other places with it have nothing to do with this one.
pub fn is_everyday(word: &str) -> bool {
    is_keyword(word) || EVERYDAY.contains(&word)
}

/// What a string or comment that goes on over several lines ends with.
pub type OpenText = Option<&'static str>;

pub(crate) fn is_script(extension: &str) -> bool {
    ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "vue", "svelte"].contains(&extension)
}

/// All `lines` of the file `uri` with what is in strings and comments blanked out.
pub fn lines_of_code(lines: &[String], uri: &str) -> Vec<String> {
    let mut open = None;
    lines.iter().map(|line| code_only(line, uri, &mut open)).collect()
}

/// The length of the regular expression that `text` starts with in a script, unless its `/` divides
/// what is `before` it.
fn pattern_length(text: &str, before: &str) -> Option<usize> {
    let before = before.trim_end();
    let word = before.rsplit(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default();
    let divides = if word.is_empty() { before.ends_with([')', ']', '}', '"', '\'', '`']) } else { word != "return" && word != "typeof" };
    if divides {
        return None;
    }
    let (mut is_escaped, mut is_in_set) = (false, false);
    text.char_indices().skip(1).find_map(|(at, c)| {
        let is_end = c == '/' && !is_escaped && !is_in_set;
        is_in_set = !is_escaped && (c == '[' || (is_in_set && c != ']')) || (is_escaped && is_in_set);
        is_escaped = c == '\\' && !is_escaped;
        is_end.then_some(at + 1)
    })
}

/// `line` with what is in its strings and comments blanked out, so that columns stay the same.
/// `open` says whether the line starts within one that began above it, and is kept current.
pub fn code_only(line: &str, uri: &str, open: &mut OpenText) -> String {
    if open.is_none() && !line.contains(['"', '\'', '`', '/', '#', '*', '-']) {
        return line.to_owned();
    }
    let extension = uri.rsplit('.').next().unwrap_or_default();
    let has_hash_comments = ["py", "rb", "sh", "yaml", "yml", "toml"].contains(&extension);
    let has_dash_comments = ["lua", "sql", "hs"].contains(&extension);
    let has_slash_comments = !has_hash_comments && !has_dash_comments;
    let is_script = is_script(extension);
    if open.is_none() && has_slash_comments && line.trim_start().starts_with("* ") {
        return " ".repeat(line.chars().count());
    }
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    let blank = |out: &mut String, text: &str| out.extend(text.chars().map(|_| ' '));
    while let Some(c) = rest.chars().next() {
        if let Some(end) = *open {
            // Up to where the text ends, or where a template has code in it.
            let ends = rest.find(end).unwrap_or(rest.len());
            let code = if is_script && end == "`" { rest.find("${").filter(|at| *at < ends) } else { None };
            if let Some(at) = code {
                blank(&mut out, &rest[..at + 2]);
                rest = &rest[at + 2..];
                let mut depth = 0;
                let is_end = |c: char| {
                    depth += i32::from(c == '{') - i32::from(c == '}');
                    depth < 0
                };
                let inside = rest.find(is_end).unwrap_or(rest.len());
                out.push_str(&code_only(&rest[..inside], uri, &mut None));
                rest = &rest[inside..];
                continue;
            }
            blank(&mut out, &rest[..ends]);
            rest = &rest[ends..];
            if let Some(after) = rest.strip_prefix(end) {
                // Quotes stay, so that it is clear that something was there.
                if end == "*/" { blank(&mut out, end) } else { out.push_str(end) }
                rest = after;
                *open = None;
            }
            continue;
        }
        let starts = |text: &str| rest.starts_with(text);
        if (has_slash_comments && starts("//")) || (has_hash_comments && c == '#') || (has_dash_comments && starts("--")) {
            blank(&mut out, rest);
            break;
        }
        let long = match extension {
            "py" => [("\"\"\"", "\"\"\""), ("'''", "'''")].as_slice(),
            "java" | "kt" => &[("\"\"\"", "\"\"\"")],
            "rs" => &[("r#\"", "\"#")],
            _ if is_script || extension == "go" => &[("`", "`")],
            _ => &[],
        };
        if let Some((start, end)) = long.iter().find(|(start, _)| starts(start)) {
            out.push_str(start);
            rest = &rest[start.len()..];
            *open = Some(end);
        } else if has_slash_comments && starts("/*") {
            blank(&mut out, "/*");
            rest = &rest[2..];
            *open = Some("*/");
        } else if is_script
            && c == '/'
            && let Some(length) = pattern_length(rest, &out)
        {
            // It may have quotes in it that end nowhere.
            blank(&mut out, &rest[..length]);
            rest = &rest[length..];
        } else if (c == '"' || (c == '\'' && extension != "rs"))
            && let Some(length) = quoted_length(rest, c)
        {
            // A lone ' is a Rust lifetime, or an apostrophe in text between tags.
            out.push(c);
            blank(&mut out, &rest[1..length - 1]);
            out.push(c);
            rest = &rest[length..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// The length of the string that `text` begins with, its quotes included, if it ends on this line.
fn quoted_length(text: &str, quote: char) -> Option<usize> {
    let mut is_escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        match c {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            _ if c == quote => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// The names in the code of `lines`, which are part of file `uri`.
pub fn names_in_code(lines: &[String], uri: &str) -> BTreeSet<String> {
    let mut open = None;
    let mut code: Vec<String> = lines.iter().map(|line| code_only(line, uri, &mut open)).collect();
    if open.is_some() {
        // The first quote may have been the end of something, with all the rest the wrong way round.
        code = lines.iter().map(|line| code_only(line, uri, &mut None)).collect();
    }
    let mut names = crate::history::extract_identifiers(&code);
    names.retain(|name| !is_everyday(name));
    names
}

/// Whether `line` does nothing but import, such as `use a::b;` or `"net/http"` in a Go import block.
pub fn is_import_line(line: &str) -> bool {
    let line = line.trim();
    let is_go_path = line.ends_with('"')
        && line.matches('"').count() == 2
        && line.split('"').next().is_some_and(|alias| !is_keyword(alias.trim()) && alias.trim().chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.'));
    is_go_path || ["import ", "use ", "pub use ", "from ", "#include", "require "].iter().any(|start| line.starts_with(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(uri: &str, text: &str) -> Vec<String> {
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        names_in_code(&lines, uri).into_iter().collect()
    }

    #[test]
    fn only_names_from_the_code_count() {
        let go = "package store\nimport \"net/http\"\n// Get the row of it\nrows, err := db.Query(`SELECT title\nFROM todos`, ownerId)";
        assert_eq!(names("a.go", go), ["Query", "ownerId", "store"]);
        assert_eq!(names("a.py", "raise ValueError(\"user is \\\"required\\\"\")  # says who"), ["ValueError"]);
        assert_eq!(names("a.rs", "fn keep<'a>(it: &'a Holder) { println!(\"kept it\") }"), ["Holder", "keep"]);
        assert_eq!(names("a.ts", "const label = `Hi ${userName}`;"), ["label", "userName"]);
        assert_eq!(names("a.ts", " * the best way"), Vec::<String>::new());
        assert_eq!(names("a.ts", "/* no\nway */ call(`one\ntwo ${three.four} five`, six1)"), ["call", "four", "six1", "three"]);
        assert_eq!(names("a.py", "\"\"\"Says\nhello()\n\"\"\"\nreal(1)"), ["real"]);
        assert_eq!(names("a.rs", "run(r#\"some \"json\" text\"#, more)"), ["more", "run"]);
        // A pattern with a quote in it, and a division.
        assert_eq!(names("a.ts", "text.replace(/[/`]\"\\/(ugly)/g, one);\nother()"), ["one", "other", "replace"]);
        assert_eq!(names("a.ts", "half = (total) / two / three"), ["half", "three", "total", "two"]);
        // The end of a string that began further up.
        assert_eq!(names("a.go", "in todos`)\nother()"), ["other", "todos"]);
    }

    #[test]
    fn columns_stay_the_same() {
        let line = "call(\"é, x\", other) // note";
        let code = code_only(line, "a.ts", &mut None);
        assert_eq!(code, "call(\"    \", other)        ");
    }

    #[test]
    fn import_lines() {
        for line in ["use a::b;", "\t\"net/http\"", "\t_ \"modernc.org/sqlite\"", "import x from 'y'", "from a import b"] {
            assert!(is_import_line(line), "{line}");
        }
        for line in ["fmt.Println(\"a\")", "return \"x\"", "let a = \"b\";", "a, \"b\""] {
            assert!(!is_import_line(line), "{line}");
        }
    }
}
