//! Numbered-marker edits: the model replies with only the lines it wants to change.
//!
//! The editable region is cut into blocks by numbered tags:
//!
//! ```text
//! <|marker_1|>
//! fn total(items: &[Item]) -> u32 {
//!     items.iter().<|user_cursor|>
//! }
//! <|marker_2|>
//! ...
//! <|marker_3|>
//! ```
//!
//! A reply names the span it replaces, `<|marker_1|>\nnew lines\n<|marker_2|>`. Repeating one tag
//! (`<|marker_1|><|marker_1|>`) means "no edit". Zed trained Zeta 2.1 on this layout and reports
//! about a third of the output tokens of a full-region rewrite (<https://zed.dev/blog/zeta2-1>).
//! A reply that was cut off has no closing tag, so it can never be mistaken for a deletion.

pub const USER_CURSOR: &str = "<|user_cursor|>";
const TAG_PREFIX: &str = "<|marker_";
const TAG_SUFFIX: &str = "|>";

/// Block sizes that Zeta was trained on, in lines. Blocks end at a blank line where possible.
const MIN_BLOCK: usize = 6;
const MAX_BLOCK: usize = 16;

pub fn tag(number: usize) -> String {
    format!("{TAG_PREFIX}{number}{TAG_SUFFIX}")
}

/// Line indexes where blocks start, plus the end: `[0, .., lines.len()]`.
pub fn block_bounds(lines: &[String]) -> Vec<usize> {
    let mut bounds = vec![0];
    for (i, line) in lines.iter().enumerate().skip(1) {
        let size = i - bounds[bounds.len() - 1];
        let starts_a_section = !line.trim().is_empty() && lines[i - 1].trim().is_empty();
        let closes_a_scope = line.trim_start().starts_with(['}', ')', ']']);
        let room_after = lines.len() - i >= MIN_BLOCK;
        if (size >= MIN_BLOCK && room_after && starts_a_section && !closes_a_scope) || size >= MAX_BLOCK {
            bounds.push(i);
        }
    }
    bounds.push(lines.len());
    bounds
}

/// Finer blocks for chat models, which were trained on no particular size: each line near the
/// cursor by itself, then a few at a time. Every line in a block has to be written out again, so
/// finishing one line takes about 25 output tokens this way instead of 100.
pub fn fine_bounds(lines: &[String], cursor_line: usize) -> Vec<usize> {
    const NEAR: usize = 4;
    const FAR_BLOCK: usize = 4;
    let near = cursor_line.saturating_sub(NEAR)..cursor_line + NEAR + 1;
    let mut bounds = vec![0];
    for i in 1..lines.len() {
        let size = i - bounds[bounds.len() - 1];
        if near.contains(&i) || i == near.end || size >= FAR_BLOCK {
            bounds.push(i);
        }
    }
    bounds.push(lines.len());
    bounds
}

/// The 1-based number of the block that holds `line`.
pub fn block_of(bounds: &[usize], line: usize) -> usize {
    bounds[1..bounds.len() - 1].iter().filter(|&&start| start <= line).count() + 1
}

/// Render `lines` with their tags and the cursor at `(line, column)`, column in characters.
/// Chat models get tags on lines of their own (`own_lines`). Zeta was trained with the code right
/// behind the tag, so that a line break there is an empty line.
pub fn render(lines: &[String], bounds: &[usize], cursor: (usize, usize), own_lines: bool) -> String {
    let mut out = String::new();
    for (number, block) in bounds.windows(2).enumerate() {
        out.push_str(&tag(number + 1));
        if own_lines {
            out.push('\n');
        }
        for (i, line) in lines.iter().enumerate().take(block[1]).skip(block[0]) {
            if i == cursor.0 {
                let split = byte_index(line, cursor.1);
                out.push_str(&line[..split]);
                out.push_str(USER_CURSOR);
                out.push_str(&line[split..]);
            } else {
                out.push_str(line);
            }
            out.push('\n');
        }
    }
    out.push_str(&tag(bounds.len()));
    out.push('\n');
    out
}

/// New text for the lines between two tags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub first: usize,
    pub last: usize,
    pub lines: Vec<String>,
}

/// What a model's reply asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpanReply {
    /// The model says the code is fine as it is.
    NoEdit,
    /// Replace these spans, listed from top to bottom.
    Replace(Vec<Span>),
    /// Not a complete edit: cut off, or in some other format.
    Unusable,
}

