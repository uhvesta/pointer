//! Backend Configuration & Registry.
//!
//! Loads user-configured backends from:
//! 1. `$POINTER_CONFIG` (if set)
//! 2. `./.pointer.json` (workspace override, once the user has agreed to it, see `trust`)
//! 3. `~/.config/pointer/config.json` (user default)
//! 4. Built-in presets (Zeta, Ollama, llama.cpp, Claude, OpenAI, Gemini, Copilot SDK, mock)

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use pointer_core::{PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};

use crate::anthropic::{AnthropicBackend, AnthropicConfig};
use crate::command::{CommandBackend, CommandBackendConfig};
use crate::copilot_sdk::{CopilotSdkBackend, CopilotSdkConfig, default_bridge_script};
use crate::dual_stage::DualStageBackend;
use crate::gemini::{GeminiBackend, GeminiConfig};
use crate::mock::MockBackend;
use crate::ollama::{OllamaBackend, OllamaConfig};
use crate::openai_compat::{OpenAiCompatBackend, OpenAiCompatConfig};
use crate::resilient::{FallbackBackend, RouterBackend};
use crate::trust::ProjectConfig;

fn default_failure_threshold() -> u32 {
    3
}

fn default_cooldown_secs() -> u64 {
    30
}

fn default_complexity_chars() -> usize {
    4_000
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackendSpec {
    OpenAiCompat(OpenAiCompatConfig),
    Ollama(OllamaConfig),
    Gemini(GeminiConfig),
    Anthropic(AnthropicConfig),
    CopilotSdk(CopilotSdkConfig),
    Command(CommandBackendConfig),
    /// Decoupled Location + Edit pipeline referencing two other configured backends by name.
    DualStage {
        name: String,
        localizer: String,
        editor: String,
    },
    /// Priority-ordered fallback chain with per-backend circuit breakers.
    Fallback {
        name: String,
        backends: Vec<String>,
        #[serde(default = "default_failure_threshold")]
        failure_threshold: u32,
        #[serde(default = "default_cooldown_secs")]
        cooldown_secs: u64,
    },
    /// Complexity-aware router dispatching fast inline edits vs deep cross-file/diagnostic refactors.
    Router {
        name: String,
        fast: String,
        deep: String,
        #[serde(default = "default_complexity_chars")]
        complexity_chars: usize,
    },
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
            Self::Gemini(c) => &c.name,
            Self::Anthropic(c) => &c.name,
            Self::CopilotSdk(c) => &c.name,
            Self::Command(c) => &c.name,
            Self::DualStage { name, .. } => name,
            Self::Fallback { name, .. } => name,
            Self::Router { name, .. } => name,
            Self::Mock { name, .. } => name,
        }
    }

    pub fn build_leaf(&self) -> Option<Arc<dyn PredictionBackend>> {
        match self {
            Self::OpenAiCompat(c) => Some(Arc::new(OpenAiCompatBackend::new(c.clone()))),
            Self::Ollama(c) => Some(Arc::new(OllamaBackend::new(c.clone()))),
            Self::Gemini(c) => Some(Arc::new(GeminiBackend::new(c.clone()))),
            Self::Anthropic(c) => Some(Arc::new(AnthropicBackend::new(c.clone()))),
            Self::CopilotSdk(c) => Some(Arc::new(CopilotSdkBackend::new(c.clone()))),
            Self::Command(c) => Some(Arc::new(CommandBackend::new(c.clone()))),
            Self::Mock { name, prompt_format, default_response } => Some(Arc::new(MockBackend::new(
                name.clone(),
                *prompt_format,
                default_response.clone(),
            ))),
            Self::DualStage { .. } | Self::Fallback { .. } | Self::Router { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PointerConfig {
    pub active_backend: String,
    /// The model to talk the goal through with. By default the one that writes the suggestions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_backend: Option<String>,
    pub backends: Vec<BackendSpec>,
}

fn claude(model: &str) -> AnthropicConfig {
    AnthropicConfig {
        name: model.to_owned(),
        base_url: "https://api.anthropic.com/v1".to_owned(),
        model: model.to_owned(),
        api_key_env: Some("ANTHROPIC_API_KEY".to_owned()),
        api_key: None,
        prompt_format: PromptFormat::EditSpan,
        prompt_caching: true,
        temperature: 0.0,
        effort: None,
        timeout_ms: 12_000,
    }
}

/// What to know about a model that its provider has withdrawn or is about to.
pub fn retirement_notice(model: &str) -> Option<&'static str> {
    let id = model.rsplit('/').next().unwrap_or(model);
    [
        ("claude-sonnet-4-20250514", "retired on June 15, 2026; use claude-haiku-5-5"),
        ("gpt-4.1", "shuts down on January 14, 2027; use gpt-6-luna"),
        ("mercury", "its API stops after December 28, 2026"),
        ("codestral", "retires on December 31, 2026"),
    ]
    .into_iter()
    .find(|(prefix, _)| id.starts_with(prefix))
    .map(|(_, notice)| notice)
}

impl Default for PointerConfig {
    fn default() -> Self {
        Self {
            active_backend: "ollama-qwen".to_owned(),
            chat_backend: None,
            backends: vec![
                // Zed's open model for exactly this job. `vllm serve zed-industries/zeta-2.1`.
                BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                    name: "zeta".to_owned(),
                    base_url: "http://127.0.0.1:8000/v1".to_owned(),
                    model: "zed-industries/zeta-2.1".to_owned(),
                    api_key_env: None,
                    api_key: None,
                    prompt_format: PromptFormat::Zeta2_1,
                    speculative_edits: false,
                    streaming: true,
                    timeout_ms: 5_000,
                    temperature: 0.0,
                    reasoning_effort: None,
                    prompt_cache_key: None,
                    fim_template: None,
                }),
                BackendSpec::Ollama(OllamaConfig {
                    name: "ollama-qwen".to_owned(),
                    base_url: "http://127.0.0.1:11434".to_owned(),
                    model: "qwen2.5-coder:7b".to_owned(),
                    prompt_format: PromptFormat::Fim,
                    keep_alive: "10m".to_owned(),
                    timeout_ms: 15_000,
                    num_ctx: 8_192,
                }),
                BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                    name: "llamacpp".to_owned(),
                    base_url: "http://127.0.0.1:8080/v1".to_owned(),
                    model: "local-model".to_owned(),
                    api_key_env: None,
                    api_key: None,
                    prompt_format: PromptFormat::EditSpan,
                    speculative_edits: true,
                    streaming: true,
                    timeout_ms: 10_000,
                    temperature: 0.0,
                    reasoning_effort: None,
                    prompt_cache_key: Some("pointer-local".to_owned()),
                    fim_template: None,
                }),
                BackendSpec::Anthropic(AnthropicConfig {
                    name: "claude-haiku".to_owned(),
                    ..claude("claude-haiku-5-5")
                }),
                BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                    name: "openai".to_owned(),
                    base_url: "https://api.openai.com/v1".to_owned(),
                    model: "gpt-6-luna".to_owned(),
                    api_key_env: Some("OPENAI_API_KEY".to_owned()),
                    api_key: None,
                    prompt_format: PromptFormat::EditSpan,
                    speculative_edits: false,
                    streaming: true,
                    timeout_ms: 12_000,
                    temperature: 0.0,
                    reasoning_effort: Some("none".to_owned()),
                    prompt_cache_key: Some("pointer-openai".to_owned()),
                    fim_template: None,
                }),
                BackendSpec::Gemini(GeminiConfig {
                    name: "gemini-flash".to_owned(),
                    base_url: "https://generativelanguage.googleapis.com/v1beta".to_owned(),
                    model: "gemini-3.5-flash-lite".to_owned(),
                    api_key_env: Some("GEMINI_API_KEY".to_owned()),
                    api_key: None,
                    prompt_format: PromptFormat::EditSpan,
                    thinking_budget: 0,
                    thinking_level: None,
                    cached_content: None,
                    temperature: 0.0,
                    timeout_ms: 12_000,
                }),
                BackendSpec::Anthropic(AnthropicConfig {
                    name: "claude-sonnet".to_owned(),
                    ..claude("claude-sonnet-5-6")
                }),
                BackendSpec::CopilotSdk(CopilotSdkConfig {
                    name: "copilot-sdk".to_owned(),
                    runtime: "node".to_owned(),
                    bridge_script: default_bridge_script(),
                    model: "gpt-6-luna".to_owned(),
                    prompt_format: PromptFormat::EditSpan,
                    timeout_ms: 30_000,
                    reasoning_effort: None,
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

/// Where pointer keeps what belongs to the user and not to a project, on every system:
/// `~/.config/pointer`.
pub fn user_folder() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".config/pointer"))
}

