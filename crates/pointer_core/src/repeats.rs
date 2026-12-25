//! Finds the places where the change that the user has just made is due again: code that still reads
//! the way theirs did.

use std::collections::BTreeSet;

use crate::history::EditHunk;
use crate::words::names_in_code;

const MOST_LINES: usize = 4;
const LEAST_CHARS: usize = 8;

/// What to look for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repeat {
    /// Lines that read like these, apart from their indentation.
    Lines(Vec<String>),
    /// Lines with `old` in them, and not `new`.
    Part { old: String, new: String },
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The parts of two lines that differ, whole words of them.
fn differing<'a>(old: &'a str, new: &'a str) -> (&'a str, &'a str) {
    let same = |a: &str, b: &str| a.char_indices().zip(b.chars()).find(|((_, a), b)| a != b).map_or(a.len().min(b.len()), |((i, _), _)| i);
    let mut from = same(old, new);
    while from > 0 && !old.is_char_boundary(from) {
        from -= 1;
    }
    from = old[..from].trim_end_matches(is_word).len();
    let (old, new) = (&old[from..], &new[from..]);
    let mut end = old.chars().rev().zip(new.chars().rev()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum::<usize>();
    let kept = &old[old.len() - end..];
    end = kept.trim_start_matches(is_word).len();
    (&old[..old.len() - end], &new[..new.len() - end])
}

impl Repeat {
    /// The change in `hunk`, if it says enough to be recognised elsewhere.
    pub fn of(hunk: &EditHunk) -> Option<Self> {
        let (old, new) = (&hunk.old_lines, &hunk.new_lines);
        if old.is_empty() || new.is_empty() || old.len() > MOST_LINES {
            return None;
        }
        if let ([old], [new]) = (old.as_slice(), new.as_slice()) {
            let (part, by) = differing(old.trim(), new.trim());
            let words = part.split(|c| !is_word(c)).filter(|word| !word.is_empty()).count();
            if words >= 2 && part.len() >= LEAST_CHARS && !names_in_code(&[part.to_owned()], &hunk.uri).is_empty() {
                return Some(Self::Part { old: part.to_owned(), new: by.to_owned() });
            }
        }
        // `return nil, err` is everywhere, and means something else each time.
        let has_name = !names_in_code(&old[..1], &hunk.uri).is_empty();
        let says_enough = names_in_code(old, &hunk.uri).len() >= 2;
        (says_enough && has_name).then(|| Self::Lines(old.iter().map(|line| line.trim().to_owned()).collect()))
    }

    /// Names that every such place has in its first line.
    pub fn names(&self, uri: &str) -> BTreeSet<String> {
        let line = match self {
            Self::Lines(lines) => &lines[0],
            Self::Part { old, .. } => old,
        };
        names_in_code(std::slice::from_ref(line), uri)
    }

    /// Whether the code at `lines[at]` still reads like that.
    pub fn is_at(&self, lines: &[String], at: usize) -> bool {
        match self {
            Self::Lines(wanted) => {
                lines.get(at..at + wanted.len()).is_some_and(|found| found.iter().zip(wanted).all(|(a, b)| a.trim() == b))
            }
            Self::Part { old, new } => lines.get(at).is_some_and(|line| {
                let is_done = !new.is_empty() && new.contains(old.as_str()) && line.contains(new.as_str());
                !is_done && line.match_indices(old.as_str()).any(|(i, _)| {
                    let is_inside = |outer: Option<char>, inner: Option<char>| outer.is_some_and(is_word) && inner.is_some_and(is_word);
                    !is_inside(line[..i].chars().last(), old.chars().next())
                        && !is_inside(line[i + old.len()..].chars().next(), old.chars().last())
                })
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::EditHistory;

    fn repeat(old: &str, new: &str) -> Option<Repeat> {
        let lines = |text: &str| text.split('\n').map(str::to_owned).collect::<Vec<_>>();
        let mut history = EditHistory::default();
        history.record_edit("a.rs", &lines(old), &lines(new));
        Repeat::of(history.recent_hunks(1)[0])
    }

    fn is_due(repeat: &Repeat, line: &str) -> bool {
        repeat.is_at(&[line.to_owned()], 0)
    }

    #[test]
    fn the_same_part_is_found_in_other_lines() {
        let found = repeat("  Ok(value.to_string().into_py_any(py)?)", "  Ok(value.into_text(py)?)").unwrap();
        assert_eq!(found, Repeat::Part { old: "to_string().into_py_any".into(), new: "into_text".into() });
        assert!(is_due(&found, "let x = url.to_string().into_py_any(py)?;"));
        assert!(!is_due(&found, "let x = url.to_string();") && !is_due(&found, "url.not_to_string().into_py_any()"));
        // What the change has added is not there yet.
        let found = repeat("save(user_id, first_name);", "save(user_id, first_name, now);").unwrap();
        assert!(is_due(&found, "    save(user_id, first_name);") && !is_due(&found, "save(user_id, first_name, now);"));
    }

    #[test]
    fn changes_that_say_little_are_not_looked_for() {
        assert_eq!(repeat("    return nil, err", "    return nil, wrap(err)"), None);
        assert_eq!(repeat("}", "} else {"), None);
        assert_eq!(repeat("let total = 3;", "let total = 4;"), None);
        assert_eq!(repeat("one(first);\ntwo(second);", "both(first, second);").map(|r| matches!(r, Repeat::Lines(_))), Some(true));
    }
}
