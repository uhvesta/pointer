use std::path::Path;
use std::sync::{Arc, Mutex};

use config::registry::Registry;
use config::service::Settings;
use exthost::scan::scan_extension;
use files::watcher::{RECURSIVE_WATCH_LIMIT, WatchError, WatchErrorKind};
use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;

use super::{IGNORE_ENOSPC_KEY, INSTRUCTIONS_COMMAND, INSTRUCTIONS_URL, RELOAD_WINDOW};
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::notifications::{Priority, Severity};
use crate::theme::load_theme;
use crate::workbench::Workbench;

const MESSAGE: &str = "Unable to watch for file changes. Please follow the instructions link to resolve this issue.";

/// A window on `folder` with its file watcher started, as main.rs starts it before it restores the workspace state.
fn open<'a>(folder: &Path, cx: &'a mut TestAppContext) -> (gpui::Entity<Workbench>, &'a mut VisualTestContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let workspace = config::workspace::Workspace::folder(folder.to_path_buf());
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), folder.join("user"), Some(workspace.clone()))));
    cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), Some(workspace), Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.start_file_watcher(cx);
        workbench
    })
}

/// The watch limit as the workspace's recursive watch reports it; files' `a_folder_created_past_the_watch_limit_reaches_on_error`
/// meets it for real (the test scheduler takes no wake from the watcher's thread).
fn hit_the_watch_limit(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) {
    let on_error = workbench.read_with(cx, |workbench, _| workbench.text_files.watcher.as_ref().unwrap().error_handler().expect("the watcher reports its errors"));
    on_error(&WatchError::generic(RECURSIVE_WATCH_LIMIT));
}

fn prompts(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) -> Vec<u64> {
    workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.iter().filter(|item| item.message.raw == MESSAGE).map(|item| item.key).collect())
}

/// workspaceWatcher.ts `onDidWatchError` with ENOSPC: one sticky warning per window (parcelWatcher.ts
/// `enospcErrorLogged`), whose Instructions open the fwlink through the opener.
#[gpui::test]
fn the_watch_limit_prompts_once_with_instructions(cx: &mut TestAppContext) {
    let folder = std::env::temp_dir().join(format!("code-gpui-enospc-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (workbench, cx) = open(&folder, cx);
    workbench.read_with(cx, |workbench, _| (workbench.watch_errors)(&WatchError::path_not_found()));
    cx.run_until_parked();
    assert!(prompts(&workbench, cx).is_empty(), "only the watch limit prompts");

    hit_the_watch_limit(&workbench, cx);
    hit_the_watch_limit(&workbench, cx);
    cx.run_until_parked();
    let [key] = prompts(&workbench, cx)[..] else { panic!("one prompt: {:?}", prompts(&workbench, cx)) };
    workbench.read_with(cx, |workbench, _| {
        let item = workbench.notifications.model.item(key).unwrap();
        assert!(item.sticky());
        assert_eq!(item.severity, Severity::Warning);
        assert_eq!(item.primary.iter().map(|action| action.label.as_str()).collect::<Vec<_>>(), ["Instructions"]);
        assert_eq!(item.secondary.iter().map(|action| action.label.as_str()).collect::<Vec<_>>(), ["Don't Show Again"]);
    });
    // Through the opener: the trusted domains prompt (which refuses in tests) holds back an untrusted domain.
    workbench.update_in(cx, |workbench, window, cx| workbench.run_notification_action(key, 0, window, cx));
    cx.run_until_parked();
    assert!(prompts(&workbench, cx).is_empty(), "Instructions closes the notification");
    assert_eq!(cx.opened_url(), None, "the link goes through the opener's domain check");
    hit_the_watch_limit(&workbench, cx);
    cx.run_until_parked();
    assert!(prompts(&workbench, cx).is_empty(), "once per window");

    workbench.read_with(cx, |workbench, _| workbench.application_storage.lock().unwrap().set(crate::trusted_domains::STORAGE_KEY, json!(["https://go.microsoft.com"]).to_string()));
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(INSTRUCTIONS_COMMAND, Vec::new(), window, cx)));
    cx.run_until_parked();
    assert_eq!(cx.opened_url().as_deref(), Some(INSTRUCTIONS_URL));
    std::fs::remove_dir_all(&folder).unwrap();
}