/// A person who asked a question waits longer than one who types.
const CHAT_TIMEOUT_MS: u64 = 120_000;

impl PointerConfig {
    /// The model called `name` to hold a conversation with. One that passes requests on answers with
    /// its best model that can. `None` for a model that only completes code.
    pub fn chat_backend(&self, name: &str) -> Option<Arc<dyn PredictionBackend>> {
        // A config can't make this go round in circles for long.
        self.find_chat(name, 4)
    }

    /// Whether the backend called `name` can hold a conversation.
    pub fn can_chat(&self, name: &str) -> bool {
        self.chat_backend(name).is_some()
    }

    fn find_chat(&self, name: &str, depth: usize) -> Option<Arc<dyn PredictionBackend>> {
        let depth = depth.checked_sub(1)?;
        let mut spec = self.spec(name)?;
        let only_completes = |format: PromptFormat| matches!(format, PromptFormat::Zeta2_1 | PromptFormat::Fim);
        let timeout = match &mut spec {
            BackendSpec::Router { fast, deep, .. } => {
                return self.find_chat(deep, depth).or_else(|| self.find_chat(fast, depth));
            }
            BackendSpec::DualStage { editor, localizer, .. } => {
                return self.find_chat(editor, depth).or_else(|| self.find_chat(localizer, depth));
            }
            BackendSpec::Fallback { backends, .. } => {
                return backends.iter().find_map(|name| self.find_chat(name, depth));
            }
            BackendSpec::OpenAiCompat(c) if only_completes(c.prompt_format) => return None,
            // Models for code that are served there chat as well, whatever they are asked for here.
            BackendSpec::Ollama(c) if c.prompt_format == PromptFormat::Zeta2_1 => return None,
            BackendSpec::OpenAiCompat(c) => &mut c.timeout_ms,
            BackendSpec::Ollama(c) => &mut c.timeout_ms,
            BackendSpec::Gemini(c) => &mut c.timeout_ms,
            BackendSpec::Anthropic(c) => &mut c.timeout_ms,
            BackendSpec::CopilotSdk(c) => {
                c.reasoning_effort.get_or_insert_with(|| "default".to_owned());
                &mut c.timeout_ms
            }
            BackendSpec::Command(_) | BackendSpec::Mock { .. } => return spec.build_leaf(),
        };
        *timeout = (*timeout).max(CHAT_TIMEOUT_MS);
        spec.build_leaf()
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read Pointer config at {}", path.display()))?;
        Self::parse(&raw, path)
    }

