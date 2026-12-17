use std::path::{Path, PathBuf};

use gpui::{Context, Task, Window};
use serde_json::Value;

use crate::commands::Outcome;
use crate::quick_input::{Entry, Item, Kind, QuickInput, path_label};

use super::Workbench;

/// externalTerminal.ts `DEFAULT_TERMINAL_OSX`.
const DEFAULT_TERMINAL_OSX: &str = "Terminal.app";

impl Workbench {
    pub(super) fn register_external_terminal_actions(&mut self) {
        self.commands.register("workbench.action.terminal.openNativeConsole", |workbench, _, window, cx| {
            let cwd = workbench.native_console_cwd(window, cx);
            cx.spawn(async move |workbench, cx| {
                let Some(cwd) = cwd.await else { return };
                workbench.update(cx, |workbench, _| workbench.spawn_external_terminal(cwd)).ok();
            })
            .detach();
            Outcome::done()
        });
        self.commands.register("openInTerminal", |workbench, args, window, cx| workbench.open_resources_in_terminal(&args, false, window, cx));
        self.commands.register("openInIntegratedTerminal", |workbench, args, window, cx| workbench.open_resources_in_terminal(&args, true, window, cx));
    }

    /// externalTerminal.contribution.ts `openNativeConsole`: with several workspace folders the picked one (None when
    /// the pick is dismissed), else the last active workspace root, else the active file's folder, else no cwd, which
    /// `open` turns into the home directory.
    /// A folder of another scheme is not a cwd (`root?.scheme === Schemas.file`): the active file's folder or no cwd.
    pub(super) fn native_console_cwd(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<Option<Option<PathBuf>>> {
        let active = self.editors.active().filter(|editor| editor.document().scheme == "file").map(|editor| editor.document().path.clone());
        let active_folder = active.as_ref().and_then(|file| file.parent().map(Path::to_path_buf));
        if let Some(workspace) = self.workspace().filter(|workspace| workspace.folders.len() > 1).cloned() {
            let items = workspace.folders.iter().enumerate().map(|(index, folder)| {
                Entry::Item(Item { handle: index as i64, label: folder.name.clone(), description: Some(path_label(folder.fs_path(), Some(&workspace))), ..Item::default() })
            });
            let mut input = QuickInput::new(0, Kind::QuickPick);
            input.placeholder = Some(crate::nls::localize_key(Some("vs/workbench/contrib/externalTerminal/electron-browser/externalTerminal.contribution#selectWorkspace"), "Select workspace folder").into_owned());
            input.set_items(items.collect());
            let picked = self.choose(input, window, cx);
            return cx.background_executor().spawn(async move {
                let Ok(Ok(Value::Number(index))) = picked.await else { return None };
                Some(workspace.folders[index.as_u64()? as usize].local_path().map(Path::to_path_buf).or(active_folder))
            });
        }
        let root = self.workspace().and_then(|workspace| {
            let containing = active.as_ref().and_then(|file| workspace.folders.iter().find(|folder| file.starts_with(folder.fs_path())));
            containing.or(workspace.folders.first()).and_then(|folder| folder.local_path()).map(Path::to_path_buf)
        });
        Task::ready(Some(root.or(active_folder)))
    }

    /// externalTerminal.contribution.ts `openInTerminal` and `openInIntegratedTerminal`: a terminal in each distinct
    /// folder of the resources, a file's parent for a file.
    fn open_resources_in_terminal(&mut self, args: &[Value], integrated: bool, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        let mut cwds: Vec<PathBuf> = Vec::new();
        for resource in self.multi_selected_resources(args, window) {
            let cwd = if resource.is_dir() { resource } else { resource.parent().map(Path::to_path_buf).unwrap_or(resource) };
            if !cwds.contains(&cwd) {
                cwds.push(cwd);
            }
        }
        for cwd in cwds {
            match integrated {
                true => self.create_terminal_in(cwd, window, cx),
                false => self.spawn_external_terminal(Some(cwd)),
            }
        }
        Outcome::done()
    }

    fn spawn_external_terminal(&mut self, cwd: Option<PathBuf>) {
        let exec = self.setting("terminal.external.osxExec");
        let (program, args) = open_terminal_command(exec.as_str(), cwd.as_deref());
        let mut command = std::process::Command::new(program);
        command.args(&args);
        if let Some(cwd) = &cwd {
            command.current_dir(cwd);
        }
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(crate::terminal::sanitized_away) {
                command.env_remove(key);
            }
        }
        match command.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(error) => self.notify_error(error.to_string()),
        }
    }
}