/// `own_lines` as in `render`.
pub fn parse_reply(raw: &str, own_lines: bool) -> SpanReply {
    let raw = raw.replace("\r\n", "\n");
    let tags = find_tags(&raw);
    if tags.len() < 2 || !tags.is_sorted_by_key(|tag| tag.number) {
        return SpanReply::Unusable;
    }
    if tags[0].number == tags[tags.len() - 1].number {
        return SpanReply::NoEdit;
    }

    let mut spans: Vec<Span> = Vec::new();
    for (i, pair) in tags.windows(2).enumerate() {
        let (first, last) = (pair[0].number, pair[1].number);
        let text = raw[pair[0].end..pair[1].start].replace(USER_CURSOR, "");
        let text = text.strip_prefix('\n').filter(|_| own_lines).unwrap_or(&text);
        let lines: Vec<String> = match text.strip_suffix('\n').unwrap_or(text) {
            "" if text.is_empty() => Vec::new(),
            text => text.split('\n').map(str::to_owned).collect(),
        };
        // Between two edits there may be nothing, or a remark. Neither is meant as new code.
        let is_blank = lines.iter().all(|line| line.trim().is_empty());
        let is_between = i % 2 == 1 && tags.len().is_multiple_of(2) && last - first > 1;
        if first == last || (tags.len() > 2 && (is_blank || is_between)) {
            continue;
        }
        match spans.last_mut() {
            Some(above) if above.last == first => {
                above.last = last;
                above.lines.extend(lines);
            }
            _ => spans.push(Span { first, last, lines }),
        }
    }
    if spans.is_empty() { SpanReply::Unusable } else { SpanReply::Replace(spans) }
}

/// Apply `spans` to the region they were made for. `None` if one names a tag that was not shown.
pub fn apply_replace(region: &[String], bounds: &[usize], spans: Vec<Span>) -> Option<Vec<String>> {
    let mut out = region.to_vec();
    for Span { first, last, mut lines } in spans.into_iter().rev() {
        let start = *bounds.get(first.checked_sub(1)?)?;
        let end = *bounds.get(last.checked_sub(1)?)?;
        if lines.len() > end.saturating_sub(start) {
            drop_overlap(&out[..start], &mut lines, &out[end..]);
        }
        out.splice(start..end, lines);
    }
    Some(out)
}

/// Models like to go on past the block they name, or to start before it, and copy lines that are
/// already there. Take such copies off both ends, so that they don't end up in the file twice.
fn drop_overlap(before: &[String], lines: &mut Vec<String>, after: &[String]) {
    let is_code = |lines: &[String]| lines.iter().any(|line| !line.trim().is_empty());
    let below = (1..=lines.len().min(after.len()))
        .rev()
        .find(|&n| lines[lines.len() - n..] == after[..n] && is_code(&after[..n]));
    lines.truncate(lines.len() - below.unwrap_or(0));
    let above = (1..=lines.len().min(before.len()))
        .rev()
        .find(|&n| lines[..n] == before[before.len() - n..] && is_code(&lines[..n]));
    lines.drain(..above.unwrap_or(0));
}

struct Tag {
    number: usize,
    start: usize,
    end: usize,
}

fn find_tags(text: &str) -> Vec<Tag> {
    text.match_indices(TAG_PREFIX)
        .filter_map(|(start, _)| {
            let digits = start + TAG_PREFIX.len();
            let len = text[digits..].find(TAG_SUFFIX)?;
            let number = text[digits..digits + len].parse().ok()?;
            Some(Tag { number, start, end: digits + len + TAG_SUFFIX.len() })
        })
        .collect()
}

