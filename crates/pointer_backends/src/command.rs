//! Arbitrary External Command Backend.
//!
//! Allows plugging in ANY local model, Python script, MLX server, or proprietary SDK:
//! Pointer spawns `command [args...]`, writes `CompiledPrompt` JSON to stdin, and reads
//! either `{"text": "..."}` JSON or raw completion text from stdout.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandBackendConfig {
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub prompt_format: PromptFormat,
}

pub struct CommandBackend {
    config: CommandBackendConfig,
}

impl CommandBackend {
    pub fn new(config: CommandBackendConfig) -> Self {
        Self { config }
    }
}

impl PredictionBackend for CommandBackend {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.config.prompt_format
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        let started = Instant::now();
        let mut child = Command::new(&self.config.program)
            .args(&self.config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn command backend `{}`", self.config.program))?;

        if let Some(mut stdin) = child.stdin.take() {
            let input = serde_json::to_vec(prompt)?;
            stdin.write_all(&input)?;
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "command backend `{}` exited with {}: {}",
                self.config.name,
                output.status,
                stderr.trim()
            ));
        }

        let raw = String::from_utf8_lossy(&output.stdout).into_owned();
        let text = match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.get("text").and_then(Value::as_str).is_some() => {
                v["text"].as_str().unwrap_or_default().to_owned()
            }
            _ => raw,
        };

        Ok(BackendCompletion {
            text,
            backend_name: self.config.name.clone(),
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}
