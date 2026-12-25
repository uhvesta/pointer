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

/// `line` with what is in its strings and comments blanked out, so that columns stay the same.
/// `in_raw` says whether the line starts within a Go string that spans lines, and is kept current.
pub fn code_only(line: &str, uri: &str, in_raw: &mut bool) -> String {
    let extension = uri.rsplit('.').next().unwrap_or_default();
    let has_hash_comments = ["py", "rb", "sh", "yaml", "yml", "toml"].contains(&extension);
    let has_dash_comments = ["lua", "sql", "hs"].contains(&extension);
    let is_go = extension == "go";
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut quote = in_raw.then_some('`');
    let mut i = 0;
    if !*in_raw && ["*", "/*"].iter().any(|start| line.trim_start().starts_with(start)) {
        return " ".repeat(chars.len());
    }
    while i < chars.len() {
        let (c, next) = (chars[i], chars.get(i + 1));
        if let Some(open) = quote {
            let is_escape = c == '\\' && open != '`';
            if c == open {
                quote = None;
            }
            out.push(if c == open { c } else { ' ' });
            if is_escape && next.is_some() {
                out.push(' ');
                i += 1;
            }
        } else if (c == '/' && next == Some(&'/') && !has_hash_comments)
            || (c == '#' && has_hash_comments)
            || (c == '-' && next == Some(&'-') && has_dash_comments)
        {
            out.extend(std::iter::repeat_n(' ', chars.len() - i));
            break;
        } else {
            // A lone ' is a Rust lifetime, and a template in JavaScript has code in it.
            let closes = || chars[i + 1..].contains(&c);
            if (c == '"' && closes()) || (c == '\'' && closes() && extension != "rs") || (c == '`' && is_go) {
                quote = Some(c);
            }
            out.push(c);
        }
        i += 1;
    }
    *in_raw = is_go && quote == Some('`');
    out
}

/// The names in the code of `lines`, which are part of file `uri`.
pub fn names_in_code(lines: &[String], uri: &str) -> BTreeSet<String> {
    let mut in_raw = false;
    let code: Vec<String> = lines.iter().map(|line| code_only(line, uri, &mut in_raw)).collect();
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
    }

    #[test]
    fn columns_stay_the_same() {
        let line = "call(\"é, x\", other) // note";
        let code = code_only(line, "a.ts", &mut false);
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
