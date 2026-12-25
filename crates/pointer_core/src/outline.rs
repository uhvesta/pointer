//! The lines of a file, away from where the user is, that say what is where. Only a model can tell
//! that a function which was just added is to be called two hundred lines further down, and it can
//! say so only about a line that it sees.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::words::{is_import_line, names_in_code};
use crate::workspace_index::declared_name;

const MOST_LINES: usize = 40;
const MOST_MENTIONS: usize = 16;
/// A name that is on more lines than this says little about any of them.
const COMMON: usize = 12;
const LONGEST: usize = 80;

/// Lines away from the user, as `(line, text)` from top to bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FarLines {
    /// Where the file's imports start and end, and what it declares. This stays the same from key to key.
    pub outline: Vec<(usize, String)>,
    /// Others that have a name in them which the user has just written or taken out.
    pub mentions: Vec<(usize, String)>,
}

/// What of the file `uri` lies outside of `region`. `code` is `lines` without what is in strings and
/// comments, and `edited` is what the last edit wrote or took out.
pub fn far_lines(lines: &[String], code: &[String], uri: &str, region: &Range<usize>, edited: &[String]) -> FarLines {
    let is_far = |i: &usize| !region.contains(i);
    let is_import = |line: &String| is_import_line(line);
    let imports = [lines.iter().position(is_import), lines.iter().rposition(is_import)];
    // Whatever starts a block at the top level counts too, such as a test or a table.
    let starts_block = |line: &str| {
        let is_top = line.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$');
        is_top && line.trim_end().ends_with(['{', '(', '[', ':'])
    };
    let is_heading = |i: &usize| declared_name(&code[*i]).is_some() || starts_block(&code[*i]);
    let mut outline: Vec<usize> = (0..code.len()).filter(is_far).filter(is_heading).collect();
    // With too many of them, the nearest are the likeliest.
    outline.sort_by_key(|&i| if i < region.start { region.start - i } else { i - region.end });
    outline.truncate(MOST_LINES);
    let outline: BTreeSet<usize> = outline.into_iter().chain(imports.into_iter().flatten().filter(is_far)).collect();

    let mut places: BTreeMap<String, Vec<usize>> =
        names_in_code(edited, uri).into_iter().map(|name| (name, Vec::new())).collect();
    for (i, line) in code.iter().enumerate() {
        let words: BTreeSet<&str> = line.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).collect();
        for word in words {
            if let Some(places) = places.get_mut(word) {
                places.push(i);
            }
        }
    }
    let mut places: Vec<Vec<usize>> = places.into_values().filter(|at| at.len() <= COMMON).collect();
    // The rarer a name, the more it says.
    places.sort_by_key(Vec::len);
    let mut mentions = BTreeSet::new();
    for i in places.into_iter().flatten().filter(|i| is_far(i) && !outline.contains(i)) {
        if mentions.len() == MOST_MENTIONS {
            break;
        }
        mentions.insert(i);
    }
    let shorten = |i: usize| (i, lines[i].trim().chars().take(LONGEST).collect());
    FarLines { outline: outline.into_iter().map(shorten).collect(), mentions: mentions.into_iter().map(shorten).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::words::lines_of_code;

    #[test]
    fn an_outline_shows_where_things_are_and_where_the_edited_names_are_used() {
        let body = |name: &str| format!("function {name}() {{\n{}}}\n", "  step();\n".repeat(20));
        let text = format!(
            "import {{ a }} from \"./a\";\n\n{}\ntest(\"it loads\", () => {{\n  const got = loadUser(1);\n  // loadUser is slow\n}});\n{}",
            body("first"),
            body("second")
        );
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let code = lines_of_code(&lines, "a.ts");
        let edited = ["const user = loadUser(id, step);".to_owned()];
        let far = far_lines(&lines, &code, "a.ts", &(2..24), &edited);
        let texts = |lines: &[(usize, String)]| lines.iter().map(|(_, text)| text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&far.outline), ["import { a } from \"./a\";", "test(\"it loads\", () => {", "function second() {"]);
        // `step` is everywhere, and a comment is no use.
        assert_eq!(texts(&far.mentions), ["const got = loadUser(1);"]);
        assert!(far.outline.iter().chain(&far.mentions).all(|(line, text)| lines[*line].trim() == text));
    }
}
