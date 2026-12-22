//! Arbitrary External Command Backend.
//!
//! Allows plugging in ANY local model, Python script, MLX server, or proprietary SDK:
//! Pointer spawns `command [args...]`, writes `CompiledPrompt` JSON to stdin, and reads
//! either `{"text": "..."}` JSON or raw completion text from stdout.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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
        self.complete_cancellable(prompt, &AtomicBool::new(false))
    }

    fn complete_cancellable(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
        let started = Instant::now();
        let mut child = Command::new(&self.config.program)
            .args(&self.config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn command backend `{}`", self.config.program))?;

        let input = serde_json::to_vec(prompt)?;
        let mut stdin = child.stdin.take().context("command stdin unavailable")?;
        let stdout = read_in_background(child.stdout.take().context("command stdout unavailable")?);
        let stderr = read_in_background(child.stderr.take().context("command stderr unavailable")?);
        // A program that answers without reading all of its input closes the pipe early.
        let _ = stdin.write_all(&input);
        drop(stdin);

        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if cancel.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow!("prediction cancelled"));
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let (raw, stderr) = (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
        if !status.success() {
            let name = &self.config.name;
            return Err(anyhow!("command backend `{name}` exited with {status}: {}", stderr.trim()));
        }

        let text = match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.get("text").and_then(Value::as_str).is_some() => {
                v["text"].as_str().unwrap_or_default().to_owned()
            }
            _ => raw,
        };
        Ok(BackendCompletion::new(text, &self.config.name, started.elapsed().as_millis() as u64))
    }
}

fn read_in_background(mut pipe: impl Read + Send + 'static) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> CommandBackend {
        CommandBackend::new(CommandBackendConfig {
            name: "sh".into(),
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            prompt_format: PromptFormat::EditSpan,
        })
    }

    #[test]
    fn reads_what_the_program_prints() {
        let prompt = CompiledPrompt::new(PromptFormat::EditSpan, "p", 9);
        assert_eq!(shell(r#"cat > /dev/null; echo '{"text":"hi"}'"#).complete(&prompt).unwrap().text, "hi");
        let error = shell("echo broken >&2; exit 3").complete(&prompt).unwrap_err().to_string();
        assert!(error.contains("broken"), "{error}");
    }

    #[test]
    fn cancelling_ends_the_program() {
        let started = Instant::now();
        let prompt = CompiledPrompt::new(PromptFormat::EditSpan, "p", 9);
        assert!(shell("exec sleep 5").complete_cancellable(&prompt, &AtomicBool::new(true)).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
