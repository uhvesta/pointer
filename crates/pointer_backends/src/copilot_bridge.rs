//! The bridge to Copilot for a `pointerd` that was installed and has no checkout around it. What it
//! needs from npm is over 200 MB and differs by system, so it is fetched only for those who want it.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::config::user_folder;

const SCRIPT: &str = include_str!("../../../tools/copilot-bridge/index.mjs");
const PACKAGE: &str = include_str!("../../../tools/copilot-bridge/package.json");

pub fn folder() -> Option<PathBuf> {
    Some(user_folder()?.join("copilot-bridge"))
}

/// Write the bridge to its folder, and let npm fetch the rest there.
pub fn install() -> Result<PathBuf> {
    let folder = folder().context("there is no home folder to put the Copilot bridge in")?;
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("index.mjs"), SCRIPT)?;
    std::fs::write(folder.join("package.json"), PACKAGE)?;
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let status = Command::new(npm)
        .args(["install", "--omit=dev", "--no-fund", "--no-audit"])
        .current_dir(&folder)
        .status()
        .context("npm can't be started. It comes with Node.js: run `brew install node`, or see https://nodejs.org")?;
    ensure!(status.success(), "npm could not install the Copilot bridge in {}", folder.display());
    Ok(folder)
}

/// The installed bridge, brought up to date with this program.
pub(crate) fn installed_script() -> Option<PathBuf> {
    refreshed(&folder()?)
}

fn refreshed(folder: &Path) -> Option<PathBuf> {
    let script = folder.join("index.mjs");
    if !folder.join("node_modules").exists() {
        return None;
    }
    if std::fs::read_to_string(&script).ok()? != SCRIPT {
        std::fs::write(&script, SCRIPT).ok()?;
    }
    Some(script)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installed_bridge_follows_the_program() {
        let folder = std::env::temp_dir().join(format!("pointer-bridge-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("index.mjs"), "an older one").unwrap();
        assert_eq!(refreshed(&folder), None, "npm has not been here");

        std::fs::create_dir_all(folder.join("node_modules")).unwrap();
        assert_eq!(refreshed(&folder), Some(folder.join("index.mjs")));
        assert_eq!(std::fs::read_to_string(folder.join("index.mjs")).unwrap(), SCRIPT);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
