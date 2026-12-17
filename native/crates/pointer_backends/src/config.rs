//! Backend Configuration & Registry.
//!
//! Loads user-configured backends from:
//! 1. `$POINTER_CONFIG` (if set)
//! 2. `./.pointer.json` (workspace override)
//! 3. `~/.config/pointer/config.json` (user default)
//! 4. Built-in presets (local Ollama, llama.cpp, OpenAI, Copilot SDK, mock)

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use pointer_core::{PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};

use crate::command::{CommandBackend, CommandBackendConfig};
use crate::copilot_sdk::{CopilotSdkBackend, CopilotSdkConfig};
use crate::mock::MockBackend;
use crate::ollama::{OllamaBackend, OllamaConfig};
use crate::openai_compat::{OpenAiCompatBackend, OpenAiCompatConfig};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackendSpec {
    OpenAiCompat(OpenAiCompatConfig),
    Ollama(OllamaConfig),
    CopilotSdk(CopilotSdkConfig),
    Command(CommandBackendConfig),
    Mock {
        name: String,
        #[serde(default)]
        prompt_format: PromptFormat,
        #[serde(default)]
        default_response: String,
    },
}

impl BackendSpec {
    pub fn name(&self) -> &str {
        match self {
            Self::OpenAiCompat(c) => &c.name,
            Self::Ollama(c) => &c.name,
            Self::CopilotSdk(c) => &c.name,
            Self::Command(c) => &c.name,
            Self::Mock { name, .. } => name,
        }
    }

    pub fn build(&self) -> Arc<dyn PredictionBackend> {
        match self {
            Self::OpenAiCompat(c) => Arc::new(OpenAiCompatBackend::new(c.clone())),
            Self::Ollama(c) => Arc::new(OllamaBackend::new(c.clone())),
            Self::CopilotSdk(c) => Arc::new(CopilotSdkBackend::new(c.clone())),
            Self::Command(c) => Arc::new(CommandBackend::new(c.clone())),
            Self::Mock { name, prompt_format, default_response } => {
                Arc::new(MockBackend::new(name.clone(), *prompt_format, default_response.clone()))
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PointerConfig {
    pub active_backend: String,
    pub backends: Vec<BackendSpec>,
}

impl Default for PointerConfig {
    fn default() -> Self {
        Self {
            active_backend: "ollama-qwen".to_owned(),
            backends: vec![
                BackendSpec::Ollama(OllamaConfig {
                    name: "ollama-qwen".to_owned(),
                    base_url: "http://127.0.0.1:11434".to_owned(),
                    model: "qwen2.5-coder:7b".to_owned(),
                    prompt_format: PromptFormat::EditRegion,
                    keep_alive: "10m".to_owned(),
                    timeout_ms: 15_000,
                }),
                BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                    name: "llamacpp".to_owned(),
                    base_url: "http://127.0.0.1:8080/v1".to_owned(),
                    model: "local-model".to_owned(),
                    api_key_env: None,
                    api_key: None,
                    prompt_format: PromptFormat::EditRegion,
                    speculative_edits: true,
                    timeout_ms: 10_000,
                    temperature: 0.0,
                }),
                BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                    name: "openai".to_owned(),
                    base_url: "https://api.openai.com/v1".to_owned(),
                    model: "gpt-4.1-mini".to_owned(),
                    api_key_env: Some("OPENAI_API_KEY".to_owned()),
                    api_key: None,
                    prompt_format: PromptFormat::StructuredJson,
                    speculative_edits: true,
                    timeout_ms: 12_000,
                    temperature: 0.0,
                }),
                BackendSpec::CopilotSdk(CopilotSdkConfig {
                    name: "copilot-sdk".to_owned(),
                    runtime: "node".to_owned(),
                    bridge_script: "tools/copilot-bridge/index.mjs".to_owned(),
                    model: "gpt-4.1".to_owned(),
                    prompt_format: PromptFormat::StructuredJson,
                }),
                BackendSpec::Mock {
                    name: "mock".to_owned(),
                    prompt_format: PromptFormat::StructuredJson,
                    default_response: r#"{"action":"keep"}"#.to_owned(),
                },
            ],
        }
    }
}

impl PointerConfig {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read Pointer config at {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in Pointer config at {}", path.display()))
    }

    pub fn load_default(workspace_root: Option<&Path>) -> Self {
        if let Ok(env_path) = std::env::var("POINTER_CONFIG")
            && let Ok(cfg) = Self::load_from_path(Path::new(&env_path))
        {
            return cfg;
        }
        if let Some(root) = workspace_root {
            let local = root.join(".pointer.json");
            if local.exists()
                && let Ok(cfg) = Self::load_from_path(&local)
            {
                return cfg;
            }
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let user_cfg = home.join(".config").join("pointer").join("config.json");
            if user_cfg.exists()
                && let Ok(cfg) = Self::load_from_path(&user_cfg)
            {
                return cfg;
            }
        }
        Self::default()
    }
}

/// Runtime registry of instantiated backends supporting instant hot-swapping.
pub struct BackendRegistry {
    backends: BTreeMap<String, Arc<dyn PredictionBackend>>,
    active: String,
}

impl BackendRegistry {
    pub fn from_config(config: &PointerConfig) -> Result<Self> {
        let mut backends = BTreeMap::new();
        for spec in &config.backends {
            backends.insert(spec.name().to_owned(), spec.build());
        }
        if !backends.contains_key(&config.active_backend) {
            return Err(anyhow!(
                "active_backend `{}` not found in configured backends",
                config.active_backend
            ));
        }
        Ok(Self {
            backends,
            active: config.active_backend.clone(),
        })
    }

    pub fn active(&self) -> Arc<dyn PredictionBackend> {
        self.backends
            .get(&self.active)
            .expect("active backend always present")
            .clone()
    }

    pub fn active_name(&self) -> &str {
        &self.active
    }

    pub fn list(&self) -> Vec<String> {
        self.backends.keys().cloned().collect()
    }

    pub fn switch(&mut self, name: &str) -> Result<Arc<dyn PredictionBackend>> {
        let backend = self
            .backends
            .get(name)
            .ok_or_else(|| anyhow!("unknown backend `{name}` (available: {:?})", self.list()))?
            .clone();
        self.active = name.to_owned();
        Ok(backend)
    }

    pub fn register(&mut self, backend: Arc<dyn PredictionBackend>) {
        self.backends.insert(backend.name().to_owned(), backend);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_builds_registry_and_switches_backends() {
        let cfg = PointerConfig::default();
        let mut reg = BackendRegistry::from_config(&cfg).unwrap();
        assert_eq!(reg.active_name(), "ollama-qwen");
        assert!(reg.list().contains(&"copilot-sdk".to_owned()));
        assert!(reg.list().contains(&"openai".to_owned()));
        assert!(reg.list().contains(&"llamacpp".to_owned()));

        let copilot = reg.switch("copilot-sdk").unwrap();
        assert_eq!(copilot.name(), "copilot-sdk");
        assert_eq!(reg.active_name(), "copilot-sdk");
    }
}