/// nodejsWatcherLib.ts has no `enospcErrorLogged`: a flat watch that meets the limit prompts again once the warning
/// is closed, also after the recursive watcher's one.
#[gpui::test]
fn a_flat_watch_at_the_watch_limit_prompts_again_after_the_warning_closes(cx: &mut TestAppContext) {
    let folder = std::env::temp_dir().join(format!("code-gpui-enospc-flat-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (workbench, cx) = open(&folder, cx);
    let flat = |cx: &mut VisualTestContext| workbench.read_with(cx, |workbench, _| (workbench.watch_errors)(&WatchError::new(WatchErrorKind::MaxFilesWatch)));
    hit_the_watch_limit(&workbench, cx);
    for _ in 0..2 {
        cx.run_until_parked();
        let [key] = prompts(&workbench, cx)[..] else { panic!("one prompt: {:?}", prompts(&workbench, cx)) };
        workbench.update_in(cx, |workbench, window, cx| workbench.close_notification(key, window, cx));
        flat(cx);
    }
    cx.run_until_parked();
    let shown = prompts(&workbench, cx).len();
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(shown, 1);
}

/// notificationService.ts `neverShowAgain` (WORKSPACE scope): Don't Show Again closes the warning and is kept in
/// workspace storage.
#[gpui::test]
fn dont_show_again_closes_the_warning_and_is_kept_for_the_workspace(cx: &mut TestAppContext) {
    let folder = std::env::temp_dir().join(format!("code-gpui-enospc-never-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (workbench, cx) = open(&folder, cx);
    hit_the_watch_limit(&workbench, cx);
    cx.run_until_parked();
    let [key] = prompts(&workbench, cx)[..] else { panic!("one prompt: {:?}", prompts(&workbench, cx)) };
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("_notifications.runSecondaryAction", vec![json!(key), json!(0)], window, cx)));
    assert!(prompts(&workbench, cx).is_empty(), "Don't Show Again closes the notification");
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.workspace_storage.lock().unwrap().get(IGNORE_ENOSPC_KEY), Some("true"));
        assert_eq!(workbench.profile_storage.lock().unwrap().get(IGNORE_ENOSPC_KEY), None, "workspace scope");
    });
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Set by the test that runs the ignored one in a user namespace it made (files' watcher tests use the same marker).
#[cfg(target_os = "linux")]
const UNSHARED: &str = "RSCODE_TEST_IN_NEW_USER_NAMESPACE";

/// The workspace watch meets the watch limit for real at startup: the error `Watcher::watch` returns reaches the
/// window, which prompts once main.rs has restored the workspace storage. Linux: in a user namespace whose
/// `max_inotify_watches` is 0 (the host's limit is untouched).
#[cfg(target_os = "linux")]
#[test]
fn a_watch_that_failed_at_startup_prompts() {
    if !std::process::Command::new("unshare").args(["-r", "true"]).status().is_ok_and(|status| status.success()) {
        return eprintln!("skipped: no unprivileged user namespace");
    }
    let inner = "workbench::workspace_watcher::tests::a_watch_that_failed_at_startup_prompts_in_a_user_namespace";
    let output = std::process::Command::new("unshare").arg("-r").arg(std::env::current_exe().unwrap()).args(["--exact", inner, "--ignored"]).env(UNSHARED, "1").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}{}", String::from_utf8_lossy(&output.stderr));
}