fn byte_index(line: &str, column: usize) -> usize {
    line.char_indices().nth(column).map_or(line.len(), |(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_reply(raw: &str) -> SpanReply {
        super::parse_reply(raw, true)
    }

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_owned).collect()
    }

    fn numbered(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("line {i}")).collect()
    }

    #[test]
    fn lines_copied_from_outside_the_block_are_not_written_twice() {
        let lines = |text: &str| text.split('\n').map(str::to_owned).collect::<Vec<_>>();
        let region = lines("fn f() {\n    g(\n}\n\nfn h() {}");
        let bounds = fine_bounds(&region, 1);
        let apply = |reply: &str| {
            let span = Span { first: 2, last: 3, lines: lines(reply) };
            apply_replace(&region, &bounds, vec![span]).unwrap().join("\n")
        };
        let fixed = "fn f() {\n    g(1);\n}\n\nfn h() {}";
        assert_eq!(apply("    g(1);"), fixed);
        assert_eq!(apply("    g(1);\n}"), fixed);
        assert_eq!(apply("fn f() {\n    g(1);\n}\n"), fixed);
        // A brace of its own, further in, is new code.
        assert_eq!(apply("    g(1, || {\n    });"), "fn f() {\n    g(1, || {\n    });\n}\n\nfn h() {}");
    }

    #[test]
    fn lines_near_the_cursor_get_a_block_each() {
        let region: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        assert_eq!(fine_bounds(&region, 10), [0, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 19, 20]);
        assert_eq!(fine_bounds(&region[..1], 0), [0, 1]);
    }

    #[test]
    fn blocks_end_at_blank_lines_and_never_grow_past_the_limit() {
        let mut region = numbered(8);
        region.push(String::new());
        region.extend(numbered(30));
        let bounds = block_bounds(&region);
        assert_eq!(bounds, [0, 9, 25, 39]);
        assert_eq!([0, 8, 9, 24, 25, 38].map(|l| block_of(&bounds, l)), [1, 1, 2, 2, 3, 3]);
    }

    #[test]
    fn a_block_does_not_open_on_a_closing_brace() {
        let region = lines("a\nb\nc\nd\ne\nf\n\n}\ng\nh\ni\nj\nk\nl");
        assert_eq!(block_bounds(&region), [0, 14]);
    }

    #[test]
    fn renders_tags_and_cursor() {
        let region = lines("fn é() {\n}");
        let text = render(&region, &block_bounds(&region), (0, 4), true);
        assert_eq!(text, "<|marker_1|>\nfn é<|user_cursor|>() {\n}\n<|marker_2|>\n");
    }

    #[test]
    fn an_edit_round_trips_through_the_reply_format() {
        let region = numbered(40);
        let bounds = block_bounds(&region);
        let reply = "Sure:\n<|marker_2|>\nnew <|user_cursor|>one\n\n<|marker_3|>\ntwo\n<|marker_4|>";
        let SpanReply::Replace(spans) = parse_reply(reply) else { panic!() };
        assert_eq!(spans, [Span { first: 2, last: 4, lines: lines("new one\n\ntwo") }]);
        let after = apply_replace(&region, &bounds, spans).unwrap();
        assert_eq!(after[..16], region[..16]);
        assert_eq!(after[16..], ["new one", "", "two"]);
    }

    #[test]
    fn zeta_writes_code_right_behind_a_tag() {
        let region = lines("    a\n}");
        assert_eq!(render(&region, &[0, 1, 2], (0, 5), false), "<|marker_1|>    a<|user_cursor|>\n<|marker_2|>}\n<|marker_3|>\n");
        for (reply, wanted) in [("<|marker_1|>    b\n<|marker_2|>", "    b"), ("<|marker_1|>\n    b\n<|marker_2|>", "\n    b")] {
            let SpanReply::Replace(spans) = super::parse_reply(reply, false) else { panic!("{reply}") };
            assert_eq!(spans[0].lines, lines(wanted));
        }
    }

    #[test]
    fn a_repeated_tag_means_no_edit_and_an_empty_span_means_delete() {
        assert_eq!(parse_reply("<|marker_2|><|marker_2|>"), SpanReply::NoEdit);
        let deletion = SpanReply::Replace(vec![Span { first: 1, last: 2, lines: vec![] }]);
        assert_eq!(parse_reply("<|marker_1|>\n<|marker_2|>"), deletion);
    }

    #[test]
    fn two_edits_in_one_reply_leave_the_code_between_them_alone() {
        let region = numbered(9);
        let bounds = fine_bounds(&region, 0);
        for gap in ["\n", "\n\n", " ", "\nand the caller:\n"] {
            let reply = format!("<|marker_1|>\na\n<|marker_2|>{gap}<|marker_4|>\nb\n<|marker_5|>");
            let SpanReply::Replace(spans) = parse_reply(&reply) else { panic!("{gap:?}") };
            let mut expected = region.clone();
            expected[0] = "a".into();
            expected[3] = "b".into();
            assert_eq!(apply_replace(&region, &bounds, spans).unwrap(), expected, "{gap:?}");
        }
        assert_eq!(parse_reply("<|marker_3|>\nb\n<|marker_4|>\n<|marker_1|>\na\n<|marker_2|>"), SpanReply::Unusable);
    }

    #[test]
    fn a_reply_that_was_cut_off_is_never_an_edit() {
        for raw in ["", "<|marker_1|>", "<|marker_1|>\nfn a() {\n    b(", "<|marker_1|>\na\n<|marker_", "plain code"] {
            assert_eq!(parse_reply(raw), SpanReply::Unusable, "{raw:?}");
        }
    }

    #[test]
    fn a_tag_that_was_not_shown_is_refused() {
        let region = numbered(3);
        let bounds = block_bounds(&region);
        for (first, last) in [(1, 9), (0, 1)] {
            assert_eq!(apply_replace(&region, &bounds, vec![Span { first, last, lines: vec![] }]), None);
        }
    }
}
