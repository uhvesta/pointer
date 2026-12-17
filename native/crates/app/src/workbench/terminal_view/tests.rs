use super::super::Workbench;
use gpui::{FontWeight, px, size};
use std::path::Path;

#[test]
fn terminal_grid_skips_only_blanks_without_overlays_or_styling() {
    use super::grid::skip_blank;
    use ghostty_vt::{Cell, Color, Flags};

    let blank = Cell::default();
    assert!(skip_blank(&blank, false, false, false));
    assert!(!skip_blank(&blank, true, false, false), "selection");
    assert!(!skip_blank(&blank, false, true, false), "block cursor");
    assert!(!skip_blank(&blank, false, false, true), "find match");
    for cell in [
        Cell { c: 'Я', ..Cell::default() },
        Cell { zerowidth: vec!['\u{301}'], ..Cell::default() },
        Cell { bg: Color::Indexed(4), ..Cell::default() },
        Cell { flags: Flags::INVERSE, ..Cell::default() },
        Cell { flags: Flags::UNDERLINE, ..Cell::default() },
    ] {
        assert!(!skip_blank(&cell, false, false, false));
    }
}

#[test]
fn terminal_grid_tracks_original_match_indices_across_wrapped_rows() {
    use super::grid::match_at;
    use ghostty_vt::{Column, Line, Point};

    let at = |row, col| Point::new(Line(row), Column(col));
    let matches = [
        at(-4, 0)..=at(-4, 5),
        at(-2, 4)..=at(-1, 1),
        at(-1, 2)..=at(-1, 2),
        at(-1, 5)..=at(0, 3),
        at(0, 5)..=at(1, 0),
    ];
    let mut next = 0;
    for row in -1..=0 {
        // Skip a wide-character spacer as the painter does.
        for column in [0, 1, 2, 4, 5, 6] {
            let point = at(row, column);
            let expected = matches.iter().position(|found| found.contains(&point));
            assert_eq!(match_at(&matches, &mut next, point), expected, "{point:?}");
        }
    }
    assert_eq!(match_at(&matches, &mut next, at(2, 0)), None);
    assert_eq!(next, matches.len());
    assert_eq!(match_at(&[], &mut 0, at(0, 0)), None);
}

/// terminalTabsList.ts: a row 4px in from the pane's edges (modernUI padding.css) with 8px padding (tabs.css), and its label
/// one line of text, `┌ $(terminal) zsh`, so the icon follows the prefix's space.
#[gpui::test]
fn a_tab_row_is_inset_and_its_label_is_one_line_of_text(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.simulate_resize(size(px(1024.), px(768.)));
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx));
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.split", Vec::new(), window, cx));
    cx.run_until_parked();
    let id = workbench.update(cx, |workbench, _| workbench.terminal_view.group_instances()[0][0]);
    let list = cx.debug_bounds("terminal-tabs").unwrap();
    let row = cx.debug_bounds(format!("terminal-tab-{id}").leak()).unwrap();
    let prefix = cx.debug_bounds("terminal-tab-prefix").unwrap();
    let icon = cx.debug_bounds("terminal-tab-icon").unwrap();
    assert_eq!(f32::from(list.right() - row.right()), 4.);
    assert_eq!(f32::from(prefix.origin.x - row.origin.x), 8.);
    assert_eq!(icon.origin.x, prefix.right());
}

/// The quiet-fail ui-pair: a 710px panel fits 97 columns in the reference, Menlo 12 at 2x taking 14 device pixels.
#[test]
fn columns_divide_by_the_rendered_cell_not_the_advance() {
    let metrics = super::grid::CellMetrics { family: "Menlo".into(), font_size: 12., bold_weight: FontWeight::BOLD, normal_weight: FontWeight::NORMAL, line_height: 1., letter_spacing: 0., cell_width: 7., dom_cell_width: 7.2, cell_height: 16., descent: 3.3, scale: 2. };
    assert_eq!(metrics.grid_size(710. - super::grid::GUTTER - super::grid::SCROLLBAR_WIDTH_MODERN, 196.), (97, 12));
}

