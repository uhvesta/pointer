//! JSON-RPC 2.0 protocol handler and connection loop for `pointerd`.
//!
//! Supports both LSP-style `Content-Length` framing and newline-delimited JSON-RPC. Model calls run
//! without holding the `DaemonState` mutex (see `dispatch`), so `didChange`, `didMoveCursor`,
//! `status`, `partialAccept`, `feedback`, and predictions the cache can answer never wait for one.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pointer_backends::{BackendRegistry, PointerConfig, ProjectConfig};
use pointer_core::{
    Diagnostic, EngineConfig, FeedbackOutcome, Head, PartialAcceptGranularity, PointerEngine, Position, Prediction,
    PredictionBackend, SECRET_FILES, TriggerKind, TuningPatch, read_declaring_file, read_notes,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::chat::{Chat, read_answer};
use crate::dispatch::{Dispatcher, Event, Request};
use crate::doctor::{explain, run_doctor, test_backend};
use crate::goals::Goals;
use crate::watch::{Watch, watch};

/// A small project is ready for the first suggestion if we wait for it. A large one is read while
/// the user gets going.
const WAIT_FOR_PROJECT: Duration = Duration::from_millis(400);

#[derive(Debug, Deserialize)]
pub struct RpcRequest {
    #[serde(default)]
    pub jsonrpc: Option<String>,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct RpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    /// `{ "problem": "..." }`: the same for a person to read, when a model is what failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }

    /// A model could not be used.
    pub fn model_error(id: Value, error: &anyhow::Error) -> Self {
        let message = format!("{error:#}");
        let data = Some(json!({ "problem": explain(&message) }));
        Self { jsonrpc: "2.0", id, result: None, error: Some(RpcError { code: -32000, message, data }) }
    }
}

/// Shared daemon state (allows multiple Unix socket connections to share one warm workspace).
pub struct DaemonState {
    pub config: PointerConfig,
    pub engine: PointerEngine,
    pub registry: BackendRegistry,
    pub calibrator_path: Option<PathBuf>,
    pub feedback_since_save: usize,
    /// The user named a config themselves, so a project's own has no say.
    pub has_chosen_config: bool,
    /// The user's own config, while a project's is in use.
    set_aside: Option<PointerConfig>,
    /// The open project's own settings, while the user has not agreed to them.
    pub untrusted: Option<ProjectConfig>,
    watch: Option<Watch>,
    /// The project's folder, and patterns for the files in it to leave alone.
    root: Option<PathBuf>,
    ignored: Vec<String>,
    /// What the user said they are working on in this project.
    goals: Option<Goals>,
    /// How they came to it.
    chat: Chat,
    /// The talks about other projects, to go on with when they turn back to one.
    other_chats: HashMap<PathBuf, Chat>,
    pub shutdown: bool,
}

impl DaemonState {
    pub fn from_config(config: &PointerConfig) -> Result<Self> {
        let registry = BackendRegistry::from_config(config)?;
        let engine = PointerEngine::new(registry.active(), EngineConfig::default());
        Ok(Self {
            config: config.clone(),
            engine,
            registry,
            calibrator_path: None,
            feedback_since_save: 0,
            has_chosen_config: false,
            set_aside: None,
            untrusted: None,
            watch: None,
            root: None,
            ignored: SECRET_FILES.map(str::to_owned).into(),
            goals: None,
            chat: Chat::default(),
            other_chats: HashMap::new(),
            shutdown: false,
        })
    }

    fn use_config(&mut self, config: PointerConfig) -> Result<()> {
        self.registry = BackendRegistry::from_config(&config)?;
        self.engine.set_backend(self.registry.active());
        self.config = config;
        Ok(())
    }

    /// Go by the settings of the project at `root` if the user has agreed to them, and otherwise by
    /// their own. Returns whether the backends are others than before.
    fn use_config_of(&mut self, root: &Path) -> Result<bool> {
        self.untrusted = None;
        if self.has_chosen_config {
            return Ok(false);
        }
        let project = ProjectConfig::read(root);
        if let Ok(Some(project)) = &project
            && project.is_trusted()
        {
            self.use_project_config(project.config.clone())?;
            return Ok(true);
        }
        let own = self.set_aside.take();
        let is_changed = own.is_some();
        if let Some(own) = own {
            self.use_config(own)?;
        }
        self.untrusted = project?;
        Ok(is_changed)
    }

    fn use_project_config(&mut self, config: PointerConfig) -> Result<()> {
        let before = self.config.clone();
        self.use_config(config)?;
        self.set_aside.get_or_insert(before);
        Ok(())
    }

    /// Turn to the project at `root`, whose files are read in the background. The receiver gets a
    /// message once that is done.
    fn open_project(state: &Arc<Mutex<Self>>, guard: &mut Self, root: &Path) -> mpsc::Receiver<()> {
        let before = guard.root.replace(root.to_path_buf());
        let chat = guard.other_chats.remove(root).unwrap_or_default();
        let chat = std::mem::replace(&mut guard.chat, chat);
        if let Some(before) = before {
            guard.other_chats.insert(before, chat);
        }
        guard.engine.start_project(root);
        guard.engine.workspace_mut().set_ignored(guard.ignored.clone());
        let goals = Goals::of(root, Head::of(root));
        guard.engine.set_goal(goals.text().as_deref());
        guard.goals = Some(goals);
        let (watch, is_read) = watch(state, root.to_path_buf(), guard.ignored.clone());
        guard.watch = Some(watch);
        is_read
    }

    /// Switch to the backend that the editor's settings name, if they name one.
    fn use_backend_in(&mut self, params: &Value) -> Result<()> {
        if let Some(name) = params["backend"].as_str() {
            let backend = self.registry.switch(name)?;
            self.engine.set_backend(backend);
        }
        Ok(())
    }

    /// Go by the goal for where git is at now.
    pub(crate) fn follow_goal(&mut self, head: Head) {
        if let Some(goals) = &mut self.goals {
            // A goal that can't be kept is still there on the branch before.
            let _ = goals.follow(head);
            self.engine.set_goal(goals.text().as_deref());
        }
    }

    /// The model to talk with: the one that was asked for, or else the one that writes suggestions.
    fn chat_backend(&self, asked: Option<&str>) -> Result<Arc<dyn PredictionBackend>> {
        let name = asked.or(self.config.chat_backend.as_deref()).unwrap_or(self.registry.active_name());
        self.config.chat_backend(name).with_context(|| {
            format!("`{name}` only completes code. Choose another model to talk with, or type the goal yourself")
        })
    }

    /// The goal as the editor shows it.
    fn goal(&self) -> Value {
        match &self.goals {
            Some(goals) => goals.describe(),
            None => self.engine.workspace().goal().map_or(Value::Null, |text| json!({ "text": text, "days": 0 })),
        }
    }

    fn summary(&self) -> Value {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "active_backend": self.registry.active_name(),
            "available_backends": self.registry.list(),
            "indexed_files": self.engine.status().indexed_files,
            "goal": self.goal(),
            // The editor shows this and asks. After a yes it calls `pointer/trustConfig`.
            "untrusted_config": self.untrusted.as_ref().map(|project| {
                json!({ "path": project.path, "effects": project.effects() })
            }),
        })
    }

    fn maybe_save_calibrator(&mut self, force: bool) {
        if let Some(path) = self.calibrator_path.clone()
            && (force || self.feedback_since_save >= 25)
        {
            let _ = self.engine.save_calibrator(&path);
            self.feedback_since_save = 0;
        }
    }
}

