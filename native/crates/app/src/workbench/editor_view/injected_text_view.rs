//! viewLineRenderer.ts with injected text: the line's text drawn in pieces between the injected texts, each piece at
//! its x from the line's `LineLayout`, and each injected text drawn by its owner in the gap left for it.

use std::ops::Range;

use gpui::{AnyElement, Context, Div, HighlightStyle, StyledText, div, prelude::*, px};

use super::{EditorMetrics, Workbench};
use crate::editor::injected_text::{InjectionOwner, LineLayout};
use crate::editor::{OpenEditor, push_drawn_char};

/// The drawn line of `text` cut at the injected texts' columns; `runs` are by bytes of `expand_tabs(text)`.
pub(super) fn line_text_pieces(runs: Vec<(Range<usize>, HighlightStyle)>, text: &str, layout: &LineLayout, tab_size: usize, char_width: f32) -> Vec<Div> {
    let (rendered, bytes, runs) = drawn_line(runs, text, layout, tab_size);
    let mut cuts: Vec<usize> = layout.injection_x().map(|(index, _)| layout.injection_column(index)).filter(|column| *column > 0).collect();
    cuts.dedup();
    let byte = |column: usize| bytes[column.min(bytes.len() - 1)];
    let mut pieces = Vec::new();
    let mut start_column = 0;
    for end_column in cuts.into_iter().chain([usize::MAX]) {
        let (start, end) = (byte(start_column), if end_column == usize::MAX { rendered.len() } else { byte(end_column) });
        if start < end || start_column == 0 {
            let piece_runs: Vec<_> = runs.iter().filter(|(range, _)| range.end > start && range.start < end).map(|(range, style)| (range.start.max(start) - start..range.end.min(end) - start, *style)).collect();
            let left = layout.char_x(start_column) * char_width;
            pieces.push(div().absolute().top_0().left(px(left)).whitespace_nowrap().child(StyledText::new(rendered[start..end].to_string()).with_highlights(piece_runs)));
        }
        start_column = end_column;
    }
    pieces
}

/// viewLineRenderer.ts `_renderLine`: the line with each tab expanded to the tab stop after the injected chars
/// before it, the byte each char starts at in it, and `runs` moved there from the bytes of `expand_tabs(text)`.
fn drawn_line(runs: Vec<(Range<usize>, HighlightStyle)>, text: &str, layout: &LineLayout, tab_size: usize) -> (String, Vec<usize>, Vec<(Range<usize>, HighlightStyle)>) {
    let (mut rendered, mut plain) = (String::new(), String::new());
    let (mut bytes, mut plain_bytes) = (vec![0], vec![0]);
    let mut plain_visible = 0;
    for (column, c) in text.chars().enumerate() {
        push_drawn_char(&mut rendered, c, layout.visible(column), tab_size);
        plain_visible += push_drawn_char(&mut plain, c, plain_visible, tab_size);
        bytes.push(rendered.len());
        plain_bytes.push(plain.len());
    }
    // A run edge inside a tab keeps its offset into the tab's spaces, as far as they reach.
    let moved = |plain_byte: usize| {
        let column = plain_bytes.partition_point(|&byte| byte <= plain_byte) - 1;
        let char_len = bytes.get(column + 1).map_or(0, |next| next - bytes[column]);
        bytes[column] + (plain_byte - plain_bytes[column]).min(char_len)
    };
    let runs = runs.into_iter().map(|(range, style)| (moved(range.start)..moved(range.end), style)).collect();
    (rendered, bytes, runs)
}

impl Workbench {
    /// Each injected text of model line `line`, drawn by its owner at its x.
    pub(super) fn injected_text_elements(&self, editor: &OpenEditor, line: usize, layout: &LineLayout, metrics: &EditorMetrics, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let injections = editor.injected_text_on(line);
        let hint_splits = editor.hint_splits(line);
        let mut elements = Vec::new();
        for (index, x) in layout.injection_x() {
            let injection = &injections[index];
            let left = x * metrics.char_width;
            let element = match injection.owner {
                InjectionOwner::InlayHint => {
                    let splits: Vec<usize> = hint_splits.iter().filter(|(split, _)| *split == index).map(|(_, char)| *char).collect();
                    self.inlay_hint_element(editor, injection.id, &splits, left, metrics.line_height, cx)
                }
                InjectionOwner::Color => self.color_decorator_element(editor, injection.id, left, metrics.line_height, cx),
                InjectionOwner::GhostText => self.ghost_text_element(injection.id, left, metrics.line_height),
                InjectionOwner::DecorationContent => self.decoration_content_element(editor, injection, left, metrics.line_height),
                InjectionOwner::InlineProgress => None,
                InjectionOwner::DebugInlineValue => Some(self.debug_inline_value_element(&injection.content, left, metrics.line_height)),
                InjectionOwner::StackFrameColumn => Some(self.stack_frame_column_element(injection.id == 1, left, metrics.line_height)),
                InjectionOwner::Coverage => Some(self.coverage_injection_element(&injection.content, left, metrics.line_height)),
                InjectionOwner::InlineBreakpoint => {
                    // The widget sits at the column before its decoration's (`getPosition`).
                    let anchor = injection.position.column.checked_sub(1).map(|column| layout.char_x(column) * metrics.char_width);
                    self.inline_breakpoint_element(editor, injection.id, anchor, metrics.line_height, cx)
                }
            };
            elements.extend(element);
        }
        elements
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_after_injected_chars_draws_to_their_tab_stop() {
        // "a" + "xy" + "\tb": the tab takes one column where `expand_tabs` gives it three; `b` keeps its run.
        let layout = LineLayout::new("a\tb", 4, [(1, 2., "xy")]);
        let style = HighlightStyle::default();
        let (rendered, bytes, runs) = drawn_line(vec![(4..5, style)], "a\tb", &layout, 4);
        assert_eq!((rendered.as_str(), bytes, runs), ("a b", vec![0, 1, 2, 3], vec![(2..3, style)]));
    }
}
