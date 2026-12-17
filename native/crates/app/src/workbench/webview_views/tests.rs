use std::path::Path;
use std::sync::{Arc, Mutex};

use config::registry::Registry;
use config::service::Settings;
use gpui::{TestAppContext, VisualTestContext};
use serde_json::{Value, json};

use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;
use crate::workbench::activity::Badge;
use crate::workbench::view_panes::PaneContainer;

/// viewsExtensionPoint.ts registers a `type: webview` view in its own container under its `when`, like a tree view:
/// a Source Control webview view resolves only while its `when` holds and its pane shows, and badges Source Control.
#[gpui::test]
fn a_webview_view_shows_in_its_own_container_while_its_when_holds(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-webview-view-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let workspace = config::workspace::Workspace::folder(dir.clone());
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), dir.join("User"), Some(workspace.clone()))));
    let view = json!({ "type": "webview", "id": "test.web", "name": "Web", "when": "test.show" });
    let extension = exthost::scan::ScannedExtension { id: "test.views".into(), location: "/x".into(), description: json!({ "contributes": { "views": { "scm": [view] } } }).into() };
    let (sender, receiver) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), Some(workspace), Languages::new(&[]), settings, HostSync::new(sender), cx);
        workbench.set_tree_views(std::slice::from_ref(&extension), cx);
        workbench.extensions = vec![extension];
        workbench
    });
    let draw = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| drop(window.draw(cx)));
        cx.run_until_parked();
    };
    cx.update(|window, _| window.activate_window());
    draw(cx);
    let focus_view = |cx: &mut VisualTestContext| {
        drop(workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("test.web.focus", Vec::new(), window, cx)));
        draw(cx);
        receiver.try_iter().filter(|message| message.method == "$resolveWebviewView").map(|message| message.args[1].clone()).collect::<Vec<Value>>()
    };
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_views_request("$registerWebviewViewProvider", &[json!({ "id": "test.views" }), json!("test.web"), json!({})], window, cx)));

    assert_eq!(focus_view(cx), Vec::<Value>::new(), "a webview view whose when is false is not shown");
    drop(workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("_setContext", vec![json!("test.show"), json!(true)], window, cx)));
    draw(cx);
    assert_eq!(focus_view(cx), vec![json!("test.web")]);
    assert!(workbench.read_with(cx, |workbench, _| workbench.view_pane_expanded(PaneContainer::Scm, "test.web")));

    let badges = |badge: Value, container: &str, cx: &mut VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_views_request("$setWebviewViewBadge", &[json!("webview-view-1"), badge], window, cx)));
        workbench.read_with(cx, |workbench, _| workbench.container_badges(container))
    };
    assert!(badges(json!({ "value": 3, "tooltip": "3 items" }), "workbench.view.scm", cx).contains(&Badge::Number(3)));
    assert!(!badges(json!({ "value": 3 }), "workbench.view.explorer", cx).contains(&Badge::Number(3)));
    assert!(!badges(Value::Null, "workbench.view.scm", cx).contains(&Badge::Number(3)));
    std::fs::remove_dir_all(&dir).unwrap();
}
