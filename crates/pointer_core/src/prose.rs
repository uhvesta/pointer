//! Text that people write for people, such as a README or a commit message.
//!
//! Nobody wants their sentences finished for them, and every word in one looks like a new symbol to
//! code that expects code.

use crate::types::TextEdit;

/// As many words as may still be the rest of a name or a term.
const MOST_WORDS: usize = 2;

pub fn is_prose_file(uri: &str) -> bool {
    let name = uri.rsplit(['/', '\\']).next().unwrap_or(uri).to_lowercase();
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    ["md", "markdown", "mdx", "txt", "rst", "adoc", "asciidoc", "tex", "org"].contains(&extension)
        || ["commit_editmsg", "readme", "changelog", "license", "notes"].contains(&name.as_str())
}

/// Whether a word reads as the name of something in code: `user_id`, `userId`, `v2`.
pub fn is_code_like(word: &str) -> bool {
    word.contains(['_', '$'])
        || word.chars().any(|c| c.is_ascii_digit())
        || (word.chars().skip(1).any(char::is_uppercase) && word.chars().any(char::is_lowercase))
}

/// Whether line `at` is prose, and not in a block of code or a table.
fn is_prose_line(lines: &[String], at: usize) -> bool {
    let is_fence = |line: &&String| line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~");
    let is_in_code = lines.iter().take(at).filter(is_fence).count() % 2 == 1;
    let line = lines.get(at).map_or("", |line| line.trim_start());
    !is_in_code && !line.starts_with(['|', '`', '~']) && !lines.get(at).is_some_and(|l| l.starts_with("    ") && !line.starts_with(['-', '*']))
}

/// Whether `edit` goes on with the sentence that the user is writing on line `cursor_line`.
pub fn writes_for_them(lines: &[String], cursor_line: usize, edit: &TextEdit) -> bool {
    let is_here = (cursor_line..=cursor_line + 1).contains(&edit.range.start.line);
    if !is_here || !is_prose_line(lines, cursor_line) || edit.new_text.trim_start().starts_with(['|', '`', '~']) {
        return false;
    }
    let words = |text: &str| text.split_whitespace().filter(|w| w.chars().any(char::is_alphabetic)).count();
    words(&edit.new_text) > MOST_WORDS + words(&crate::rebase::text_between(lines, edit.range))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Position, Range};

    #[test]
    fn sentences_are_theirs_and_the_rest_is_not() {
        let text = "# Notes\n\nI met with the team and \n\n```sh\ncargo \n```\n| a | b |\nUse `Client` in the old way.";
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        let insert = |line: usize, text: &str| TextEdit::new(Range::empty_at(Position::new(line, lines[line].len())), text);
        assert!(writes_for_them(&lines, 2, &insert(2, "we agreed on a plan.")));
        assert!(writes_for_them(&lines, 2, &insert(2, "\nWe agreed on a plan.")));
        // The rest of a term, a command, a table row, a new code block, a rename, or a fix elsewhere.
        assert!(!writes_for_them(&lines, 2, &insert(2, "Acme Corp")));
        assert!(!writes_for_them(&lines, 5, &insert(5, "build --release --workspace now")));
        assert!(!writes_for_them(&lines, 7, &insert(7, "\n| one more | row of it |")));
        assert!(!writes_for_them(&lines, 2, &insert(2, "\n```sh\nnpm run build and test\n```")));
        let renamed = TextEdit::new(Range::new(Position::new(8, 4), Position::new(8, 28)), "`Session` in the old way");
        assert!(!writes_for_them(&lines, 8, &renamed));
        assert!(!writes_for_them(&lines, 2, &insert(8, " It is slower than it was.")));
    }

    #[test]
    fn what_is_prose_and_what_is_code() {
        assert!(is_prose_file("docs/Guide.md") && is_prose_file(".git/COMMIT_EDITMSG") && is_prose_file("README"));
        assert!(!is_prose_file("src/readme.rs") && !is_prose_file("src/main.rs"));
        assert!(is_code_like("userId") && is_code_like("user_id") && is_code_like("v2"));
        assert!(!is_code_like("Team") && !is_code_like("met") && !is_code_like("API"));
    }
}