/// Framing mode detected on input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    ContentLength,
    JsonLines,
}

/// What came in from the editor.
#[derive(Debug)]
pub enum Incoming {
    Request(RpcRequest),
    /// Something that is no request, and what to answer.
    Malformed(RpcResponse),
}

impl Incoming {
    fn parse(bytes: &[u8]) -> Self {
        let value: Value = match serde_json::from_slice(bytes) {
            Ok(value) => value,
            Err(error) => return Self::Malformed(RpcResponse::err(Value::Null, -32700, error.to_string())),
        };
        let id = value["id"].clone();
        match serde_json::from_value(value) {
            Ok(request) => Self::Request(request),
            Err(error) => Self::Malformed(RpcResponse::err(id, -32600, error.to_string())),
        }
    }
}

/// Read one JSON-RPC message from `reader`, auto-detecting `Content-Length:` vs raw JSON lines.
/// `None` at the end of the input.
pub fn read_message<R: BufRead>(reader: &mut R) -> Result<Option<(Incoming, Framing)>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let is_header = !trimmed.starts_with(b"{") && trimmed.contains(&b':');
        if !is_header {
            return Ok(Some((Incoming::parse(trimmed), Framing::JsonLines)));
        }
        // LSP Content-Length header framing.
        let mut content_length = parse_content_length(&String::from_utf8_lossy(trimmed));
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                return Ok(None);
            }
            let header = line.trim_ascii();
            if header.is_empty() {
                break;
            }
            content_length = parse_content_length(&String::from_utf8_lossy(header)).or(content_length);
        }
        let mut body = vec![0u8; content_length.unwrap_or(0)];
        reader.read_exact(&mut body)?;
        return Ok(Some((Incoming::parse(&body), Framing::ContentLength)));
    }
}