#[cfg(target_os = "linux")]
#[gpui::test]
#[ignore = "run by a_watch_that_failed_at_startup_prompts inside a user namespace"]
fn a_watch_that_failed_at_startup_prompts_in_a_user_namespace(cx: &mut TestAppContext) {
    assert!(std::env::var_os(UNSHARED).is_some(), "run only by the test above: it would lower the limit of this user namespace");
    std::fs::write("/proc/sys/user/max_inotify_watches", "0").unwrap();
    let folder = std::env::temp_dir().join(format!("code-gpui-enospc-fresh-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (workbench, cx) = open(&folder, cx);
    workbench.update(cx, |workbench, _| workbench.restore_workspace_state(Arc::new(Mutex::new(storage::Storage::in_memory()))));
    cx.run_until_parked();
    let prompted = prompts(&workbench, cx).len();
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(prompted, 1);
}

/// main.rs starts the watcher before it restores the workspace storage: an error the watch met at once is answered
/// with the restored storage.
#[gpui::test]
fn dont_show_again_of_an_earlier_session_holds_for_a_watch_that_failed_at_startup(cx: &mut TestAppContext) {
    let mut restored = storage::Storage::in_memory();
    restored.set(IGNORE_ENOSPC_KEY, "true".into());
    let folder = std::env::temp_dir().join(format!("code-gpui-enospc-restored-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (workbench, cx) = open(&folder, cx);
    hit_the_watch_limit(&workbench, cx);
    workbench.update(cx, |workbench, _| workbench.restore_workspace_state(Arc::new(Mutex::new(restored))));
    cx.run_until_parked();
    let shown = prompts(&workbench, cx);
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(shown.is_empty());
}

/// workspaceWatcher.ts `onDidWatchError` with EUNKNOWN (parcelWatcher.ts `onUnexpectedError`): a sticky, silent
/// warning with Reload.
#[gpui::test]
fn an_unexpected_watcher_error_offers_a_reload(cx: &mut TestAppContext) {
    let folder = std::env::temp_dir().join(format!("code-gpui-eunknown-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (workbench, cx) = open(&folder, cx);
    let on_error = workbench.read_with(cx, |workbench, _| workbench.text_files.watcher.as_ref().unwrap().error_handler().unwrap());
    on_error(&WatchError::generic("Unexpected error: read failed (EUNKNOWN)"));
    cx.run_until_parked();
    const STOPPED: &str = "File changes watcher stopped unexpectedly. A reload of the window may enable the watcher again unless the workspace cannot be watched for file changes.";
    let stopped = |cx: &mut VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.iter().filter(|item| item.message.raw == STOPPED).map(|item| item.key).collect::<Vec<_>>());
    let [key] = stopped(cx)[..] else { panic!("one warning: {:?}", stopped(cx)) };
    workbench.read_with(cx, |workbench, _| {
        let item = workbench.notifications.model.item(key).unwrap();
        assert!(item.sticky());
        assert_eq!(item.severity, Severity::Warning);
        assert_eq!(item.priority, Priority::Silent);
        assert_eq!(item.primary.iter().map(|action| (action.id.as_str(), action.label.as_str())).collect::<Vec<_>>(), [(RELOAD_WINDOW, "Reload")]);
    });
    std::fs::remove_dir_all(&folder).unwrap();
}

/// workspaceWatcher.ts `onDidWatchError` with a folder inotify refuses (no read permission): the error reaches the
/// window's `onDidWatchError`, the window and the extension host session go on, and the session still gets the
/// changes of the folder after it from the window's watcher (mainThreadFileSystemEventService.ts, `FileChanges`).
#[cfg(unix)]
#[gpui::test]
fn a_folder_that_cannot_be_watched_ends_neither_the_window_nor_the_session(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    let root = std::env::temp_dir().join(format!("code-gpui-watch-denied-{}", std::process::id()));
    let denied = root.join("denied");
    let watched = root.join("watched");
    std::fs::create_dir_all(&denied).unwrap();
    std::fs::create_dir_all(&watched).unwrap();
    std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read_dir(&denied).is_ok();
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    // A path it cannot stat (a NUL byte) is suspended without an error (parcelWatcher.ts `isPathValid`); the refused
    // folder comes before the watched one.
    let mut workspace = config::workspace::Workspace::folder(PathBuf::from("/nonexistent/fol\0der"));
    for folder in [&denied, &watched] {
        workspace.folders.push(config::workspace::WorkspaceFolder::file(folder.clone(), folder.file_name().unwrap().to_string_lossy().into_owned()));
    }
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), root.join("user"), Some(workspace.clone()))));
    let (errors, reported) = std::sync::mpsc::channel::<String>();
    let errors = Mutex::new(errors);
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), Some(workspace), Languages::new(&[]), settings.clone(), HostSync::new(std::sync::mpsc::channel().0), cx);
        let window_errors = workbench.watch_errors.clone();
        workbench.watch_errors = Arc::new(move |error: &WatchError| {
            errors.lock().unwrap().send(error.to_string()).unwrap();
            window_errors(error);
        });
        workbench
    });
    // The watcher's thread wakes the window from outside the test scheduler.
    cx.executor().allow_parking();
    workbench.update(cx, |workbench, cx| workbench.start_file_watcher(cx));
    // extension_host_start.rs `run_session`: the session takes the workspace's changes from the window's watcher.
    let mut session = workbench.read_with(cx, |workbench, _| {
        exthost::main_thread_files::MainThreadFiles::new(&workbench.file_changes, &[], settings, exthost::Inbox::default().waker(), workbench.watch_errors.clone())
    });
    let file = watched.join("a.txt");
    let mut seen = false;
    for _ in 0..100 {
        std::fs::write(&file, "x").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        if session.take_events().iter().any(|event| event.to_string().contains("a.txt")) {
            seen = true;
            break;
        }
    }
    cx.run_until_parked();
    let window_watches = workbench.read_with(cx, |workbench, _| workbench.text_files.watcher.as_ref().map(|watcher| watcher.roots().len()));
    std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    // Root, and FSEvents, watch the folder anyway.
    if cfg!(target_os = "linux") && !readable {
        let reported: Vec<String> = reported.try_iter().collect();
        assert_eq!(reported.len(), 1, "the refused folder reaches onDidWatchError once: {reported:?}");
        assert!(reported[0].contains("denied"), "{reported:?}");
    }
    assert_eq!(window_watches, Some(3), "the window's watcher goes on with every folder");
    assert!(seen, "the session gets the changes of the folder after the refused one");
}