/// The tab-list ui-pair: modernUI padding.css insets a pane's rows 4px, and the label is `$(icon) title`, a space
/// after the 16px icon where the row's 6px gap was.
#[gpui::test]
fn terminal_tabs_sit_inside_the_list_with_the_title_a_space_after_the_icon(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.simulate_resize(size(px(1024.), px(768.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx);
        workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx);
    });
    cx.run_until_parked();
    let id = workbench.update(cx, |workbench, _| workbench.terminal_view.group_instances()[0][0]);
    let list = cx.debug_bounds("terminal-tabs").expect("two terminals show the tabs");
    let row = cx.debug_bounds(format!("terminal-tab-{id}").leak()).unwrap();
    let title = cx.debug_bounds(format!("terminal-tab-title-{id}").leak()).unwrap();
    assert_eq!(row.origin.x - list.origin.x, px(1. + 4.));
    // terminal.css 1.148: the list starts 4px below its container's top.
    assert_eq!(row.origin.y - list.origin.y, px(4.));
    assert_eq!(title.origin.x - row.origin.x, px(8. + 16.));
}

/// A 1024x768 workbench with `terminals` terminals in the panel.
fn workbench_with_terminals(terminals: usize, cx: &mut gpui::TestAppContext) -> (gpui::Entity<Workbench>, &mut gpui::VisualTestContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.simulate_resize(size(px(1024.), px(768.)));
    workbench.update_in(cx, |workbench, window, cx| {
        for _ in 0..terminals {
            workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx);
        }
    });
    cx.run_until_parked();
    (workbench, cx)
}

/// Presses at `from`, drags to the middle of the editor area above the panel and releases there. gpui starts a drag
/// after the pointer moves a few pixels with the button down, and the drop takes the group the drag-move handlers
/// marked, so a drop without them moves nothing.
fn drag_to_the_editor_area(from: gpui::Point<gpui::Pixels>, cx: &mut gpui::VisualTestContext) {
    use gpui::{Modifiers, MouseButton, point};
    let group = point(px(500.), px(200.));
    cx.simulate_mouse_move(from, None, Modifiers::none());
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    for step in [from + point(px(-10.), px(-10.)), from + point(px(-20.), px(-60.)), group - point(px(5.), px(5.)), group] {
        cx.simulate_mouse_move(step, MouseButton::Left, Modifiers::none());
    }
    cx.simulate_mouse_up(group, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
}

/// terminalTabsList.ts `TerminalTabsDragAndDrop`: a tab row pressed, dragged over the editor group and released there
/// moves the terminal from the panel into the group, through the row's drag and the group's drop handlers.
#[gpui::test]
fn dragging_a_terminal_tab_over_an_editor_group_moves_it_into_the_group(cx: &mut gpui::TestAppContext) {
    let (workbench, cx) = workbench_with_terminals(2, cx);
    let (first, second) = workbench.update(cx, |workbench, _| {
        let ids = workbench.terminal_view.group_instances();
        (ids[0][0], ids[1][0])
    });
    let row = cx.debug_bounds(format!("terminal-tab-title-{first}").leak()).expect("two terminals show the tabs").center();
    drag_to_the_editor_area(row, cx);
    workbench.update(cx, |workbench, _| {
        assert_eq!(workbench.terminal_view.group_instances(), vec![vec![second]], "the dragged terminal left the panel's groups");
        assert_eq!(workbench.active_terminal_editor(), Some(first), "and opened in the group the drop was over");
    });
}

/// terminalView.ts: with one terminal the tabs list hides, and the view title's single tab drags the active terminal.
#[gpui::test]
fn dragging_the_single_terminal_tab_over_an_editor_group_moves_it_into_the_group(cx: &mut gpui::TestAppContext) {
    let (workbench, cx) = workbench_with_terminals(1, cx);
    let id = workbench.update(cx, |workbench, _| workbench.terminal_view.group_instances()[0][0]);
    assert!(cx.debug_bounds(format!("terminal-tab-title-{id}").leak()).is_none(), "one terminal hides the tabs list");
    let tab = cx.debug_bounds("terminal-single-tab").expect("the view title shows the single tab").center();
    drag_to_the_editor_area(tab, cx);
    workbench.update(cx, |workbench, _| {
        assert!(workbench.terminal_view.group_instances().is_empty(), "the dragged terminal left the panel");
        assert_eq!(workbench.active_terminal_editor(), Some(id), "and opened in the group the drop was over");
    });
}

/// terminalResizeDimensionsOverlay.ts hides `cols x rows` on a 500ms timeout, not on the next frame that happens to paint.
#[gpui::test]
fn the_resize_overlay_hides_half_a_second_after_the_resize(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.simulate_resize(size(px(1024.), px(768.)));
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx));
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        let instance = &mut workbench.terminal_view.instances[0];
        instance.started -= std::time::Duration::from_secs(2);
        let id = instance.id;
        workbench.show_resize_overlay(id, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("terminal-resize-overlay").is_some());
    cx.executor().advance_clock(std::time::Duration::from_millis(400));
    cx.run_until_parked();
    assert!(cx.debug_bounds("terminal-resize-overlay").is_some());
    cx.executor().advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    assert!(cx.debug_bounds("terminal-resize-overlay").is_none());
}