fn parse_content_length(line: &str) -> Option<usize> {
    let (k, v) = line.split_once(':')?;
    if k.eq_ignore_ascii_case("content-length") {
        v.trim().parse().ok()
    } else {
        None
    }
}

/// Write one JSON-RPC response using the same framing the client used.
pub fn write_response<W: Write>(writer: &mut W, resp: &RpcResponse, framing: Framing) -> Result<()> {
    let payload = serde_json::to_string(resp)?;
    match framing {
        Framing::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n{}", payload.len(), payload)?;
        }
        Framing::JsonLines => {
            writeln!(writer, "{payload}")?;
        }
    }
    writer.flush()?;
    Ok(())
}

pub(crate) fn write_shared<W: Write>(writer: &Arc<Mutex<W>>, resp: &RpcResponse, framing: Framing) {
    if let Ok(mut w) = writer.lock() {
        let _ = write_response(&mut *w, resp, framing);
    }
}

/// Serve a single editor connection. This thread reads and answers whatever needs no model, and
/// a `Dispatcher` on another thread runs the model requests.
pub fn serve_connection<R: BufRead, W: Write + Send + 'static>(
    mut reader: R,
    writer: W,
    state: Arc<Mutex<DaemonState>>,
) -> Result<()> {
    let writer = Arc::new(Mutex::new(writer));
    let (events, receiver) = mpsc::channel();
    let dispatcher = Dispatcher::new(Arc::clone(&state), Arc::clone(&writer), receiver, events.clone());
    let dispatcher = std::thread::spawn(move || dispatcher.run());

    let result = read_requests(&mut reader, &writer, &state, &events);
    let _ = events.send(match result {
        Ok(true) => Event::Shutdown,
        _ => Event::EndOfInput,
    });
    let _ = dispatcher.join();
    result.map(|_| ())
}

