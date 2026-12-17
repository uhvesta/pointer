//! Linux XIM/IBus commits can arrive without a KeyDown. Ordinary keys consumed by
//! dispatch_key stop propagation, so GPUI doesn't also deliver their text here.

use std::ops::Range;

use gpui::{App, Bounds, InputHandler, Pixels, Point, UTF16Selection, WeakEntity, Window, point, px, size};

use super::{TerminalInstance, Workbench, grid};
use crate::workbench::menubar::MenubarState;

/// A pane is not an editable document. Do not expose scrollback, shell input
/// (which could be a password), or the contents of the editor behind it.
pub(super) struct TerminalIme {
    workbench: WeakEntity<Workbench>,
    id: u32,
    caret: Bounds<Pixels>,
}

impl TerminalIme {
    pub(super) fn new(workbench: WeakEntity<Workbench>, instance: &TerminalInstance, bounds: Bounds<Pixels>) -> Self {
        let term = &instance.term;
        let cursor = term.cursor().point;
        let col = cursor.column.0.min(term.columns().saturating_sub(1));
        let row = (cursor.line.0 + term.display_offset() as i32).clamp(0, term.screen_lines().saturating_sub(1) as i32);
        let (width, height) = instance.cell_size;
        let origin = grid::grid_origin(bounds, instance) + point(px(col as f32 * width), px(row as f32 * height));
        Self { workbench, id: instance.id, caret: Bounds::new(origin, size(px(width), px(height))) }
    }

    // Both panel splits and editor terminals share a FocusHandle. Re-check the
    // exact recipient at commit time, even between a focus change and repaint.
    fn focused(&self, workbench: &Workbench, window: &Window) -> bool {
        let view = &workbench.terminal_view;
        window.is_window_active()
            && view.focus.is_focused(window)
            && view.active_instance_id() == Some(self.id)
            && (if view.active_editor.is_some() { workbench.active_terminal_editor() == Some(self.id) } else { workbench.terminal_view_visible() })
            && workbench.dialogs.is_empty()
            && workbench.context_menu.is_none()
            && workbench.menubar_focus.state < MenubarState::Focused
            && workbench.quick_inputs.current().is_none()
            && !workbench.action_widget_visible()
            && !workbench.modal_group_open()
            && workbench.marked_text.is_none()
            && !workbench.input_composing()
            && workbench.chord_status().is_none()
            && window.pending_input().is_none()
    }
}

// Reject the whole commit rather than joining fragments across a line break.
// Only the key and explicit paste paths may send controls to the shell.
fn printable_insert(range: Option<Range<usize>>, text: &str) -> bool {
    range.is_none_or(|range| range == (0..0))
        && !text.is_empty()
        && !text.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

impl InputHandler for TerminalIme {
    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str, window: &mut Window, cx: &mut App) {
        if !printable_insert(range, text) {
            return;
        }
        let _ = self.workbench.update(cx, |workbench, cx| {
            if !self.focused(workbench, window) {
                return;
            }
            let Some(instance) = workbench.terminal_view.instance_mut(self.id) else { return };
            if instance.waiting_on_exit || instance.exit_code.is_some() {
                return;
            }
            instance.input(text);
            workbench.terminal_view.cursor_blink_off = false;
            workbench.terminal_did_type(self.id, text);
            workbench.sync_terminals_to_host();
            cx.notify();
        });
    }

    // Preedit can be changed or cancelled; bytes already written to the PTY cannot.
    fn replace_and_mark_text_in_range(&mut self, _: Option<Range<usize>>, _: &str, _: Option<Range<usize>>, _: &mut Window, _: &mut App) {}

    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}

    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        None
    }

    fn text_for_range(&mut self, _: Range<usize>, _: &mut Option<Range<usize>>, _: &mut Window, _: &mut App) -> Option<String> {
        None
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut App) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }

    fn bounds_for_range(&mut self, _: Range<usize>, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        Some(self.caret)
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut App) -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;

    use super::*;
    use crate::terminal::ShellLaunchConfig;
    use crate::workbench::terminal_editor::EditorTarget;

    #[test]
    fn committed_text_is_a_single_printable_insertion() {
        for text in ["Привет, Ёж!", "ёЁ №", "abc", "е\u{308}", "こんにちは", "🙂"] {
            assert!(printable_insert(None, text));
            assert!(printable_insert(Some(0..0), text));
        }
        for text in ["", "\r", "\n", "команда\r\n", "a\tb", "x\0", "\x1b[A", "\u{85}", "\u{2028}", "\u{2029}"] {
            assert!(!printable_insert(None, text));
        }
        assert!(!printable_insert(Some(0..1), "ё"));
        assert!(!printable_insert(Some(1..1), "ё"));
    }

    #[gpui::test]
    fn linux_terminal_ime_commits_only_to_its_focused_pane(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        cx.update(|window, _| window.activate_window());
        cx.simulate_resize(size(px(1024.), px(768.)));
        let received = Rc::new(RefCell::new(Vec::new()));
        let (mut first, mut second) = workbench.update_in(cx, |workbench, window, cx| {
            let mut add = |parent| {
                let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
                let id = workbench.add_terminal(launch, parent, window, cx);
                let instance = workbench.terminal_view.instance_mut(id).unwrap();
                let sink = received.clone();
                instance.process_input = Some(Box::new(move |text| sink.borrow_mut().push((id, text.to_owned()))));
                TerminalIme::new(cx.weak_entity(), instance, Bounds::default())
            };
            let first = add(None);
            let second = add(Some(first.id));
            workbench.show_terminal_tab(window, cx);
            (first, second)
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            first.replace_text_in_range(None, "inactive split", window, cx);
            second.replace_and_mark_text_in_range(None, "Пред", None, window, cx);
            second.unmark_text(window, cx);
            second.replace_text_in_range(None, "команда\n", window, cx);
            assert!(second.text_for_range(0..9, &mut None, window, cx).is_none());
            assert!(received.borrow().is_empty());
            second.replace_text_in_range(None, "Привет, Ёж!", window, cx);
        });
        assert_eq!(*received.borrow(), [(second.id, "Привет, Ёж!".to_string())]);
        received.borrow_mut().clear();

        workbench.update_in(cx, |workbench, window, cx| workbench.move_terminal_to_editor(first.id, EditorTarget::Active, window, cx));
        cx.run_until_parked();
        cx.update(|window, cx| {
            second.replace_text_in_range(None, "old panel", window, cx);
            first.replace_text_in_range(None, "№1", window, cx);
        });
        assert_eq!(*received.borrow(), [(first.id, "№1".to_string())]);
        received.borrow_mut().clear();

        cx.update(|window, cx| {
            workbench.update(cx, |workbench, _| workbench.menubar_focus.state = MenubarState::Open);
            first.replace_text_in_range(None, "menu", window, cx);
            assert!(received.borrow().is_empty(), "a menu owns the keyboard");
            workbench.update(cx, |workbench, _| workbench.menubar_focus.state = MenubarState::Visible);
            // A terminal editor redirects editor_focus to its own pane on repaint.
            // Blur and deliver a queued commit before that pane can repaint.
            window.blur(cx);
            assert!(!workbench.read(cx).terminal_view.focus.is_focused(window));
            first.replace_text_in_range(None, "late commit", window, cx);
            assert!(received.borrow().is_empty(), "late commit after focus loss");
        });
    }
}