/// terminalInstance.ts `attachCustomKeyEventHandler`: with Tab Focus Mode on, Tab is not passed to the terminal and
/// moves the focus; with it off the terminal keeps the focus and takes the key.
#[gpui::test]
fn in_tab_focus_mode_tab_leaves_the_terminal(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.update(|window, _| window.activate_window());
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx));
    cx.run_until_parked();
    let terminal_focused = |cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, _| workbench.terminal_view.focus.is_focused(window));
    assert!(terminal_focused(cx));
    cx.simulate_keystrokes("tab");
    assert!(terminal_focused(cx));

    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("editor.action.toggleTabFocusMode", Vec::new(), window, cx));
    cx.simulate_keystrokes("tab");
    assert!(!terminal_focused(cx));
}

/// rscode#87, #125: hovering a tab row (with a second terminal open) panicked with "must call prepaint before paint"
/// when gpui's `group_hover` turned the row's hidden actions to flex between prepaint and paint.
#[gpui::test]
fn hovering_the_tab_rows_shows_only_the_hovered_rows_actions(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.simulate_resize(size(px(1024.), px(768.)));
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx));
    cx.run_until_parked();
    let ids: Vec<u32> = workbench.update(cx, |workbench, _| workbench.terminal_view.group_instances().into_iter().flatten().collect());
    assert_eq!(ids.len(), 2);
    let rows: Vec<_> = ids.iter().map(|id| cx.debug_bounds(format!("terminal-tab-{id}").leak()).unwrap()).collect();
    let actions_shown = |cx: &mut gpui::VisualTestContext| ids.iter().map(|id| cx.debug_bounds(format!("terminal-tab-actions-{id}").leak()).is_some_and(|bounds| bounds.size.width > px(0.))).collect::<Vec<_>>();
    assert_eq!(actions_shown(cx), [false, false]);
    let off = rows[0].origin - gpui::point(px(40.), px(0.));
    let path = [rows[0].center(), rows[0].center() + gpui::point(px(10.), px(0.)), rows[1].center(), rows[1].center() - gpui::point(px(10.), px(0.)), rows[0].center(), off];
    let shown = [[true, false], [true, false], [false, true], [false, true], [true, false], [false, false]];
    for (position, shown) in path.into_iter().zip(shown) {
        cx.simulate_mouse_move(position, None, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(actions_shown(cx), shown, "pointer at {position:?}");
    }
}

