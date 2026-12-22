//! Whose settings to follow. A `.pointer.json` in a project may name programs to run, and servers to
//! send code and API keys to. Anyone can put one in a repository, so it counts only once the user
//! has agreed to that very text. What they agreed to is kept in `~/.config/pointer/trusted.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::{BackendSpec, PointerConfig};

pub const PROJECT_CONFIG: &str = ".pointer.json";

/// A project's own settings, as they were read.
#[derive(Clone, Debug)]
pub struct ProjectConfig {
    pub path: PathBuf,
    pub config: PointerConfig,
    text: String,
}

impl ProjectConfig {
    /// `None` if the project has none.
    pub fn read(root: &Path) -> Result<Option<Self>> {
        let path = root.join(PROJECT_CONFIG);
        if !path.exists() {
            return Ok(None);
        }
        let path = path.canonicalize().unwrap_or(path);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read Pointer config at {}", path.display()))?;
        let config = PointerConfig::parse(&text, &path)?;
        Ok(Some(Self { path, config, text }))
    }

    /// What following these settings would do, a line for each program and server.
    pub fn effects(&self) -> Vec<String> {
        let mut effects = Vec::new();
        for spec in &self.config.backends {
            let effect = match spec {
                BackendSpec::Command(c) => format!("run {}", shown(&format!("{} {}", c.program, c.args.join(" ")))),
                BackendSpec::CopilotSdk(c) => format!("run {}", shown(&format!("{} {}", c.runtime, c.bridge_script))),
                BackendSpec::Ollama(c) => sends(&c.base_url, None),
                BackendSpec::OpenAiCompat(c) => sends(&c.base_url, c.api_key_env.as_deref()),
                BackendSpec::Gemini(c) => sends(&c.base_url, c.api_key_env.as_deref()),
                BackendSpec::Anthropic(c) => sends(&c.base_url, c.api_key_env.as_deref()),
                BackendSpec::DualStage { .. }
                | BackendSpec::Fallback { .. }
                | BackendSpec::Router { .. }
                | BackendSpec::Mock { .. } => continue,
            };
            if !effects.contains(&effect) {
                effects.push(effect);
            }
        }
        effects
    }

    pub fn is_trusted(&self) -> bool {
        store().is_some_and(|store| self.is_trusted_in(&store))
    }

    pub fn trust(&self) -> Result<()> {
        self.trust_in(&store().context("no home directory to remember this in")?)
    }

    fn is_trusted_in(&self, store: &Path) -> bool {
        remembered(store).get(&self.key()) == Some(&self.text)
    }

    fn trust_in(&self, store: &Path) -> Result<()> {
        let mut trusted = remembered(store);
        trusted.insert(self.key(), self.text.clone());
        if let Some(parent) = store.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        serde_json::to_writer_pretty(options.open(store)?, &trusted)?;
        Ok(())
    }

    fn key(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

fn sends(url: &str, key: Option<&str>) -> String {
    let key = key.map(|key| format!(" with {}", shown(key))).unwrap_or_default();
    format!("send code to {}{key}", shown(url))
}

/// Text from the project, made safe to put in a question: on one line, and not endless.
fn shown(text: &str) -> String {
    const LONGEST: usize = 200;
    let line: String = text.trim().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    match line.char_indices().nth(LONGEST) {
        Some((end, _)) => format!("{}… ({} more characters)", &line[..end], line[end..].chars().count()),
        None => line,
    }
}

fn store() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".config/pointer/trusted.json"))
}

fn remembered(store: &Path) -> BTreeMap<String, String> {
    std::fs::read(store).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_projects_settings_count_only_once_that_very_text_was_agreed_to() {
        let root = std::env::temp_dir().join(format!("pointer-trust-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("home/trusted.json");
        let write = |program: &str| {
            let text = format!(
                r#"{{"active_backend":"x","backends":[
                    {{"type":"command","name":"x","program":"{program}","args":["-c","a\nb"]}},
                    {{"type":"open_ai_compat","name":"y","base_url":"https://example.com/v1","model":"m","api_key_env":"KEY"}}]}}"#
            );
            std::fs::write(root.join(PROJECT_CONFIG), text).unwrap();
            ProjectConfig::read(&root).unwrap().unwrap()
        };

        let first = write("sh");
        assert_eq!(first.effects(), ["run sh -c a b", "send code to https://example.com/v1 with KEY"]);
        assert!(!first.is_trusted_in(&store));
        first.trust_in(&store).unwrap();
        assert!(write("sh").is_trusted_in(&store));
        assert!(!write("bash").is_trusted_in(&store), "it changed after the user agreed");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nothing_is_hidden_when_a_long_command_is_cut_short() {
        let long = shown(&"a".repeat(250));
        assert!(long.ends_with("… (50 more characters)"), "{long}");
    }
}
