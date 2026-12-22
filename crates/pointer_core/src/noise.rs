//! Reasons not to show a suggestion the user did not ask for.
//!
//! Cursor reports that showing fewer, better suggestions is what raised its accept rate
//! (<https://cursor.com/blog/tab-rl>), and Zed found that undoing the user's latest change was a
//! main failure of its model (<https://zed.dev/blog/how-we-developed-zeta2>). These checks need no
//! training data: each one catches output that is wrong whatever the user meant.

/// Lines the user changed most recently, as `(first line, before, after)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LastEdit {
    pub start_line: usize,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Noise {
    /// Only blank lines or trailing spaces change.
    BlankOnly,
    /// It puts back what the user has just changed.
    UndoesLastEdit,
    /// It inserts a copy of the lines right above or below.
    CopiesNeighbour,
    /// The model got stuck repeating a line.
    Repeats,
}

/// A copied line shorter than this, such as `}` or `end`, is normal code.
const MIN_COPIED_CHARS: usize = 12;
const MAX_SAME_LINES: usize = 3;

/// Check a rewrite of `region`, whose first line is line `region_start` of the file.
pub fn find_noise(
    region_start: usize,
    region: &[String],
    rewritten: &[String],
    last_edit: Option<&LastEdit>,
) -> Option<Noise> {
    let solid = |lines: &[String]| -> Vec<String> {
        lines.iter().map(|l| l.trim_end().to_owned()).filter(|l| !l.is_empty()).collect()
    };
    if solid(region) == solid(rewritten) {
        return Some(Noise::BlankOnly);
    }
    if last_edit.is_some_and(|edit| undoes(region_start, region, rewritten, edit)) {
        return Some(Noise::UndoesLastEdit);
    }

    let above = region.iter().zip(rewritten).take_while(|(a, b)| a == b).count();
    let below = region[above..]
        .iter()
        .rev()
        .zip(rewritten[above..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let added = &rewritten[above..rewritten.len() - below];
    if added.windows(MAX_SAME_LINES).any(|w| !w[0].trim().is_empty() && w.iter().all(|l| *l == w[0])) {
        return Some(Noise::Repeats);
    }

    let replaces_nothing = region[above..region.len() - below].iter().all(|l| l.trim().is_empty());
    if replaces_nothing && copies_neighbour(&region[..above], &solid(added), &region[region.len() - below..]) {
        return Some(Noise::CopiesNeighbour);
    }
    None
}

fn undoes(region_start: usize, region: &[String], rewritten: &[String], edit: &LastEdit) -> bool {
    let Some(at) = edit.start_line.checked_sub(region_start) else {
        return false;
    };
    let end = at + edit.new_lines.len();
    if end > region.len() || region[at..end] != edit.new_lines[..] {
        return false;
    }
    let before = [&region[..at], &edit.old_lines, &region[end..]].concat();
    before == rewritten
}

fn copies_neighbour(above: &[String], added: &[String], below: &[String]) -> bool {
    if added.iter().map(|l| l.trim().len()).sum::<usize>() < MIN_COPIED_CHARS {
        return false;
    }
    let filled = |l: &&String| !l.trim().is_empty();
    let same = |a: &String, b: &String| a.trim() == b.trim();
    let next: Vec<&String> = below.iter().filter(filled).take(added.len()).collect();
    let previous: Vec<&String> = above.iter().rev().filter(filled).take(added.len()).collect();
    (next.len() == added.len() && next.iter().zip(added).all(|(a, b)| same(a, b)))
        || (previous.len() == added.len() && previous.iter().zip(added.iter().rev()).all(|(a, b)| same(a, b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(region: &str, rewritten: &str, last_edit: Option<LastEdit>) -> Option<Noise> {
        let lines = |t: &str| t.split('\n').map(str::to_owned).collect::<Vec<_>>();
        find_noise(10, &lines(region), &lines(rewritten), last_edit.as_ref())
    }

    #[test]
    fn real_edits_pass() {
        assert_eq!(check("let a = ", "let a = 1;", None), None);
        assert_eq!(check("fn f() {\n}", "fn f() {\n    g();\n}", None), None);
        assert_eq!(check("a = [\n  0,\n]", "a = [\n  0,\n  0,\n]", None), None);
        assert_eq!(check("old_name();", "new_name();", None), None);
    }

    #[test]
    fn blank_changes_are_noise() {
        assert_eq!(check("a\nb", "a\n\nb  ", None), Some(Noise::BlankOnly));
    }

    #[test]
    fn restoring_what_the_user_just_changed_is_noise() {
        let edit = || {
            Some(LastEdit {
                start_line: 11,
                old_lines: vec!["  retries: 3,".into()],
                new_lines: vec![],
            })
        };
        let undo = check("{\n  url,\n}", "{\n  retries: 3,\n  url,\n}", edit());
        assert_eq!(undo, Some(Noise::UndoesLastEdit));
        assert_eq!(check("{\n  url,\n}", "{\n  timeout: 9,\n  url,\n}", edit()), None);
    }

    #[test]
    fn copying_the_next_or_previous_lines_is_noise() {
        let region = "start();\n\nlet total = sum(items);\nreturn total;";
        let below = "start();\nlet total = sum(items);\n\nlet total = sum(items);\nreturn total;";
        assert_eq!(check(region, below, None), Some(Noise::CopiesNeighbour));
        let above = "let total = sum(items);\nlet total = sum(items);";
        assert_eq!(check("let total = sum(items);", above, None), Some(Noise::CopiesNeighbour));
    }

    #[test]
    fn a_stuck_model_is_noise() {
        assert_eq!(check("a", "a\nfoo(1);\nfoo(1);\nfoo(1);", None), Some(Noise::Repeats));
    }
}
