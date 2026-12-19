//! GitHub Copilot SDK Backend.
//!
//! Bridges Pointer to `@github/copilot-sdk` (or a custom Copilot CLI / SDK host) over a
//! persistent line-delimited JSON stdio worker (`tools/copilot-bridge/index.mjs` by default).
//!
//! Keeping the bridge process warm avoids Node/Bun cold-start latency on every keystroke and
//! lets the Copilot SDK maintain a live authenticated session.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CopilotSdkConfig {
    pub name: String,
    /// Runtime executable, e.g. `"node"` or `"bun"`.
    #[serde(default = "default_runtime")]
    pub runtime: String,
    /// Path to the bridge script (default: `"tools/copilot-bridge/index.mjs"`).
    #[serde(default = "default_bridge_script")]
    pub bridge_script: String,
    /// Model ID to request through the Copilot SDK (e.g. `"gpt-4.1"`, `"claude-sonnet-4"`).
    #[serde(default = "default_copilot_model")]
    pub model: String,
    #[serde(default = "default_format")]
    pub prompt_format: PromptFormat,
}

fn default_runtime() -> String {
    "node".to_owned()
}

fn default_bridge_script() -> String {
    "tools/copilot-bridge/index.mjs".to_owned()
}

fn default_copilot_model() -> String {
    "gpt-4.1".to_owned()
}

fn default_format() -> PromptFormat {
    PromptFormat::StructuredJson
}

struct BridgeProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for BridgeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct CopilotSdkBackend {
    config: CopilotSdkConfig,
    process: Mutex<Option<BridgeProcess>>,
}

impl CopilotSdkBackend {
    pub fn new(config: CopilotSdkConfig) -> Self {
        Self {
            config,
            process: Mutex::new(None),
        }
    }

    fn ensure_process<'a>(&self, guard: &'a mut Option<BridgeProcess>) -> Result<&'a mut BridgeProcess> {
        let needs_spawn = match guard.as_mut() {
            Some(proc) => proc.child.try_wait()?.is_some(),
            None => true,
        };
        if needs_spawn {
            let mut child = Command::new(&self.config.runtime)
                .arg(&self.config.bridge_script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .with_context(|| {
                    format!(
                        "failed to spawn Copilot SDK bridge: {} {}",
                        self.config.runtime, self.config.bridge_script
                    )
                })?;
            let stdin = child.stdin.take().ok_or_else(|| anyhow!("bridge stdin unavailable"))?;
            let stdout = child.stdout.take().ok_or_else(|| anyhow!("bridge stdout unavailable"))?;
            *guard = Some(BridgeProcess {
                child,
                stdin,
                stdout: BufReader::new(stdout),
            });
        }
        guard.as_mut().ok_or_else(|| anyhow!("bridge process missing"))
    }
}

impl PredictionBackend for CopilotSdkBackend {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.config.prompt_format
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        let started = Instant::now();
        let mut guard = self.process.lock().map_err(|_| anyhow!("bridge mutex poisoned"))?;
        let proc = self.ensure_process(&mut guard)?;

        let req = json!({
            "model": self.config.model,
            "system": prompt.system,
            "prompt": prompt.prompt,
            "max_tokens": prompt.max_tokens,
            "stop": prompt.stop,
        });
        let line = serde_json::to_string(&req)?;
        writeln!(proc.stdin, "{line}").context("failed writing request to Copilot SDK bridge")?;
        proc.stdin.flush()?;

        let mut response_line = String::new();
        let read = proc
            .stdout
            .read_line(&mut response_line)
            .context("failed reading response from Copilot SDK bridge")?;
        if read == 0 {
            *guard = None;
            return Err(anyhow!("Copilot SDK bridge closed stdout unexpectedly"));
        }

        let resp: Value = serde_json::from_str(&response_line)
            .with_context(|| format!("invalid JSON from Copilot SDK bridge: {response_line}"))?;
        if let Some(err) = resp["error"].as_str() {
            return Err(anyhow!("Copilot SDK error: {err}"));
        }
        let text = resp["text"]
            .as_str()
            .ok_or_else(|| anyhow!("missing `text` field in Copilot SDK bridge response"))?
            .to_owned();

        Ok(BackendCompletion {
            text,
            backend_name: self.config.name.clone(),
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }

    fn complete_cancellable(
        &self,
        prompt: &CompiledPrompt,
        cancel: &AtomicBool,
    ) -> Result<BackendCompletion> {
        if cancel.load(Ordering::SeqCst) {
            return Err(anyhow!("prediction cancelled"));
        }
        self.complete(prompt)
    }
}
