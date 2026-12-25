//! `pointerd --install` puts the editor plugins that came with this program into the editors on this
//! computer, and `--uninstall` takes them out again. A release holds, next to `bin`, the folder
//! `share/pointer` with the plugins. Homebrew keeps the two side by side as well.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use pointer_backends::copilot_bridge;

const EXTENSION: &str = "uhvesta.pointer-vscode";

/// VS Code and editors built on it: the command, and the app that has it on a Mac, where the command
/// is often not on the PATH.
const CODES: [(&str, &str); 5] = [
    ("code", "Visual Studio Code"),
    ("code-insiders", "Visual Studio Code - Insiders"),
    ("cursor", "Cursor"),
    ("codium", "VSCodium"),
    ("windsurf", "Windsurf"),
];

/// Set up `parts`, or the plugin of every editor found when none is named. Says what it did.
pub fn install(parts: &[String]) -> Result<String> {
    let plugins = plugins(&std::env::current_exe()?);
    let codes = codes();
    let has_nvim = on_path("nvim").is_some();
    let mut said = Vec::new();
    if parts.is_empty() {
        let plugins = plugins?;
        ensure!(
            has_nvim || !codes.is_empty(),
            "found neither VS Code nor Neovim here. Name what you want: pointerd --install vscode, nvim or copilot"
        );
        if !codes.is_empty() {
            said.extend(install_vscode(&plugins, &codes)?);
        }
        if has_nvim {
            said.push(install_nvim(&plugins, &nvim_data()?)?);
        }
        said.push("To use GitHub Copilot as the model, also run: pointerd --install copilot".to_owned());
        return Ok(said.join("\n"));
    }
    for part in parts {
        match part.as_str() {
            "vscode" => said.extend(install_vscode(plugins.as_ref().map_err(copy)?, &codes)?),
            "nvim" => said.push(install_nvim(plugins.as_ref().map_err(copy)?, &nvim_data()?)?),
            "copilot" => {
                let folder = copilot_bridge::install()?;
                said.push(format!("Copilot: ready, in {}. Choose it as the model in your editor.", folder.display()));
            }
            other => return unknown(other),
        }
    }
    Ok(said.join("\n"))
}

pub fn uninstall(parts: &[String]) -> Result<String> {
    let all = ["vscode", "nvim", "copilot"].map(str::to_owned);
    let mut said = Vec::new();
    for part in if parts.is_empty() { &all } else { parts } {
        match part.as_str() {
            "vscode" => {
                for (name, code) in codes() {
                    let output = Command::new(code).args(["--uninstall-extension", EXTENSION]).output()?;
                    said.push(format!("{name}: {}", if output.status.success() { "removed" } else { "it wasn't there" }));
                }
            }
            "nvim" => said.push(format!("Neovim: {}", remove(&nvim_data()?.join("site/pack/pointer"))?)),
            "copilot" => {
                let folder = copilot_bridge::folder().context("there is no home folder")?;
                said.push(format!("Copilot: {}", remove(&folder)?));
            }
            other => return unknown(other),
        }
    }
    Ok(said.join("\n"))
}

fn unknown(part: &str) -> Result<String> {
    bail!("pointer has nothing called {part} to set up. It has vscode, nvim and copilot")
}

fn copy(problem: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{problem}")
}

/// `share/pointer`, for the program at `program`, which may be a link as it is with Homebrew.
fn plugins(program: &Path) -> Result<PathBuf> {
    let program = program.canonicalize()?;
    let folder = program.parent().and_then(Path::parent).map(|root| root.join("share/pointer"));
    folder.filter(|folder| folder.is_dir()).context(
        "this pointerd came without the editor plugins. Install it with `brew install uhvesta/tap/pointer`, \
         or see the README for how to build them",
    )
}

fn install_vscode(plugins: &Path, codes: &[(&str, PathBuf)]) -> Result<Vec<String>> {
    ensure!(
        !codes.is_empty(),
        "VS Code was not found. In VS Code, run \"Shell Command: Install 'code' command in PATH\", and try again"
    );
    let mut said = Vec::new();
    for (name, code) in codes {
        let output = Command::new(code)
            .arg("--install-extension")
            .arg(plugins.join("pointer.vsix"))
            .arg("--force")
            .output()
            .with_context(|| format!("{} can't be started", code.display()))?;
        let problem = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "{name} did not take the extension: {}", problem.trim());
        said.push(format!("{name}: installed. Reload its window, then click Pointer in the status bar."));
    }
    Ok(said)
}

fn install_nvim(plugins: &Path, data: &Path) -> Result<String> {
    let to = data.join("site/pack/pointer/start/pointer");
    // Nothing of an older version stays behind.
    remove(&to)?;
    copy_folder(&plugins.join("nvim"), &to)?;
    let is_lazy = data.join("lazy/lazy.nvim").exists();
    let how = if is_lazy {
        format!("add this to your lazy.nvim plugins:\n  {{ dir = \"{}\", main = \"pointer\", opts = {{}} }}", to.display())
    } else {
        "add this to your init.lua:\n  require(\"pointer\").setup()".to_owned()
    };
    Ok(format!("Neovim: installed. If you haven't yet, {how}"))
}

fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from).with_context(|| format!("{} is missing", from.display()))? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_folder(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

fn remove(folder: &Path) -> Result<&'static str> {
    // A link to a checkout goes, and the checkout stays.
    if folder.is_symlink() {
        std::fs::remove_file(folder)?;
    } else if folder.exists() {
        std::fs::remove_dir_all(folder)?;
    } else {
        return Ok("it wasn't there");
    }
    Ok("removed")
}

/// Where Neovim keeps its data, and looks for packages.
fn nvim_data() -> Result<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let data = if cfg!(windows) {
        set("LOCALAPPDATA").map(|folder| folder.join("nvim-data"))
    } else {
        set("XDG_DATA_HOME").or_else(|| Some(set("HOME")?.join(".local/share"))).map(|folder| folder.join("nvim"))
    };
    data.context("there is no home folder to find Neovim's data in")
}

fn codes() -> Vec<(&'static str, PathBuf)> {
    let homes = std::env::var_os("HOME").into_iter().chain([OsString::from("/")]);
    let apps: Vec<_> = homes.map(|home| PathBuf::from(home).join("Applications")).collect();
    let in_app = |command: &str, app: &str| {
        let inside = format!("{app}.app/Contents/Resources/app/bin/{command}");
        apps.iter().map(|folder| folder.join(&inside)).find(|path| path.is_file())
    };
    let find = |(command, app)| Some((app, on_path(command).or_else(|| in_app(command, app))?));
    CODES.into_iter().filter_map(find).collect()
}

fn on_path(command: &str) -> Option<PathBuf> {
    let names = if cfg!(windows) { vec![format!("{command}.cmd"), format!("{command}.exe")] } else { vec![command.into()] };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)).collect::<Vec<_>>())
        .find(|path| path.is_file())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    /// A release as it is on disk after `brew install`, with an editor that notes how it was called.
    fn installed(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("pointer-install-{name}-{}", std::process::id()));
        let cellar = root.join("Cellar/pointer/1.0.0");
        for folder in ["Cellar/pointer/1.0.0/bin", "Cellar/pointer/1.0.0/share/pointer/nvim/lua/pointer", "bin"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::fs::write(cellar.join("bin/pointerd"), "").unwrap();
        std::fs::write(cellar.join("share/pointer/nvim/lua/pointer/init.lua"), "-- new").unwrap();
        symlink("../Cellar/pointer/1.0.0/bin/pointerd", root.join("bin/pointerd")).unwrap();
        let code = root.join("bin/code");
        std::fs::write(&code, "#!/bin/sh\necho \"$@\" >> \"$0.log\"\n").unwrap();
        std::fs::set_permissions(&code, PermissionsExt::from_mode(0o755)).unwrap();
        root
    }

    #[test]
    fn plugins_are_found_through_the_link_that_brew_makes() {
        let root = installed("link");
        let plugins = plugins(&root.join("bin/pointerd")).unwrap();
        assert!(plugins.ends_with("Cellar/pointer/1.0.0/share/pointer"));

        let said = install_vscode(&plugins, &[("VS Code", root.join("bin/code"))]).unwrap();
        assert!(said[0].starts_with("VS Code: installed"), "{said:?}");
        let called = std::fs::read_to_string(root.join("bin/code.log")).unwrap();
        assert_eq!(called.trim(), format!("--install-extension {}/pointer.vsix --force", plugins.display()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_newer_neovim_plugin_replaces_the_older_one() {
        let root = installed("nvim");
        let plugins = plugins(&root.join("bin/pointerd")).unwrap();
        let data = root.join("nvim");
        let plugin = data.join("site/pack/pointer/start/pointer");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("gone.lua"), "").unwrap();

        let said = install_nvim(&plugins, &data).unwrap();
        assert!(said.contains("require(\"pointer\").setup()"), "{said}");
        assert_eq!(std::fs::read_to_string(plugin.join("lua/pointer/init.lua")).unwrap(), "-- new");
        assert!(!plugin.join("gone.lua").exists());

        std::fs::create_dir_all(data.join("lazy/lazy.nvim")).unwrap();
        assert!(install_nvim(&plugins, &data).unwrap().contains("dir = "));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn uninstalling_leaves_a_linked_checkout_alone() {
        let root = installed("unlink");
        let link = root.join("link");
        symlink(root.join("Cellar"), &link).unwrap();
        assert_eq!(remove(&link).unwrap(), "removed");
        assert!(root.join("Cellar").exists());
        assert_eq!(remove(&link).unwrap(), "it wasn't there");
        std::fs::remove_dir_all(root).unwrap();
    }
}