/// A tabs list unmounted under the pointer (a kill leaving one terminal, the panel closed) gets no mouse move to end its
/// row's hover: gpui-fast's `hover_freeze::release_unhovered` tells the row `false` after the next frame, so the list
/// shown again with the pointer elsewhere shows no row's actions.
#[gpui::test]
fn a_row_hovered_when_the_tabs_list_goes_shows_no_actions_when_it_comes_back(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.simulate_resize(size(px(1024.), px(768.)));
    let new_terminal = |cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx));
        cx.run_until_parked();
    };
    let ids = |cx: &mut gpui::VisualTestContext| workbench.update(cx, |workbench, _| workbench.terminal_view.group_instances().into_iter().flatten().collect::<Vec<u32>>());
    let actions_shown = |cx: &mut gpui::VisualTestContext| ids(cx).into_iter().map(|id| cx.debug_bounds(format!("terminal-tab-actions-{id}").leak()).is_some_and(|bounds| bounds.size.width > px(0.))).collect::<Vec<_>>();
    let hover_first_row = |cx: &mut gpui::VisualTestContext| {
        let first = ids(cx)[0];
        let row = cx.debug_bounds(format!("terminal-tab-{first}").leak()).unwrap();
        cx.simulate_mouse_move(row.center(), None, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(actions_shown(cx), [true, false]);
        row.origin - gpui::point(px(40.), px(0.))
    };
    new_terminal(cx);
    new_terminal(cx);
    let off = hover_first_row(cx);
    let second = ids(cx)[1];
    workbench.update_in(cx, |workbench, window, cx| workbench.kill_terminal(second, window, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("terminal-tabs").is_none());
    cx.simulate_mouse_move(off, None, gpui::Modifiers::none());
    new_terminal(cx);
    assert_eq!(actions_shown(cx), [false, false], "after a kill left one terminal");
    let off = hover_first_row(cx);
    workbench.update(cx, |workbench, cx| workbench.close_terminal_view(cx));
    cx.run_until_parked();
    cx.simulate_mouse_move(off, None, gpui::Modifiers::none());
    workbench.update_in(cx, |workbench, window, cx| workbench.open_terminal_view(window, cx));
    cx.run_until_parked();
    assert_eq!(actions_shown(cx), [false, false], "after the panel closed");
}

fn cwd_pair(folder: &str, cwd: Option<&str>) -> super::WorkspaceFolderCwdPair {
    let path = Path::new("/some-root").join(folder);
    let cwd = cwd.map_or_else(|| path.clone(), |cwd| Path::new("/some-root").join(cwd));
    let is_overridden = cwd != path;
    super::WorkspaceFolderCwdPair { folder: config::workspace::WorkspaceFolder::file(path, folder.into()), cwd, is_absolute: false, is_overridden }
}

/// terminalActions.test.ts `shrinkWorkspaceFolderCwdPairs`.
#[test]
fn shrink_workspace_folder_cwd_pairs_keeps_one_pair_per_cwd() {
    use super::shrink_workspace_folder_cwd_pairs as shrink;
    let (a, b, c) = (cwd_pair("a", None), cwd_pair("b", None), cwd_pair("c", None));
    assert_eq!(shrink(vec![]), vec![]);
    assert_eq!(shrink(vec![a.clone()]), [a.clone()]);
    assert_eq!(shrink(vec![a.clone(), b.clone(), c.clone()]), [a.clone(), b, c.clone()]);
    let (b_in_a, c_in_a, d_in_c) = (cwd_pair("b", Some("a")), cwd_pair("c", Some("a")), cwd_pair("d", Some("c")));
    assert_eq!(shrink(vec![a.clone(), b_in_a.clone(), c_in_a]), [a.clone()], "all repeated");
    assert_eq!(shrink(vec![a.clone(), b_in_a.clone(), c.clone()]), [a.clone(), c.clone()], "two repeated + one different");
    assert_eq!(shrink(vec![a.clone(), b_in_a.clone(), c.clone(), d_in_c.clone()]), [a.clone(), c.clone()], "two repeated + two repeated");
    assert_eq!(shrink(vec![b_in_a, a.clone(), d_in_c, c.clone()]), [a, c], "two repeated + two repeated (reverse order)");
}

/// terminalActions.test.ts `createNewTerminal` 'should not fail with expired ServicesAccessor in multi-folder
/// workspaces': the cwd is picked from the folders, and a canceled pick creates no terminal.
#[gpui::test]
fn a_new_terminal_in_a_multi_folder_workspace_starts_in_the_picked_folder(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-terminal-pick-cwd-{}", std::process::id()));
    let (a, b) = (dir.join("a"), dir.join("b"));
    let mut workspace = config::workspace::Workspace::folder(a);
    workspace.folders.push(config::workspace::WorkspaceFolder::file(b.clone(), "b".into()));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), Some(workspace), crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    let run = |command: &str, cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command(command, Vec::new(), window, cx));
        cx.run_until_parked();
    };
    run("workbench.action.terminal.new", cx);
    let (placeholder, labels) = workbench.read_with(cx, |workbench, _| {
        let input = workbench.quick_inputs.current().expect("the cwd pick");
        let labels: Vec<_> = input
            .items()
            .iter()
            .filter_map(|entry| match entry {
                crate::quick_input::Entry::Item(item) => Some(item.label.clone()),
                _ => None,
            })
            .collect();
        (input.placeholder.clone(), labels)
    });
    assert_eq!(placeholder.as_deref(), Some("Select current working directory for new terminal"));
    assert_eq!(labels, ["a", "b"]);
    run("quickInput.next", cx);
    run("workbench.action.acceptSelectedQuickOpenItem", cx);
    let cwds = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.terminal_view.group_instances().concat().into_iter().map(|id| workbench.terminal_view.instance(id).unwrap().launch.cwd.clone()).collect::<Vec<_>>());
    assert_eq!(cwds(cx), [b]);

    run("workbench.action.terminal.new", cx);
    run("workbench.action.closeQuickOpen", cx);
    assert_eq!(cwds(cx).len(), 1, "a canceled pick creates no terminal");
}