/// externalTerminalService.ts `MacExternalTerminalService.spawnTerminal`: `/usr/bin/open -a <osxExec> [cwd]`.
fn open_terminal_command(osx_exec: Option<&str>, cwd: Option<&Path>) -> (&'static str, Vec<PathBuf>) {
    let terminal_app = osx_exec.filter(|exec| !exec.is_empty()).unwrap_or(DEFAULT_TERMINAL_OSX);
    let mut args = vec![PathBuf::from("-a"), PathBuf::from(terminal_app)];
    args.extend(cwd.map(Path::to_path_buf));
    ("/usr/bin/open", args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_terminal_command_defaults_to_terminal_app() {
        let (program, args) = open_terminal_command(None, Some(Path::new("/work")));
        assert_eq!(program, "/usr/bin/open");
        assert_eq!(args, [PathBuf::from("-a"), "Terminal.app".into(), "/work".into()]);
        assert_eq!(open_terminal_command(Some(""), None).1, [PathBuf::from("-a"), "Terminal.app".into()]);
    }

    #[test]
    fn open_terminal_command_uses_osx_exec() {
        let (_, args) = open_terminal_command(Some("iTerm.app"), None);
        assert_eq!(args, [PathBuf::from("-a"), "iTerm.app".into()]);
    }

    /// externalTerminal.contribution.ts `openNativeConsole`: several workspace folders ask with a folder pick.
    #[gpui::test]
    fn open_native_console_picks_a_folder_in_a_multi_root_workspace(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let dir = std::env::temp_dir().join(format!("code-gpui-native-console-{}", std::process::id()));
        let (one, two) = (dir.join("one"), dir.join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let mut workspace = config::workspace::Workspace::folder(one);
        workspace.folders.push(config::workspace::WorkspaceFolder::file(two.clone(), "two".into()));
        let (sender, _messages) = std::sync::mpsc::channel();
        let (workbench, cx) = cx.add_window_view(|_, cx| {
            Workbench::new(theme, app_root.clone(), Some(workspace), crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx)
        });

        let cwd = workbench.update_in(cx, |workbench, window, cx| workbench.native_console_cwd(window, cx));
        cx.run_until_parked();
        let (placeholder, labels) = workbench.read_with(cx, |workbench, _| {
            let input = workbench.quick_inputs.current().expect("the folder pick");
            let labels = input.items().iter().filter_map(|entry| match entry {
                Entry::Item(item) => Some((item.label.clone(), item.description.clone())),
                _ => None,
            });
            (input.placeholder.clone(), labels.collect::<Vec<_>>())
        });
        assert_eq!(placeholder.as_deref(), Some("Select workspace folder"));
        assert_eq!(labels, [("one".to_string(), Some("one".to_string())), ("two".to_string(), Some("two".to_string()))]);
        workbench.update_in(cx, |workbench, window, cx| {
            _ = workbench.execute_command("quickInput.next", vec![], window, cx);
        });
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.acceptSelectedQuickOpenItem", vec![], window, cx));
        cx.run_until_parked();
        assert_eq!(futures::executor::block_on(cwd), Some(Some(two)));

        let dismissed = workbench.update_in(cx, |workbench, window, cx| workbench.native_console_cwd(window, cx));
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.closeQuickOpen", vec![], window, cx));
        cx.run_until_parked();
        assert_eq!(futures::executor::block_on(dismissed), None, "a dismissed pick opens no terminal");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
