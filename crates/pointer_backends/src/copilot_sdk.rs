//! GitHub Copilot SDK Backend.
//!
//! Bridges Pointer to `@github/copilot-sdk` (or a custom Copilot CLI / SDK host) over a
//! persistent line-delimited JSON stdio worker (`tools/copilot-bridge/index.mjs` by default).
//!
//! Keeping the bridge process warm avoids Node/Bun cold-start latency on every keystroke and
//! lets the Copilot SDK maintain a live authenticated session.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    /// One that the model supports, or `"default"` for its own. By default the lowest it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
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
    let path = near_program.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(BRIDGE));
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

type Answer = Result<Value, String>;

/// Requests that wait for an answer, oldest first.
type Waiting = Arc<Mutex<Vec<(u64, Sender<Answer>)>>>;

struct BridgeProcess {
    child: Child,
    stdin: ChildStdin,
    waiting: Waiting,
    last_heard: Arc<Mutex<Instant>>,
}

impl BridgeProcess {
    fn start(runtime: &str, script: &str) -> Result<Self> {
        let mut child = Command::new(runtime)
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to spawn Copilot SDK bridge: {runtime} {script}"))?;
        let stdin = child.stdin.take().context("bridge stdin unavailable")?;
        let stdout = child.stdout.take().context("bridge stdout unavailable")?;
        let waiting = Waiting::default();
        let deliver_to = Arc::clone(&waiting);
        let last_heard = Arc::new(Mutex::new(Instant::now()));
        let heard = Arc::clone(&last_heard);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|line| line.ok()) {
                if let Ok(mut heard) = heard.lock() {
                    *heard = Instant::now();
                }
                deliver(&line, &deliver_to);
            }
            // The bridge is gone. Dropping the senders wakes everyone who waits.
            if let Ok(mut waiting) = deliver_to.lock() {
                waiting.clear();
            }
        });
        Ok(Self { child, stdin, waiting, last_heard })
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
    let _ = sender.send(match answer["error"].as_str() {
        Some(error) => Err(error.to_owned()),
        None => Ok(answer),
    });
}

/// A running bridge answers for every model, so all backends with the same script share one. It ends
/// with the last of them.
struct Bridge {
    runtime: String,
    script: String,
    process: Mutex<Option<BridgeProcess>>,
    next_id: AtomicU64,
}

/// By runtime and script.
type Bridges = HashMap<(String, String), Weak<Bridge>>;

static BRIDGES: LazyLock<Mutex<Bridges>> = LazyLock::new(Mutex::default);

impl Bridge {
    fn shared(config: &CopilotSdkConfig) -> Arc<Self> {
        let (runtime, script) = (config.runtime.clone(), config.bridge_script.clone());
        let mut bridges = BRIDGES.lock().unwrap_or_else(|broken| broken.into_inner());
        let slot = bridges.entry((runtime.clone(), script.clone())).or_default();
        slot.upgrade().unwrap_or_else(|| {
            let bridge = Arc::new(Self { runtime, script, process: Mutex::new(None), next_id: AtomicU64::new(1) });
            *slot = Arc::downgrade(&bridge);
            bridge
        })
    }

    /// Run `f` with the running bridge, starting it when needed.
    fn with_process<T>(&self, f: impl FnOnce(&mut BridgeProcess) -> Result<T>) -> Result<T> {
        let mut slot = self.process.lock().map_err(|_| anyhow!("bridge mutex poisoned"))?;
        let running = match slot.as_mut() {
            Some(bridge) => bridge.child.try_wait()?.is_none(),
            None => false,
        };
        if !running {
            *slot = Some(BridgeProcess::start(&self.runtime, &self.script)?);
        }
        f(slot.as_mut().context("bridge process missing")?)
    }

    fn ask(&self, mut request: Value, timeout: Duration, cancel: &AtomicBool) -> Result<Value> {
        let started = Instant::now();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        request["id"] = json!(id);
        let answer = self.with_process(|process| {
            let (tx, rx) = channel();
            process.waiting.lock().map_err(|_| anyhow!("bridge mutex poisoned"))?.push((id, tx));
            process.write(&request)?;
            Ok(rx)
        })?;
        loop {
            match answer.recv_timeout(Duration::from_millis(5)) {
                Ok(Ok(answer)) => return Ok(answer),
                Ok(Err(error)) => return Err(anyhow!("Copilot SDK error: {error}")),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!("Copilot SDK bridge closed stdout unexpectedly"));
                }
                Err(RecvTimeoutError::Timeout) if cancel.load(Ordering::SeqCst) => {
                    let _ = self.with_process(|process| process.write(&json!({ "cancel": id })));
                    return Err(anyhow!("prediction cancelled"));
                }
                Err(RecvTimeoutError::Timeout) if started.elapsed() > timeout => {
                    self.give_up(id, started);
                    return Err(anyhow!("the Copilot SDK bridge did not answer within {} s", timeout.as_secs()));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Stop waiting for `id`. A bridge that has said nothing to anyone since is taken to be stuck, and
    /// is started again once nobody else waits for it.
    fn give_up(&self, id: u64, since: Instant) {
        let Ok(mut slot) = self.process.lock() else { return };
        let Some(process) = slot.as_mut() else { return };
        let is_alone = process.waiting.lock().is_ok_and(|mut waiting| {
            waiting.retain(|(waiter, _)| *waiter != id);
            waiting.is_empty()
        });
        let is_silent = process.last_heard.lock().is_ok_and(|heard| *heard < since);
        if is_alone && is_silent {
            *slot = None;
        } else {
            let _ = process.write(&json!({ "cancel": id }));
        }
    }
}

/// The models that the user's Copilot plan has, as the SDK describes them.
pub(crate) fn list_models(config: &CopilotSdkConfig) -> Result<Value> {
    let folder = Path::new(&config.bridge_script).parent().filter(|folder| folder.join("package.json").exists());
    if let Some(folder) = folder.filter(|folder| !folder.join("node_modules").exists()) {
        return Err(anyhow!("the Copilot SDK is not installed: run `npm install` in {}", folder.display()));
    }
    if !Path::new(&config.bridge_script).exists() {
        return Err(anyhow!("the Copilot SDK is not installed: {} is missing", config.bridge_script));
    }
    // The first request starts Copilot, which takes a few seconds.
    let timeout = Duration::from_millis(config.timeout_ms);
    let answer = Bridge::shared(config).ask(json!({ "list": "models" }), timeout, &AtomicBool::new(false))?;
    Ok(answer["models"].clone())
}

pub struct CopilotSdkBackend {
    config: CopilotSdkConfig,
    bridge: Arc<Bridge>,
}

impl CopilotSdkBackend {
    pub fn new(config: CopilotSdkConfig) -> Self {
        Self { bridge: Bridge::shared(&config), config }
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
        let request = json!({
            "model": self.config.model,
            "effort": self.config.reasoning_effort,
            "system": prompt.system,
            "prompt": prompt.prompt,
            "max_tokens": prompt.max_tokens,
            "stop": prompt.stop,
            "timeout_ms": self.config.timeout_ms,
        });
        let answer = self.bridge.ask(request, Duration::from_millis(self.config.timeout_ms), cancel)?;
        let text = answer["text"].as_str().context("missing `text` in the bridge's answer")?;
        Ok(BackendCompletion::new(text, &self.config.name, started.elapsed().as_millis() as u64))
    }
}
