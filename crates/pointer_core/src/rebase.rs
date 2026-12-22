//! Keep a prediction alive while the user types.
//!
//! A prediction is made for one snapshot of the file. By the time it arrives, or a few keystrokes
//! after it is shown, the text has moved on. If what the user typed agrees with the prediction, the
//! remaining part is still right and costs nothing to show. If it does not, the prediction is
//! stale. The original is never modified, so deleting a mistyped character brings it back.

use crate::types::{Position, Range, TextEdit};

/// What is left of a prediction, given the current text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remaining {
    /// Still useful: these edits apply to the current text.
    Edits(Vec<TextEdit>),
    /// The user has typed all of it.
    Done,
    /// The user went a different way.
    Stale,
}

/// Carry `edits`, made for `base`, over to `current` with the cursor at `cursor`.
pub fn carry_over(base: &[String], edits: &[TextEdit], current: &[String], cursor: Position) -> Remaining {
    if base == current {
        return Remaining::Edits(edits.to_vec());
    }
    let same_above = base.iter().zip(current).take_while(|(a, b)| a == b).count();
    let same_below = base[same_above..]
        .iter()
        .rev()
        .zip(current[same_above.min(current.len())..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let changed_end = base.len() - same_below;

    let Some(typed_into) = edits
        .iter()
        .position(|e| e.range.start.line <= same_above && changed_end <= e.range.end.line + 1)
    else {
        return Remaining::Stale;
    };
    let typed_lines = edits[typed_into].range;
    let shares_a_line = |edit: &TextEdit| {
        edit.range.start.line <= typed_lines.end.line && typed_lines.start.line <= edit.range.end.line
    };
    if edits.iter().enumerate().any(|(i, edit)| i != typed_into && shares_a_line(edit)) {
        return Remaining::Stale;
    }
    let last_line = typed_lines.end.line + current.len();
    let Some(last_line) = last_line.checked_sub(base.len()) else {
        return Remaining::Stale;
    };
    let shift = |p: Position| Position::new(p.line + current.len() - base.len(), p.column);

    let mut out = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        if i == typed_into {
            match rest_of(base, edit, current, last_line, cursor) {
                Remaining::Edits(rest) => out.extend(rest),
                Remaining::Done => {}
                Remaining::Stale => return Remaining::Stale,
            }
        } else if edit.range.start.line >= changed_end {
            let range = Range::new(shift(edit.range.start), shift(edit.range.end));
            out.push(TextEdit::new(range, edit.new_text.clone()));
        } else {
            out.push(edit.clone());
        }
    }
    if out.is_empty() { Remaining::Done } else { Remaining::Edits(out) }
}

/// The part of `edit` that is still to be typed at `cursor`.
fn rest_of(
    base: &[String],
    edit: &TextEdit,
    current: &[String],
    last_line: usize,
    cursor: Position,
) -> Remaining {
    let Range { start, end } = edit.range;
    if cursor.line < start.line || cursor.line > last_line || last_line >= current.len() {
        return Remaining::Stale;
    }
    let head = prefix(&base[start.line], start.column);
    let original = base[start.line..=end.line].join("\n");
    let target = format!("{head}{}{}", edit.new_text, suffix(&base[end.line], end.column));

    let mut typed = current[start.line..cursor.line].join("\n");
    if cursor.line > start.line {
        typed.push('\n');
    }
    typed.push_str(prefix(&current[cursor.line], cursor.column));
    let mut after = suffix(&current[cursor.line], cursor.column).to_owned();
    for line in &current[cursor.line + 1..=last_line] {
        after.push('\n');
        after.push_str(line);
    }

    let Some(goal) = target.strip_prefix(typed.as_str()) else {
        return Remaining::Stale;
    };
    if typed.len() < head.len() || !is_untouched(&original, &after) {
        return Remaining::Stale;
    }
    if goal == after {
        return Remaining::Done;
    }

    let shared: usize = goal
        .chars()
        .rev()
        .zip(after.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let replaced = &after[..after.len() - shared];
    let range = Range::new(cursor, advance(cursor, replaced));
    Remaining::Edits(vec![TextEdit::new(range, &goal[..goal.len() - shared])])
}

/// Whether the text after the cursor is what was there before, apart from the closing brackets and
/// quotes that editors add on their own as the user opens them.
fn is_untouched(original: &str, after: &str) -> bool {
    let mut rest = after;
    loop {
        if original.ends_with(rest) {
            return true;
        }
        let mut chars = rest.chars();
        match chars.next() {
            Some(c) if matches!(c, ')' | ']' | '}' | '>' | '"' | '\'' | '`') || c.is_whitespace() => {
                rest = chars.as_str();
            }
            _ => return false,
        }
    }
}

/// Where `position` ends up once `edit` is applied.
pub fn moved_by(edit: &TextEdit, position: Position) -> Position {
    let Range { start, end } = edit.range;
    if (position.line, position.column) < (end.line, end.column) || position == start {
        return position;
    }
    let new_end = advance(start, &edit.new_text);
    if position.line == end.line {
        Position::new(new_end.line, new_end.column + position.column - end.column)
    } else {
        Position::new(position.line + new_end.line - end.line, position.column)
    }
}

/// Where `position` ends up once all of `edits`, which don't overlap, are applied.
pub fn moved_by_all(edits: &[TextEdit], position: Position) -> Position {
    let mut edits: Vec<&TextEdit> = edits.iter().collect();
    edits.sort_by_key(|e| std::cmp::Reverse((e.range.start.line, e.range.start.column)));
    edits.into_iter().fold(position, |position, edit| moved_by(edit, position))
}

/// Where a place in `base` is in `current`, going by the lines that were added or removed above it.
pub fn carry_position(base: &[String], current: &[String], position: Position) -> Position {
    let same_above = base.iter().zip(current).take_while(|(a, b)| a == b).count();
    if position.line < same_above {
        return position;
    }
    Position::new((position.line + current.len()).saturating_sub(base.len()), position.column)
}

/// The text inside `range`.
pub fn text_between(lines: &[String], Range { start, end }: Range) -> String {
    let (Some(first), Some(last)) = (lines.get(start.line), lines.get(end.line)) else { return String::new() };
    if start.line == end.line {
        return first.chars().take(end.column).skip(start.column).collect();
    }
    let mut text = suffix(first, start.column).to_owned();
    for line in &lines[start.line + 1..end.line] {
        text.push('\n');
        text.push_str(line);
    }
    text.push('\n');
    text + prefix(last, end.column)
}

/// `lines` with `edits` applied.
pub fn apply_all(lines: &[String], edits: &[TextEdit]) -> Vec<String> {
    let mut edits: Vec<&TextEdit> = edits.iter().collect();
    edits.sort_by_key(|e| std::cmp::Reverse((e.range.start.line, e.range.start.column)));
    let mut out = lines.to_vec();
    for TextEdit { range: Range { start, end }, new_text } in edits {
        let (Some(first), Some(last)) = (out.get(start.line), out.get(end.line)) else { continue };
        let text = format!("{}{new_text}{}", prefix(first, start.column), suffix(last, end.column));
        out.splice(start.line..=end.line, text.split('\n').map(str::to_owned));
    }
    out
}

/// The position after inserting `text` at `from`.
pub fn advance(from: Position, text: &str) -> Position {
    match text.rsplit_once('\n') {
        None => Position::new(from.line, from.column + text.chars().count()),
        Some((above, last)) => {
            Position::new(from.line + above.matches('\n').count() + 1, last.chars().count())
        }
    }
}

fn split(line: &str, column: usize) -> (&str, &str) {
    line.split_at(line.char_indices().nth(column).map_or(line.len(), |(i, _)| i))
}

fn prefix(line: &str, column: usize) -> &str {
    split(line, column).0
}

fn suffix(line: &str, column: usize) -> &str {
    split(line, column).1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_owned).collect()
    }

    fn insert(line: usize, column: usize, text: &str) -> TextEdit {
        TextEdit::new(Range::empty_at(Position::new(line, column)), text)
    }

    /// Type into `base` at `|`, and return what is left of `edits` as `(start column, end column, text)`.
    fn after_typing(base: &str, edits: &[TextEdit], current: &str) -> Remaining {
        let before = &current[..current.find('|').unwrap()];
        let cursor = Position::new(
            before.matches('\n').count(),
            before.rsplit('\n').next().unwrap().chars().count(),
        );
        carry_over(&lines(base), edits, &lines(&current.replace('|', "")), cursor)
    }

    #[test]
    fn typing_what_was_predicted_leaves_the_rest() {
        let edit = [insert(0, 8, "compute(items);")];
        let left = after_typing("let x = ", &edit, "let x = comp|");
        assert_eq!(left, Remaining::Edits(vec![insert(0, 12, "ute(items);")]));
        assert_eq!(after_typing("let x = ", &edit, "let x = compute(items);|"), Remaining::Done);
        assert_eq!(after_typing("let x = ", &edit, "let x = foo|"), Remaining::Stale);
    }

    #[test]
    fn a_bracket_the_editor_closed_by_itself_is_replaced_not_doubled() {
        let edit = [insert(0, 8, "f(a, b);")];
        let left = after_typing("let x = ", &edit, "let x = f(|)");
        let range = Range::new(Position::new(0, 10), Position::new(0, 11));
        assert_eq!(left, Remaining::Edits(vec![TextEdit::new(range, "a, b);")]));
    }

    #[test]
    fn typing_across_lines_keeps_later_hunks_in_place() {
        let base = "fn f() {\n}\nold";
        let edits = [
            insert(0, 8, "\n    a();\n    b();"),
            TextEdit::new(Range::new(Position::new(2, 0), Position::new(2, 3)), "new"),
        ];
        let left = after_typing(base, &edits, "fn f() {\n    a();\n    |\n}\nold");
        let expected = vec![
            insert(2, 4, "b();"),
            TextEdit::new(Range::new(Position::new(4, 0), Position::new(4, 3)), "new"),
        ];
        assert_eq!(left, Remaining::Edits(expected));
    }

    #[test]
    fn editing_somewhere_else_makes_it_stale() {
        let edit = [insert(1, 1, "bc")];
        assert_eq!(after_typing("x\na\nz", &edit, "xy|\na\nz"), Remaining::Stale);
        assert_eq!(after_typing("x\na\nz", &edit, "x\na\nzz|"), Remaining::Stale);
        assert_eq!(after_typing("x\na\nz", &edit, "a|\nz"), Remaining::Stale);
    }

    #[test]
    fn deleting_text_from_before_the_prediction_makes_it_stale() {
        let edit = [insert(0, 5, "!")];
        assert_eq!(after_typing("hello", &edit, "hel|"), Remaining::Stale);
    }

    #[test]
    fn columns_count_characters_not_bytes() {
        let edit = [insert(0, 3, "née")];
        let left = after_typing("é: ", &edit, "é: né|");
        assert_eq!(left, Remaining::Edits(vec![insert(0, 5, "e")]));
    }
}