/// Read until the input ends, or until the editor asks for a shutdown (`true`).
fn read_requests<R: BufRead, W: Write + Send + 'static>(
    reader: &mut R,
    writer: &Arc<Mutex<W>>,
    state: &Arc<Mutex<DaemonState>>,
    events: &mpsc::Sender<Event>,
) -> Result<bool> {
    while let Some((incoming, framing)) = read_message(reader)? {
        let req = match incoming {
            Incoming::Request(req) => req,
            Incoming::Malformed(response) => {
                write_shared(writer, &response, framing);
                continue;
            }
        };
        match req.method.as_str() {
            "$/cancelRequest" => {
                if let Some(id) = req.params.get("id") {
                    let _ = events.send(Event::Cancel(id.clone()));
                }
            }
            "pointer/predict" => {
                let Some(id) = req.id else { continue };
                match predict_now(state, &id, framing, &req.params) {
                    Ok(Ok(prediction)) => {
                        let is_about_errors = req.params["trigger"] == "diagnostics";
                        let _ = events.send(if is_about_errors { Event::FetchAhead } else { Event::AnsweredElsewhere });
                        write_shared(writer, &RpcResponse::ok(id, serde_json::to_value(prediction)?), framing);
                    }
                    Ok(Err(request)) => {
                        let _ = events.send(Event::Predict(request));
                    }
                    Err(e) => write_shared(writer, &RpcResponse::err(id, -32000, e.to_string()), framing),
                }
            }
            // This asks the model, so it can't hold up what comes in meanwhile.
            "pointer/test" => {
                let Some(id) = req.id else { continue };
                let backend = state.lock().expect("daemon mutex").registry.active();
                let writer = Arc::clone(writer);
                std::thread::spawn(move || {
                    let response = match serde_json::to_value(test_backend(&backend)) {
                        Ok(result) => RpcResponse::ok(id, result),
                        Err(error) => RpcResponse::err(id, -32000, error.to_string()),
                    };
                    write_shared(&writer, &response, framing);
                });
            }
            // This asks the providers.
            "pointer/models" => {
                let Some(id) = req.id else { continue };
                let config = state.lock().expect("daemon mutex").config.clone();
                let writer = Arc::clone(writer);
                std::thread::spawn(move || {
                    let providers = config.offered_models().into_iter().map(|provider| {
                        let problem = provider.problem.as_deref().map(explain);
                        json!({ "prefix": provider.prefix, "label": provider.label, "models": provider.models, "problem": problem, "detail": provider.problem })
                    });
                    let response = RpcResponse::ok(id, json!({ "providers": providers.collect::<Vec<_>>() }));
                    write_shared(&writer, &response, framing);
                });
            }
            "pointer/chat" => {
                let Some(id) = req.id else { continue };
                let (state, writer) = (Arc::clone(state), Arc::clone(writer));
                std::thread::spawn(move || {
                    let response = match talk(&state, &req.params) {
                        Ok(result) => RpcResponse::ok(id, result),
                        Err(error) => RpcResponse::model_error(id, &error),
                    };
                    write_shared(&writer, &response, framing);
                });
            }
            method => {
                let is_shutdown = method == "pointer/shutdown";
                if let Some(resp) = handle_request(state, req) {
                    write_shared(writer, &resp, framing);
                }
                if is_shutdown || state.lock().expect("daemon mutex").shutdown {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Go on with the talk about the goal. `goal` is the one on the user's screen, which they may have
/// changed, and the answer holds the next one. Neither is in use until `pointer/setGoal`.
fn talk(state: &Arc<Mutex<DaemonState>>, params: &Value) -> Result<Value> {
    const MOST_PROJECT_CHARS: usize = 6_000;
    const MOST_NOTES_CHARS: usize = 3_000;
    let said = req_str(params, "text")?;
    let goal = params["goal"].as_str().unwrap_or_default();
    let (prompt, backend, round, root) = {
        let guard = state.lock().expect("daemon mutex");
        let notes = guard.root.as_ref().map(|root| read_notes(root, &guard.ignored, MOST_NOTES_CHARS));
        let project = guard.engine.workspace().overview(MOST_PROJECT_CHARS);
        let prompt = guard.chat.prompt(&said, goal, &project, &notes.unwrap_or_default());
        (prompt, guard.chat_backend(params["backend"].as_str())?, guard.chat.round(), guard.root.clone())
    };
    let answer = read_answer(&backend.complete(&prompt)?.text);
    anyhow::ensure!(!answer.text.is_empty() || answer.goal.is_some(), "the model gave an empty answer");
    let mut guard = state.lock().expect("daemon mutex");
    if guard.chat.round() == round && guard.root == root {
        guard.chat.add(&said, &answer);
    }
    Ok(json!({ "text": answer.text, "goal": answer.goal, "backend": backend.name() }))
}

/// Answer `pointer/predict` from the cache, or say what to ask the model.
fn predict_now(
    state: &Arc<Mutex<DaemonState>>,
    id: &Value,
    framing: Framing,
    params: &Value,
) -> Result<std::result::Result<Prediction, Request>> {
    let uri = req_str(params, "uri")?;
    let position: Position = serde_json::from_value(params["position"].clone())?;
    let trigger = trigger_of(params)?;
    let debounce = Duration::from_millis(params["debounce_ms"].as_u64().unwrap_or(0).min(1_000));

    let mut guard = state.lock().expect("daemon mutex");
    // Keep the cursor fresh, because late replies are fitted to where the user is by then.
    guard.engine.did_move_cursor(&uri, position);
    if let Some(hit) = guard.engine.try_fast_predict(&uri, position, trigger) {
        return Ok(Ok(hit));
    }
    let not_before = Instant::now() + if trigger == TriggerKind::Automatic { debounce } else { Duration::ZERO };
    Ok(Err(Request { id: id.clone(), framing, uri, position, trigger, not_before }))
}

fn trigger_of(params: &Value) -> Result<TriggerKind> {
    if params["trigger"].is_null() {
        return Ok(TriggerKind::Automatic);
    }
    Ok(serde_json::from_value(params["trigger"].clone())?)
}

/// Dispatch a single JSON-RPC request synchronously against `state`.
/// Returns `None` for notifications (requests without an `id`).
pub fn handle_request(state: &Arc<Mutex<DaemonState>>, req: RpcRequest) -> Option<RpcResponse> {
    let id = req.id.clone();
    let result = dispatch(state, &req.method, req.params);
    let id = id?;
    Some(match result {
        Ok(val) => RpcResponse::ok(id, val),
        Err(err) => RpcResponse::err(id, -32000, err.to_string()),
    })
}

fn dispatch(state: &Arc<Mutex<DaemonState>>, method: &str, params: Value) -> Result<Value> {
    let mut guard = state.lock().expect("daemon mutex");
    match method {
        "pointer/initialize" => {
            let mut is_read = None;
            if let Some(config_path) = params["config_path"].as_str() {
                guard.use_config(PointerConfig::load_from_path(Path::new(config_path))?)?;
                guard.has_chosen_config = true;
            } else if let Some(root) = params["workspace_root"].as_str() {
                guard.use_config_of(Path::new(root))?;
            }
            if let Some(root) = params["workspace_root"].as_str() {
                if let Ok(ignored) = serde_json::from_value(params["ignored_files"].clone()) {
                    guard.ignored = ignored;
                }
                is_read = Some(DaemonState::open_project(state, &mut guard, Path::new(root)));
            }
            if let Some(cal_path) = params["calibrator_path"].as_str() {
                let path = PathBuf::from(cal_path);
                let _ = guard.engine.load_calibrator(&path);
                guard.calibrator_path = Some(path);
            }
            if let Err(error) = guard.use_backend_in(&params)
                && guard.untrusted.is_none()
            {
                return Err(error);
            }
            if let Some(is_read) = is_read {
                drop(guard);
                let _ = is_read.recv_timeout(WAIT_FOR_PROJECT);
                guard = state.lock().expect("daemon mutex");
            }
            Ok(guard.summary())
        }
        // The user went on in another project. From here on, files go by the names that they have there.
        "pointer/changeProject" => {
            let root = req_str(&params, "workspace_root")?;
            DaemonState::open_project(state, &mut guard, Path::new(&root));
            if guard.use_config_of(Path::new(&root))? {
                guard.use_backend_in(&params)?;
            }
            Ok(guard.summary())
        }
        "pointer/trustConfig" => {
            // Exactly what the user was asked about, even if the file has changed since.
            let project = guard.untrusted.take().ok_or_else(|| anyhow::anyhow!("there is nothing to agree to"))?;
            // They may have gone on in another project since, with settings that they haven't seen.
            if params["path"].as_str().is_some_and(|path| Path::new(path) != project.path) {
                guard.untrusted = Some(project);
                anyhow::bail!("that was about another project. Its settings come up again when you open it");
            }
            project.trust()?;
            guard.use_project_config(project.config)?;
            guard.use_backend_in(&params)?;
            Ok(guard.summary())
        }
        "pointer/didOpen" => {
            let uri = req_str(&params, "uri")?;
            let language_id = params["language_id"].as_str().unwrap_or("plaintext").to_owned();
            let text = params["text"].as_str().unwrap_or_default();
            let version = params["version"].as_u64().unwrap_or(1);
            guard.engine.did_open(uri, language_id, text, version);
            Ok(json!({ "ok": true }))
        }
        "pointer/didChange" => {
            let uri = req_str(&params, "uri")?;
            let text = params["text"].as_str().unwrap_or_default();
            let version = params["version"].as_u64().unwrap_or(1);
            guard.engine.did_change(&uri, text, version);
            if let Ok(pos) = serde_json::from_value::<Position>(params["cursor"].clone()) {
                guard.engine.did_move_cursor(&uri, pos);
            }
            Ok(json!({ "ok": true }))
        }
        "pointer/didClose" => {
            let uri = req_str(&params, "uri")?;
            guard.engine.did_close(&uri);
            Ok(json!({ "ok": true }))
        }
        // What the editor should ask its language server, and then tell with `pointer/didResolve`.
        "pointer/unresolved" => {
            let uri = req_str(&params, "uri")?;
            let position: Position = serde_json::from_value(params["position"].clone())?;
            Ok(serde_json::to_value(guard.engine.workspace_mut().unresolved(&uri, position))?)
        }
        "pointer/didResolve" => {
            let (uri, name) = (req_str(&params, "uri")?, req_str(&params, "name")?);
            let path = PathBuf::from(req_str(&params, "path")?);
            let line = params["line"].as_u64().unwrap_or(0) as usize;
            let in_project = guard.root.as_ref().and_then(|root| path.strip_prefix(root).ok());
            let declared_in = in_project.unwrap_or(&path).to_string_lossy().replace('\\', "/");
            let known = guard.engine.workspace().lines_of(&declared_in).map(<[String]>::to_vec);
            let found = match known {
                Some(lines) => Some((declared_in, lines)),
                None => {
                    let (root, ignored) = (guard.root.clone(), guard.ignored.clone());
                    drop(guard);
                    let file = read_declaring_file(root.as_deref(), &path, &ignored);
                    guard = state.lock().expect("daemon mutex");
                    file.map(|(name, text)| (name, text.lines().map(str::to_owned).collect()))
                }
            };
            if let Some((declared_in, lines)) = found {
                guard.engine.workspace_mut().resolve(&uri, &name, &declared_in, &lines, line);
            }
            Ok(json!({ "ok": true }))
        }
        "pointer/didSave" => {
            // An editor that saves by itself says nothing about what the user is up to.
            if params["by_hand"].as_bool().unwrap_or(true) {
                guard.engine.did_save(&req_str(&params, "uri")?);
            }
            if let Some(watch) = &guard.watch {
                watch.look_now();
            }
            Ok(json!({ "ok": true, "indexed_files": guard.engine.status().indexed_files }))
        }
        "pointer/goal" => {
            if let Some(root) = guard.root.clone() {
                guard.follow_goal(Head::of(&root));
            }
            Ok(guard.goal())
        }
        // Only for what the user themselves wrote or agreed to. Nothing but space clears it.
        "pointer/setGoal" => {
            let text = req_str(&params, "text")?;
            if let Some(root) = guard.root.clone() {
                guard.follow_goal(Head::of(&root));
            }
            if let Some(goals) = &guard.goals {
                goals.set(&text)?;
            }
            guard.engine.set_goal(Some(&text));
            Ok(guard.goal())
        }
        // The models that can hold a conversation, and the one that would now.
        "pointer/chatModels" => {
            let names = guard.config.backends.iter().map(|spec| spec.name());
            let can_chat: Vec<&str> = names.filter(|name| guard.config.can_chat(name)).collect();
            let active = guard.chat_backend(params["backend"].as_str()).map(|backend| backend.name().to_owned()).ok();
            Ok(json!({ "active": active, "available": can_chat }))
        }
        // The goal stays, so the next talk goes on from there.
        "pointer/resetChat" => {
            guard.chat.start_over();
            Ok(json!({ "ok": true }))
        }
        "pointer/telemetry" => Ok(serde_json::to_value(guard.engine.telemetry())?),
        "pointer/didMoveCursor" => {
            let uri = req_str(&params, "uri")?;
            let pos: Position = serde_json::from_value(params["position"].clone())?;
            guard.engine.did_move_cursor(&uri, pos);
            Ok(json!({ "ok": true }))
        }
        "pointer/didView" => {
            let uri = req_str(&params, "uri")?;
            let start_line = params["start_line"].as_u64().unwrap_or(0) as usize;
            let end_line = params["end_line"].as_u64().unwrap_or(start_line as u64 + 30) as usize;
            guard.engine.did_view(&uri, start_line, end_line);
            Ok(json!({ "ok": true }))
        }
        "pointer/didYank" => {
            let uri = req_str(&params, "uri")?;
            let text = params["text"].as_str().unwrap_or_default();
            guard.engine.did_yank(&uri, text);
            Ok(json!({ "ok": true }))
        }
        "pointer/didUpdateDiagnostics" => {
            let uri = req_str(&params, "uri")?;
            let diags: Vec<Diagnostic> = serde_json::from_value(params["diagnostics"].clone())?;
            guard.engine.did_update_diagnostics(&uri, diags);
            Ok(json!({ "ok": true }))
        }
        "pointer/predict" => {
            let uri = req_str(&params, "uri")?;
            let pos: Position = serde_json::from_value(params["position"].clone())?;
            let trigger = trigger_of(&params)?;
            let prediction = guard.engine.predict(&uri, pos, trigger)?;
            Ok(serde_json::to_value(prediction)?)
        }
        "pointer/partialAccept" => {
            let id = req_str(&params, "id")?;
            let granularity: PartialAcceptGranularity = if params["granularity"].is_null() {
                PartialAcceptGranularity::Word
            } else {
                serde_json::from_value(params["granularity"].clone())?
            };
            match guard.engine.partial_accept(&id, granularity) {
                Some((accepted_edit, remaining_prediction)) => Ok(json!({
                    "accepted_edit": accepted_edit,
                    "remaining_prediction": remaining_prediction,
                })),
                None => Ok(json!({
                    "accepted_edit": null,
                    "remaining_prediction": null,
                })),
            }
        }
        "pointer/prefetch" => {
            let prefetched = guard.engine.prefetch_next_jump()?;
            Ok(json!({ "prefetched": prefetched }))
        }
        "pointer/feedback" => {
            let id = req_str(&params, "id")?;
            let outcome: FeedbackOutcome = serde_json::from_value(params["outcome"].clone())?;
            guard.engine.record_feedback(&id, outcome);
            guard.feedback_since_save += 1;
            guard.maybe_save_calibrator(false);
            Ok(json!({ "ok": true }))
        }
        "pointer/configure" => {
            let patch: TuningPatch = serde_json::from_value(params)?;
            guard.engine.apply_tuning(patch);
            Ok(serde_json::to_value(guard.engine.status())?)
        }
        "pointer/resetCalibrator" => {
            guard.engine.reset_calibrator();
            guard.maybe_save_calibrator(true);
            Ok(serde_json::to_value(guard.engine.status())?)
        }
        "pointer/exportTrajectories" => {
            let path = req_str(&params, "path")?;
            let out_path = Path::new(&path);
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::File::create(out_path)?;
            let mut count = 0usize;
            for rec in guard.engine.trajectories() {
                writeln!(file, "{}", serde_json::to_string(rec)?)?;
                count += 1;
            }
            Ok(json!({ "exported": count, "path": path }))
        }
        "pointer/switchBackend" => {
            let name = req_str(&params, "name")?;
            let backend = guard.registry.switch(&name)?;
            guard.engine.set_backend(backend);
            Ok(json!({
                "active_backend": guard.registry.active_name(),
                "available_backends": guard.registry.list(),
            }))
        }
        "pointer/doctor" => {
            let report = run_doctor(&guard.config, guard.registry.active_name());
            Ok(json!({
                "active_backend": guard.registry.active_name(),
                "backends": report,
            }))
        }
        "pointer/status" => {
            let status = guard.engine.status();
            Ok(json!({
                "status": status,
                "available_backends": guard.registry.list(),
            }))
        }
        "pointer/shutdown" => {
            guard.maybe_save_calibrator(true);
            guard.shutdown = true;
            Ok(json!({ "ok": true }))
        }
        other => anyhow::bail!("unknown method: {other}"),
    }
}

fn req_str(params: &Value, key: &str) -> Result<String> {
    params[key]
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow::anyhow!("missing required string parameter `{key}`"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pointer_backends::MockBackend;
    use pointer_core::PromptFormat;

    #[test]
    fn end_to_end_jsonrpc_cross_file_tab_chain() {
        let cfg = PointerConfig::default();
        let mut daemon = DaemonState::from_config(&cfg).unwrap();
        let mock = Arc::new(MockBackend::new(
            "test-mock",
            PromptFormat::StructuredJson,
            r#"{"action":"edit","rewritten_region":"pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}","next_jump":{"uri":"src/button.rs","line":3,"column":4,"reason":"add aria_label to ButtonProps initializer"}}"#,
        ));
        daemon.registry.register(mock.clone());
        daemon.engine.set_backend(mock);
        let state = Arc::new(Mutex::new(daemon));

        handle_request(
            &state,
            RpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(1)),
                method: "pointer/didOpen".into(),
                params: json!({
                    "uri": "src/types.rs",
                    "language_id": "rust",
                    "text": "pub struct ButtonProps {\n    pub label: String,\n}",
                    "version": 1
                }),
            },
        );
        handle_request(
            &state,
            RpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(2)),
                method: "pointer/didOpen".into(),
                params: json!({
                    "uri": "src/button.rs",
                    "language_id": "rust",
                    "text": "fn make() -> ButtonProps {\n    ButtonProps {\n        label: \"ok\".into(),\n    }\n}",
                    "version": 1
                }),
            },
        );

        let resp = handle_request(
            &state,
            RpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(3)),
                method: "pointer/predict".into(),
                params: json!({
                    "uri": "src/types.rs",
                    "position": { "line": 1, "column": 22 },
                    "trigger": "explicit"
                }),
            },
        )
        .unwrap();
        let pred = resp.result.unwrap();
        assert_eq!(pred["action"]["kind"], "edit");
        let pred_id = pred["id"].as_str().unwrap().to_owned();

        handle_request(
            &state,
            RpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(4)),
                method: "pointer/feedback".into(),
                params: json!({ "id": pred_id, "outcome": "accepted" }),
            },
        );
        let jump_resp = handle_request(
            &state,
            RpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(5)),
                method: "pointer/predict".into(),
                params: json!({
                    "uri": "src/types.rs",
                    "position": { "line": 2, "column": 27 },
                    "trigger": "after_accept"
                }),
            },
        )
        .unwrap();
        let jump = jump_resp.result.unwrap();
        assert_eq!(jump["action"]["kind"], "jump");
        assert_eq!(jump["action"]["target"]["uri"], "src/button.rs");
        assert_eq!(jump["from_cache"], true);
    }
}
