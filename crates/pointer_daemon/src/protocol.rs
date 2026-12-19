//! JSON-RPC 2.0 protocol handler and non-blocking latest-wins connection loop for `pointerd`.
//!
//! Key UX guarantees:
//! - Supports both LSP-style `Content-Length` framing and newline-delimited JSON-RPC.
//! - Runs slow LLM/SDK calls on a dedicated worker thread **without holding the `DaemonState` mutex**,
//!   so `didChange`, `didMoveCursor`, `didYank`, `status`, `partialAccept`, and `feedback` respond in <1ms.
//! - Uses latest-wins single-flight draining: if a burst of automatic predictions queues up while an
//!   LLM request is running, superseded automatic requests return `Keep` immediately and only the
//!   newest state is sent to the model.
//! - Automatically prefetches `next_jump` targets in the background when idle.

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::Result;
use pointer_backends::{BackendRegistry, PointerConfig};
use pointer_core::{
    Diagnostic, EngineConfig, FeedbackOutcome, PartialAcceptGranularity, PointerEngine, Position,
    PreparedPrediction, TriggerKind, TuningPatch,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::doctor::run_doctor;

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
            }),
        }
    }
}

/// Shared daemon state (allows multiple Unix socket connections to share one warm workspace).
pub struct DaemonState {
    pub config: PointerConfig,
    pub engine: PointerEngine,
    pub registry: BackendRegistry,
    pub calibrator_path: Option<PathBuf>,
    pub feedback_since_save: usize,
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
            shutdown: false,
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

/// Read one JSON-RPC message from `reader`, auto-detecting `Content-Length:` vs raw JSON lines.
pub fn read_message<R: BufRead>(reader: &mut R) -> Result<Option<(RpcRequest, Framing)>> {
    let mut first_line = String::new();
    loop {
        first_line.clear();
        let n = reader.read_line(&mut first_line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = first_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            let req: RpcRequest = serde_json::from_str(trimmed)?;
            return Ok(Some((req, Framing::JsonLines)));
        }
        // LSP Content-Length header framing.
        let mut content_length: Option<usize> = parse_content_length(trimmed);
        loop {
            let mut header = String::new();
            let h = reader.read_line(&mut header)?;
            if h == 0 {
                return Ok(None);
            }
            let h_trimmed = header.trim();
            if h_trimmed.is_empty() {
                break;
            }
            if let Some(len) = parse_content_length(h_trimmed) {
                content_length = Some(len);
            }
        }
        let len = content_length.unwrap_or(0);
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        let req: RpcRequest = serde_json::from_slice(&buf)?;
        return Ok(Some((req, Framing::ContentLength)));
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

struct PredictJob {
    id: Value,
    framing: Framing,
    ticket: u64,
    trigger: TriggerKind,
    prepared: PreparedPrediction,
}

fn write_shared<W: Write>(writer: &Arc<Mutex<W>>, resp: &RpcResponse, framing: Framing) {
    if let Ok(mut w) = writer.lock() {
        let _ = write_response(&mut *w, resp, framing);
    }
}

fn rpc_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

type InFlightSlot = Arc<Mutex<Option<(String, Arc<AtomicBool>)>>>;

/// Serve a single editor connection with a non-blocking reader thread and a dedicated
/// latest-wins prediction worker thread (plus idle auto-prefetch).
pub fn serve_connection<R: BufRead, W: Write + Send + 'static>(
    mut reader: R,
    writer: W,
    state: Arc<Mutex<DaemonState>>,
) -> Result<()> {
    let writer = Arc::new(Mutex::new(writer));
    let latest_ticket = Arc::new(AtomicU64::new(0));
    let cancelled_ids = Arc::new(Mutex::new(HashSet::<String>::new()));
    let in_flight: InFlightSlot = Arc::new(Mutex::new(None));
    let conn_shutdown = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<PredictJob>();

    let worker_state = Arc::clone(&state);
    let worker_writer = Arc::clone(&writer);
    let worker_latest = Arc::clone(&latest_ticket);
    let worker_cancelled = Arc::clone(&cancelled_ids);
    let worker_in_flight = Arc::clone(&in_flight);
    let worker_shutdown = Arc::clone(&conn_shutdown);

    let worker = std::thread::spawn(move || {
        while let Ok(first_job) = rx.recv() {
            if worker_shutdown.load(Ordering::SeqCst) {
                break;
            }
            // Latest-wins drain: keep only the newest automatic job in any burst queue.
            let mut batch = vec![first_job];
            while let Ok(next) = rx.try_recv() {
                batch.push(next);
            }
            let mut chosen: Option<PredictJob> = None;
            while let Some(job) = batch.pop() {
                let id_key = rpc_id_key(&job.id);
                let is_cancelled = worker_cancelled
                    .lock()
                    .ok()
                    .is_some_and(|mut set| set.remove(&id_key));
                if is_cancelled {
                    let keep = worker_state.lock().ok().map(|mut g| {
                        g.engine.record_cancelled();
                        g.engine.keep_prediction(job.prepared.ctx.document_version, 0)
                    });
                    if let Some(pred) = keep
                        && let Ok(val) = serde_json::to_value(pred)
                    {
                        write_shared(&worker_writer, &RpcResponse::ok(job.id, val), job.framing);
                    }
                    continue;
                }
                if chosen.is_none()
                    || (matches!(job.trigger, TriggerKind::Explicit)
                        && !chosen.as_ref().is_some_and(|c| matches!(c.trigger, TriggerKind::Explicit)))
                {
                    if let Some(prev) = chosen.replace(job) {
                        let keep = worker_state.lock().ok().map(|mut g| {
                            g.engine.record_cancelled();
                            g.engine.keep_prediction(prev.prepared.ctx.document_version, 0)
                        });
                        if let Some(pred) = keep
                            && let Ok(val) = serde_json::to_value(pred)
                        {
                            write_shared(&worker_writer, &RpcResponse::ok(prev.id, val), prev.framing);
                        }
                    }
                } else {
                    let keep = worker_state.lock().ok().map(|mut g| {
                        g.engine.record_cancelled();
                        g.engine.keep_prediction(job.prepared.ctx.document_version, 0)
                    });
                    if let Some(pred) = keep
                        && let Ok(val) = serde_json::to_value(pred)
                    {
                        write_shared(&worker_writer, &RpcResponse::ok(job.id, val), job.framing);
                    }
                }
            }

            let Some(job) = chosen else { continue };
            if worker_shutdown.load(Ordering::SeqCst) {
                break;
            }

            let cancel_flag = Arc::new(AtomicBool::new(false));
            let job_id_key = rpc_id_key(&job.id);
            if let Ok(mut slot) = worker_in_flight.lock() {
                *slot = Some((job_id_key.clone(), Arc::clone(&cancel_flag)));
            }

            // Execute backend HTTP/SSE/SDK call **without holding DaemonState mutex**!
            let exec_res = job.prepared.execute_cancellable(&cancel_flag);
            if let Ok(mut slot) = worker_in_flight.lock()
                && slot.as_ref().is_some_and(|(k, _)| k == &job_id_key)
            {
                *slot = None;
            }

            let mut prefetch_job = None;
            let resp = if cancel_flag.load(Ordering::SeqCst) {
                let mut guard = worker_state.lock().expect("daemon mutex");
                guard.engine.record_cancelled();
                let pred = guard.engine.keep_prediction(job.prepared.ctx.document_version, 0);
                match serde_json::to_value(pred) {
                    Ok(val) => RpcResponse::ok(job.id, val),
                    Err(e) => RpcResponse::err(job.id, -32000, e.to_string()),
                }
            } else {
                match exec_res {
                    Ok((completion, elapsed_ms)) => {
                        let mut guard = worker_state.lock().expect("daemon mutex");
                        let pred = guard.engine.finalize_prediction(job.prepared, completion, elapsed_ms);
                        if guard.engine.enable_prefetch() {
                            prefetch_job = guard.engine.prepare_prefetch();
                        }
                        match serde_json::to_value(pred) {
                            Ok(val) => RpcResponse::ok(job.id, val),
                            Err(e) => RpcResponse::err(job.id, -32000, e.to_string()),
                        }
                    }
                    Err(err) => RpcResponse::err(job.id, -32000, err.to_string()),
                }
            };
            write_shared(&worker_writer, &resp, job.framing);

            // Speculative idle auto-prefetch of `next_jump` target (lock-free execution).
            if let Some((target, pf_prep)) = prefetch_job
                && !worker_shutdown.load(Ordering::SeqCst)
                && worker_latest.load(Ordering::SeqCst) == job.ticket
            {
                let pf_cancel = Arc::new(AtomicBool::new(false));
                if let Ok(mut slot) = worker_in_flight.lock() {
                    *slot = Some(("__prefetch__".to_owned(), Arc::clone(&pf_cancel)));
                }
                let pf_res = pf_prep.execute_cancellable(&pf_cancel);
                if let Ok(mut slot) = worker_in_flight.lock()
                    && slot.as_ref().is_some_and(|(k, _)| k == "__prefetch__")
                {
                    *slot = None;
                }
                if let Ok((pf_completion, _)) = pf_res
                    && !pf_cancel.load(Ordering::SeqCst)
                    && worker_latest.load(Ordering::SeqCst) == job.ticket
                {
                    let mut guard = worker_state.lock().expect("daemon mutex");
                    guard.engine.finalize_prefetch(target, pf_prep, pf_completion);
                }
            }
        }
    });

    while let Some((req, framing)) = read_message(&mut reader)? {
        if req.method == "$/cancelRequest" {
            if let Some(cancel_id) = req.params.get("id") {
                let key = rpc_id_key(cancel_id);
                if let Ok(mut set) = cancelled_ids.lock() {
                    set.insert(key.clone());
                }
                if let Ok(slot) = in_flight.lock()
                    && let Some((active_key, flag)) = slot.as_ref()
                    && active_key == &key
                {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            continue;
        }

        if req.method == "pointer/predict" {
            let Some(id) = req.id else { continue };
            let uri = match req_str(&req.params, "uri") {
                Ok(u) => u,
                Err(e) => {
                    write_shared(&writer, &RpcResponse::err(id, -32000, e.to_string()), framing);
                    continue;
                }
            };
            let pos: Position = match serde_json::from_value(req.params["position"].clone()) {
                Ok(p) => p,
                Err(e) => {
                    write_shared(&writer, &RpcResponse::err(id, -32000, e.to_string()), framing);
                    continue;
                }
            };
            let trigger: TriggerKind = if req.params["trigger"].is_null() {
                TriggerKind::Automatic
            } else {
                match serde_json::from_value(req.params["trigger"].clone()) {
                    Ok(t) => t,
                    Err(e) => {
                        write_shared(&writer, &RpcResponse::err(id, -32000, e.to_string()), framing);
                        continue;
                    }
                }
            };

            let fast_or_prep = {
                let mut guard = state.lock().expect("daemon mutex");
                // Keep cursor fresh for post-hoc in-flight rebasing!
                guard.engine.did_move_cursor(&uri, pos);
                if let Some(hit) = guard.engine.try_fast_predict(&uri, pos, trigger) {
                    Ok(Some((Some(hit), None)))
                } else if let Some(prepared) = guard.engine.prepare_prediction(&uri, pos, trigger) {
                    Ok(Some((None, Some(prepared))))
                } else {
                    let keep = guard.engine.keep_prediction(0, 0);
                    Ok::<_, anyhow::Error>(Some((Some(keep), None)))
                }
            };

            match fast_or_prep {
                Ok(Some((Some(immediate), None))) => {
                    let val = serde_json::to_value(immediate)?;
                    write_shared(&writer, &RpcResponse::ok(id, val), framing);
                }
                Ok(Some((None, Some(prepared)))) => {
                    // Abort any stale in-flight stream immediately when a newer request arrives
                    // (except when the existing in-flight request is a same-document Explicit prediction
                    // so post-hoc in-flight rebasing continues to work cleanly).
                    if let Ok(slot) = in_flight.lock()
                        && let Some((active_key, flag)) = slot.as_ref()
                        && active_key == "__prefetch__"
                    {
                        flag.store(true, Ordering::SeqCst);
                    }
                    let ticket = latest_ticket.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = tx.send(PredictJob {
                        id,
                        framing,
                        ticket,
                        trigger,
                        prepared,
                    });
                }
                Err(e) => write_shared(&writer, &RpcResponse::err(id, -32000, e.to_string()), framing),
                _ => {}
            }
            continue;
        }

        let is_shutdown = req.method == "pointer/shutdown";
        if let Some(resp) = handle_request(&state, req) {
            write_shared(&writer, &resp, framing);
        }
        if is_shutdown || state.lock().expect("daemon mutex").shutdown {
            conn_shutdown.store(true, Ordering::SeqCst);
            if let Ok(slot) = in_flight.lock()
                && let Some((_, flag)) = slot.as_ref()
            {
                flag.store(true, Ordering::SeqCst);
            }
            break;
        }
    }

    drop(tx);
    let _ = worker.join();
    Ok(())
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
            if let Some(config_path) = params["config_path"].as_str() {
                let cfg = PointerConfig::load_from_path(Path::new(config_path))?;
                let reg = BackendRegistry::from_config(&cfg)?;
                guard.engine.set_backend(reg.active());
                guard.registry = reg;
                guard.config = cfg;
            } else if let Some(root) = params["workspace_root"].as_str() {
                let local_cfg = Path::new(root).join(".pointer.json");
                if local_cfg.exists() {
                    let cfg = PointerConfig::load_from_path(&local_cfg)?;
                    let reg = BackendRegistry::from_config(&cfg)?;
                    guard.engine.set_backend(reg.active());
                    guard.registry = reg;
                    guard.config = cfg;
                }
            }
            if let Some(root) = params["workspace_root"].as_str() {
                guard.engine.index_workspace(Path::new(root));
            }
            if let Some(cal_path) = params["calibrator_path"].as_str() {
                let path = PathBuf::from(cal_path);
                let _ = guard.engine.load_calibrator(&path);
                guard.calibrator_path = Some(path);
            }
            if let Some(backend_name) = params["backend"].as_str() {
                let b = guard.registry.switch(backend_name)?;
                guard.engine.set_backend(b);
            }
            Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "active_backend": guard.registry.active_name(),
                "available_backends": guard.registry.list(),
                "indexed_files": guard.engine.status().indexed_files,
            }))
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
        "pointer/didSave" => {
            let uri = req_str(&params, "uri")?;
            guard.engine.did_save(&uri);
            Ok(json!({ "ok": true, "indexed_files": guard.engine.status().indexed_files }))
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
            let trigger: TriggerKind = if params["trigger"].is_null() {
                TriggerKind::Automatic
            } else {
                serde_json::from_value(params["trigger"].clone())?
            };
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