    /// `path` is where `text` came from.
    pub(crate) fn parse(text: &str, path: &Path) -> Result<Self> {
        serde_json::from_str(text)
            .with_context(|| format!("invalid JSON in Pointer config at {}", path.display()))
    }

    fn load_trusted(root: &Path) -> Result<Option<Self>> {
        match ProjectConfig::read(root)? {
            Some(project) if !project.is_trusted() => Err(anyhow!(
                "left out {}, because you have not agreed to it. It would:\n  {}\nTo use it, run `pointerd --trust` there.",
                project.path.display(),
                project.effects().join("\n  ")
            )),
            project => Ok(project.map(|project| project.config)),
        }
    }

    pub fn load_default(workspace_root: Option<&Path>) -> Self {
        let from_env = std::env::var_os("POINTER_CONFIG").map(PathBuf::from);
        let for_user = user_folder()
            .map(|folder| folder.join("config.json"))
            .filter(|path| path.exists());
        let candidates = [
            from_env.map(|path| Self::load_from_path(&path)),
            workspace_root.and_then(|root| Self::load_trusted(root).transpose()),
            for_user.map(|path| Self::load_from_path(&path)),
        ];
        for candidate in candidates.into_iter().flatten() {
            match candidate {
                Ok(config) => return config,
                // Going on with another config in silence would look like this one being ignored.
                Err(error) => eprintln!("pointer: {error:#}"),
            }
        }
        Self::default()
    }
}

