//! `pointer_backends`: Pluggable LLM, local model, Gemini, Claude, OpenAI, and Copilot SDK backends for Pointer.

pub mod anthropic;
pub mod command;
pub mod config;
pub mod copilot_sdk;
pub mod dual_stage;
pub mod gemini;
mod http;
pub mod mock;
pub mod models;
pub mod ollama;
pub mod openai_compat;
pub mod resilient;
pub mod trust;

pub use anthropic::{AnthropicBackend, AnthropicConfig};
pub use command::{CommandBackend, CommandBackendConfig};
pub use config::{BackendRegistry, BackendSpec, PointerConfig, retirement_notice, user_folder};
pub use copilot_sdk::{CopilotSdkBackend, CopilotSdkConfig};
pub use dual_stage::DualStageBackend;
pub use gemini::{GeminiBackend, GeminiConfig};
pub use mock::MockBackend;
pub use models::{OfferedModel, Provider};
pub use ollama::{OllamaBackend, OllamaConfig};
pub use openai_compat::{OpenAiCompatBackend, OpenAiCompatConfig};
pub use resilient::{FallbackBackend, RouterBackend};
pub use trust::ProjectConfig;
