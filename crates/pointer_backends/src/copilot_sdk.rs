//! GitHub Copilot SDK Backend.
//!
//! Bridges Pointer to `@github/copilot-sdk` (or a custom Copilot CLI / SDK host) over a
//! persistent line-delimited JSON stdio worker (`tools/copilot-bridge/index.mjs` by default).
//!
//! Keeping the bridge process warm avoids Node/Bun cold-start latency on every keystroke and
//! lets the Copilot SDK maintain a live authenticated session.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::copilot_bridge;
use crate::http::require_chat_format;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CopilotSdkConfig {
    pub name: String,
    /// Runtime executable, e.g. `"node"` or `"bun"`.
    #[serde(default = "default_runtime")]
    pub runtime: String,
    /// Path to the bridge script (default: the one in the repository that `pointerd` was built in).
    #[serde(default = "default_bridge_script")]
    pub bridge_script: String,
    /// Model ID to request through the Copilot SDK (e.g. `"gpt-6-luna"`).
    #[serde(default = "default_copilot_model")]
    pub model: String,
    #[serde(default = "default_format")]
    pub prompt_format: PromptFormat,
    /// A bridge that says nothing for this long is taken to be stuck, and is started again.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_runtime() -> String {
    "node".to_owned()
}

/// Pointer's own bridge. Never one from the folder that happens to be open, since that may be
/// anybody's code.
pub(crate) fn default_bridge_script() -> String {
    const BRIDGE: &str = "tools/copilot-bridge/index.mjs";
    let near_program = std::env::current_exe().ok().and_then(|program| {
        program.ancestors().skip(1).take(4).map(|folder| folder.join(BRIDGE)).find(|path| path.exists())
    });
    let checkout = || Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(BRIDGE)).filter(|path| path.exists());
    let path = near_program
        .or_else(copilot_bridge::installed_script)
        .or_else(checkout)
        .or_else(|| Some(copilot_bridge::folder()?.join("index.mjs")))
        .unwrap_or_default();
    path.to_string_lossy().into_owned()
}

fn default_copilot_model() -> String {
    "gpt-6-luna".to_owned()
}

fn default_format() -> PromptFormat {
    PromptFormat::StructuredJson
}

fn default_timeout_ms() -> u64 {
    30_000
}

type Answer = Result<String, String>;

/// Requests that wait for an answer, oldest first.
type Waiting = Arc<Mutex<Vec<(u64, Sender<Answer>)>>>;

struct BridgeProcess {
    child: Child,
    stdin: ChildStdin,
    waiting: Waiting,
}

impl BridgeProcess {
    fn start(config: &CopilotSdkConfig) -> Result<Self> {
        let mut child = Command::new(&config.runtime)
            .arg(&config.bridge_script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| {
                format!("failed to spawn Copilot SDK bridge: {} {}", config.runtime, config.bridge_script)
            })?;
        let stdin = child.stdin.take().context("bridge stdin unavailable")?;
        let stdout = child.stdout.take().context("bridge stdout unavailable")?;
        let waiting = Waiting::default();
        let deliver_to = Arc::clone(&waiting);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|line| line.ok()) {
                deliver(&line, &deliver_to);
            }
            // The bridge is gone. Dropping the senders wakes everyone who waits.
            if let Ok(mut waiting) = deliver_to.lock() {
                waiting.clear();
            }
        });
        Ok(Self { child, stdin, waiting })
    }

    fn write(&mut self, message: &Value) -> Result<()> {
        writeln!(self.stdin, "{message}").context("failed writing to the Copilot SDK bridge")?;
        self.stdin.flush().context("failed writing to the Copilot SDK bridge")
    }
}

impl Drop for BridgeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn deliver(line: &str, waiting: &Waiting) {
    let answer = match serde_json::from_str::<Value>(line) {
        Ok(message) if message["cancelled"] == true => {
            json!({ "id": message["id"], "error": "cancelled" })
        }
        Ok(message) => message,
        Err(error) => json!({ "error": format!("invalid JSON from Copilot SDK bridge: {error}") }),
    };
    let Ok(mut waiting) = waiting.lock() else { return };
    // A bridge that leaves out the id answers in order.
    let at = match answer["id"].as_u64() {
        Some(id) => waiting.iter().position(|(waiter, _)| *waiter == id),
        None => (!waiting.is_empty()).then_some(0),
    };
    let Some(at) = at else { return };
    let (_, sender) = waiting.remove(at);
    let _ = sender.send(match (answer["text"].as_str(), answer["error"].as_str()) {
        (_, Some(error)) => Err(error.to_owned()),
        (Some(text), _) => Ok(text.to_owned()),
        _ => Err("missing `text` in the bridge's answer".to_owned()),
    });
}

pub struct CopilotSdkBackend {
    config: CopilotSdkConfig,
    process: Mutex<Option<BridgeProcess>>,
    next_id: AtomicU64,
}

impl CopilotSdkBackend {
    pub fn new(config: CopilotSdkConfig) -> Self {
        Self { config, process: Mutex::new(None), next_id: AtomicU64::new(1) }
    }

    /// Run `f` with the running bridge, starting it when needed.
    fn with_bridge<T>(&self, f: impl FnOnce(&mut BridgeProcess) -> Result<T>) -> Result<T> {
        let mut slot = self.process.lock().map_err(|_| anyhow!("bridge mutex poisoned"))?;
        let running = match slot.as_mut() {
            Some(bridge) => bridge.child.try_wait()?.is_none(),
            None => false,
        };
        if !running {
            *slot = Some(BridgeProcess::start(&self.config)?);
        }
        f(slot.as_mut().context("bridge process missing")?)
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
        self.complete_cancellable(prompt, &AtomicBool::new(false))
    }

    fn complete_cancellable(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
        require_chat_format(&self.config.name, prompt)?;
        let started = Instant::now();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let answer = self.with_bridge(|bridge| {
            let (tx, rx) = channel();
            bridge.waiting.lock().map_err(|_| anyhow!("bridge mutex poisoned"))?.push((id, tx));
            bridge.write(&json!({
                "id": id,
                "model": self.config.model,
                "system": prompt.system,
                "prompt": prompt.prompt,
                "max_tokens": prompt.max_tokens,
                "stop": prompt.stop,
                "timeout_ms": self.config.timeout_ms,
            }))?;
            Ok(rx)
        })?;
        loop {
            match answer.recv_timeout(Duration::from_millis(5)) {
                Ok(Ok(text)) => {
                    return Ok(BackendCompletion::new(text, &self.config.name, started.elapsed().as_millis() as u64));
                }
                Ok(Err(error)) => return Err(anyhow!("Copilot SDK error: {error}")),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!("Copilot SDK bridge closed stdout unexpectedly"));
                }
                Err(RecvTimeoutError::Timeout) if cancel.load(Ordering::SeqCst) => {
                    let _ = self.with_bridge(|bridge| bridge.write(&json!({ "cancel": id })));
                    return Err(anyhow!("prediction cancelled"));
                }
                Err(RecvTimeoutError::Timeout) if started.elapsed() > Duration::from_millis(self.config.timeout_ms) => {
                    if let Ok(mut slot) = self.process.lock() {
                        *slot = None;
                    }
                    return Err(anyhow!("the Copilot SDK bridge did not answer within {} s", self.config.timeout_ms / 1000));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}