/// Runtime registry of instantiated backends supporting instant hot-swapping.
pub struct BackendRegistry {
    config: PointerConfig,
    backends: BTreeMap<String, Arc<dyn PredictionBackend>>,
    active: String,
}

impl BackendRegistry {
    pub fn from_config(config: &PointerConfig) -> Result<Self> {
        let mut backends = BTreeMap::new();
        // Pass 1: leaf backends.
        for spec in &config.backends {
            if let Some(b) = spec.build_leaf() {
                backends.insert(spec.name().to_owned(), b);
            }
        }
        // Any model of a provider can be named without a backend of its own.
        let members = config.backends.iter().flat_map(|spec| match spec {
            BackendSpec::DualStage { localizer, editor, .. } => vec![localizer, editor],
            BackendSpec::Fallback { backends, .. } => backends.iter().collect(),
            BackendSpec::Router { fast, deep, .. } => vec![fast, deep],
            _ => Vec::new(),
        });
        for name in members.chain([&config.active_backend]) {
            let leaf = || config.spec(name).and_then(|spec| spec.build_leaf());
            if !backends.contains_key(name) && let Some(leaf) = leaf() {
                backends.insert(name.clone(), leaf);
            }
        }
        // Pass 2: composite DualStage, Fallback, and Router backends.
        for spec in &config.backends {
            match spec {
                BackendSpec::DualStage { name, localizer, editor } => {
                    let loc = backends
                        .get(localizer)
                        .ok_or_else(|| anyhow!("DualStage `{name}` references unknown localizer `{localizer}`"))?
                        .clone();
                    let ed = backends
                        .get(editor)
                        .ok_or_else(|| anyhow!("DualStage `{name}` references unknown editor `{editor}`"))?
                        .clone();
                    backends.insert(name.clone(), Arc::new(DualStageBackend::new(name.clone(), loc, ed)));
                }
                BackendSpec::Fallback {
                    name,
                    backends: members,
                    failure_threshold,
                    cooldown_secs,
                } => {
                    let mut list = Vec::with_capacity(members.len());
                    for member in members {
                        let b = backends
                            .get(member)
                            .ok_or_else(|| anyhow!("Fallback `{name}` references unknown backend `{member}`"))?
                            .clone();
                        list.push(b);
                    }
                    backends.insert(
                        name.clone(),
                        Arc::new(FallbackBackend::new(
                            name.clone(),
                            list,
                            *failure_threshold,
                            Duration::from_secs(*cooldown_secs),
                        )),
                    );
                }
                BackendSpec::Router {
                    name,
                    fast,
                    deep,
                    complexity_chars,
                } => {
                    let fast_b = backends
                        .get(fast)
                        .ok_or_else(|| anyhow!("Router `{name}` references unknown fast backend `{fast}`"))?
                        .clone();
                    let deep_b = backends
                        .get(deep)
                        .ok_or_else(|| anyhow!("Router `{name}` references unknown deep backend `{deep}`"))?
                        .clone();
                    backends.insert(
                        name.clone(),
                        Arc::new(RouterBackend::new(name.clone(), fast_b, deep_b, *complexity_chars)),
                    );
                }
                _ => {}
            }
        }
        if !backends.contains_key(&config.active_backend) {
            return Err(anyhow!(
                "active_backend `{}` not found in configured backends",
                config.active_backend
            ));
        }
        Ok(Self {
            config: config.clone(),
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

    /// Use the backend called `name`: one from the config, or any model of a provider, such as
    /// `copilot/gpt-6-luna`.
    pub fn switch(&mut self, name: &str) -> Result<Arc<dyn PredictionBackend>> {
        if !self.backends.contains_key(name)
            && let Some(leaf) = self.config.spec(name).and_then(|spec| spec.build_leaf())
        {
            self.register(leaf);
        }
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
        assert!(reg.list().contains(&"gemini-flash".to_owned()));
        assert!(reg.list().contains(&"claude-sonnet".to_owned()));
        assert!(reg.list().contains(&"openai".to_owned()));
        assert!(reg.list().contains(&"llamacpp".to_owned()));

        let copilot = reg.switch("copilot-sdk").unwrap();
        assert_eq!(copilot.name(), "copilot-sdk");
        assert_eq!(reg.active_name(), "copilot-sdk");
    }

    #[test]
    fn models_that_only_complete_code_are_not_talked_to() {
        let mut config = PointerConfig::default();
        config.backends.push(BackendSpec::Router {
            name: "auto".into(),
            fast: "claude-haiku".into(),
            deep: "zeta".into(),
            complexity_chars: 1,
        });
        config.backends.push(BackendSpec::Fallback {
            name: "round".into(),
            backends: vec!["round".into()],
            failure_threshold: 1,
            cooldown_secs: 1,
        });
        let chat = |name: &str| config.chat_backend(name).map(|backend| backend.name().to_owned());
        assert_eq!(chat("claude-sonnet").as_deref(), Some("claude-sonnet"));
        assert_eq!(chat("ollama-qwen").as_deref(), Some("ollama-qwen"));
        assert_eq!(chat("auto").as_deref(), Some("claude-haiku"));
        assert_eq!((chat("zeta"), chat("round"), chat("nobody")), (None, None, None));
    }

    #[test]
    fn the_defaults_name_no_withdrawn_model_but_say_so_for_old_configs() {
        for spec in PointerConfig::default().backends {
            let model = match &spec {
                BackendSpec::OpenAiCompat(c) => &c.model,
                BackendSpec::Anthropic(c) => &c.model,
                BackendSpec::Gemini(c) => &c.model,
                _ => continue,
            };
            assert_eq!(retirement_notice(model), None, "{model}");
        }
        assert!(retirement_notice("claude-sonnet-4-20250514").is_some());
        assert!(retirement_notice("mistralai/codestral-latest").is_some());
    }

    #[test]
    fn a_config_written_for_the_first_version_still_loads() {
        let old = r#"{ "active_backend": "a", "backends": [
            { "type": "open_ai_compat", "name": "a", "base_url": "http://h/v1", "model": "m",
              "prompt_format": "edit_region", "reasoning_effort": "minimal", "temperature": 0.0 },
            { "type": "anthropic", "name": "b", "model": "claude-sonnet-4-20250514", "temperature": 0.0 },
            { "type": "gemini", "name": "c", "thinking_budget": 0 },
            { "type": "ollama", "name": "d", "model": "m" }] }"#;
        let config: PointerConfig = serde_json::from_str(old).unwrap();
        assert!(BackendRegistry::from_config(&config).is_ok());
    }

    #[test]
    fn the_example_config_loads() {
        let config: PointerConfig = serde_json::from_str(include_str!("../../../pointer.example.json")).unwrap();
        assert!(BackendRegistry::from_config(&config).is_ok());
    }
}
