//! `pointer_backends`: Pluggable LLM, local model, and Copilot SDK backends for Pointer.

pub mod command;
pub mod config;
pub mod copilot_sdk;
pub mod mock;
pub mod ollama;
pub mod openai_compat;

pub use command::{CommandBackend, CommandBackendConfig};
pub use config::{BackendRegistry, BackendSpec, PointerConfig};
pub use copilot_sdk::{CopilotSdkBackend, CopilotSdkConfig};
pub use mock::MockBackend;
pub use ollama::{OllamaBackend, OllamaConfig};
pub use openai_compat::{OpenAiCompatBackend, OpenAiCompatConfig};