/// A terminal in a panel at the window's right edge, 200 lines written and scrolled to the top.
fn terminal_with_output_at_the_right_edge(cx: &mut gpui::TestAppContext) -> (gpui::Entity<Workbench>, u32, &mut gpui::VisualTestContext) {
    let (workbench, cx) = workbench_with_terminals(1, cx);
    let id = workbench.update_in(cx, |workbench, window, cx| {
        workbench.execute_command("workbench.action.positionPanelRight", Vec::new(), window, cx);
        let id = workbench.terminal_view.group_instances()[0][0];
        let output: String = (0..200).map(|line| format!("Line {line}\r\n")).collect();
        workbench.terminal_data(id, output.as_bytes(), window, cx);
        workbench.terminal_view.instance_mut(id).unwrap().scroll(ghostty_vt::Scroll::Top);
        cx.notify();
        id
    });
    cx.run_until_parked();
    (workbench, id, cx)
}

/// xterm's `buffer.active.viewportY`: the first row shown, counted from the first scrollback line.
fn viewport_y(workbench: &gpui::Entity<Workbench>, id: u32, cx: &mut gpui::VisualTestContext) -> usize {
    workbench.read_with(cx, |workbench, _| {
        let term = &workbench.terminal_view.instance(id).unwrap().term;
        term.history_size() - term.display_offset()
    })
}

/// The terminal's track and slider as they painted.
fn scrollbar_bounds(workbench: &gpui::Entity<Workbench>, id: u32, cx: &mut gpui::VisualTestContext) -> (gpui::Bounds<gpui::Pixels>, gpui::Bounds<gpui::Pixels>) {
    workbench.read_with(cx, |workbench, _| {
        let (track, bar) = workbench.terminal_scrollbar_at(id, workbench.terminal_view.pane_bounds[&id]).unwrap();
        (track, super::grid::slider_bounds(track, bar))
    })
}

/// xtermTerminal.test.ts `supports dragging and track clicks from the outer gutter` (edgeScrollbar.ts): the window's
/// edge beside the panel reveals the terminal's scrollbar, a press there on the slider grabs it without a jump and
/// the drag scrolls, and a press there on the track below the slider scrolls down.
#[gpui::test]
fn the_window_edge_drags_and_presses_the_terminal_scrollbar(cx: &mut gpui::TestAppContext) {
    use gpui::{Modifiers, MouseButton, point};
    let (workbench, id, cx) = terminal_with_output_at_the_right_edge(cx);
    let gutter = cx.debug_bounds("edge-scrollbar-gutter").expect("the panel's card meets the window's right edge");
    let (track, slider) = scrollbar_bounds(&workbench, id, cx);
    let x = gutter.right() - px(1.);
    cx.simulate_mouse_move(point(x, track.top() + px(10.)), None, Modifiers::none());
    let revealed = workbench.read_with(cx, |workbench, _| workbench.terminal_view.scrollbar_edge_hovered == Some(id));

    let thumb_y = slider.bottom() - px(1.);
    let before_grab = viewport_y(&workbench, id, cx);
    cx.simulate_mouse_down(point(x, thumb_y), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    let after_grab = viewport_y(&workbench, id, cx);
    cx.simulate_mouse_move(point(x, thumb_y + px(5.)), Some(MouseButton::Left), Modifiers::none());
    cx.simulate_mouse_up(point(x, thumb_y + px(5.)), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    let after_drag = viewport_y(&workbench, id, cx);

    let track_y = track.bottom() - px(1.);
    cx.simulate_mouse_down(point(x, track_y), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    let paged = viewport_y(&workbench, id, cx) > after_drag;
    cx.simulate_mouse_up(point(x, track_y), MouseButton::Left, Modifiers::none());

    assert_eq!((revealed, after_grab != before_grab, after_drag > after_grab, paged), (true, false, true, true), "revealed, jumped, scrolled, paged");
}

/// xterm's scrollbar in the terminal itself: shown while the pointer is over the terminal, the slider dragged, a press
/// on the track centers the slider on the pointer (abstractScrollbar.ts `getDesiredScrollPositionFromOffset`) and
/// takes no selection.
#[gpui::test]
fn the_terminal_scrollbar_drags_and_takes_track_presses(cx: &mut gpui::TestAppContext) {
    use gpui::{Modifiers, MouseButton, point};
    let (workbench, id, cx) = terminal_with_output_at_the_right_edge(cx);
    let (track, slider) = scrollbar_bounds(&workbench, id, cx);
    let x = track.center().x;
    cx.simulate_mouse_move(point(x, slider.center().y), None, Modifiers::none());
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.terminal_view.hovered), Some(id), "the pointer over the track is over the terminal");

    cx.simulate_mouse_down(point(x, slider.center().y), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(viewport_y(&workbench, id, cx), 0, "a press on the slider does not jump");
    cx.simulate_mouse_move(point(x, slider.center().y + px(40.)), Some(MouseButton::Left), Modifiers::none());
    cx.simulate_mouse_up(point(x, slider.center().y + px(40.)), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert!(viewport_y(&workbench, id, cx) > 0, "the drag scrolls down");

    cx.simulate_mouse_down(point(x, track.bottom() - px(1.)), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(point(x, track.bottom() - px(1.)), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    let (offset, selected) = workbench.read_with(cx, |workbench, _| {
        let term = &workbench.terminal_view.instance(id).unwrap().term;
        (term.display_offset(), term.selection_range().is_some())
    });
    assert_eq!((offset, selected), (0, false), "a press at the track's end reaches the bottom and selects nothing");
    cx.simulate_mouse_move(point(x, track.center().y), None, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(viewport_y(&workbench, id, cx), workbench.read_with(cx, |workbench, _| workbench.terminal_view.instance(id).unwrap().term.history_size()), "the release ended the drag");
}

/// GPUI on Linux names a dead key composition after the composed keysym ("aacute"), a name with no key code, which the
/// dispatch took for a lone modifier and dropped. xterm.js types its character from the keypress, as it does any
/// printable key.
#[gpui::test]
fn a_key_without_a_key_code_types_its_character(cx: &mut gpui::TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    cx.update(|window, _| window.activate_window());
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.terminal.new", Vec::new(), window, cx));
    cx.run_until_parked();
    let typed = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.terminal_view.initial_hint_dismissed.contains(&workbench.terminal_view.instances[0].id));
    assert!(!typed(cx));
    let keystroke = gpui::Keystroke { modifiers: gpui::Modifiers::default(), key: "aacute".into(), key_char: Some("á".into()) };
    cx.update(|window, cx| window.dispatch_keystroke(keystroke, cx));
    cx.run_until_parked();
    assert!(typed(cx), "aacute reached the terminal");
}

#[gpui::test]
fn localized_terminal_actions_keep_the_terminal_title(cx: &mut gpui::TestAppContext) {
    let (workbench, cx) = workbench_with_terminals(1, cx);
    workbench.update_in(cx, |workbench, window, cx| {
        let _pack = crate::nls::test_pack::set(serde_json::json!({
            "vs/workbench/contrib/terminal/browser/terminalActions": {
                "workbench.action.terminal.rename.prompt": "Podaj nazwę terminala"
            }
        }));
        let terminal = workbench.terminal_view.active_instance_id().unwrap();
        let title = workbench.terminal_view.instance(terminal).unwrap().title();
        workbench.execute_command("workbench.action.terminal.rename", Vec::new(), window, cx);
        let id = workbench.quick_inputs.find_id(|owner| matches!(owner, super::Owner::Terminal(super::TerminalInput::Rename(_)))).unwrap();
        let input = workbench.quick_inputs.get(id).unwrap();
        assert_eq!(input.prompt.as_deref(), Some("Podaj nazwę terminala"));
        assert_eq!(input.input_box.value, title);
    });
}
