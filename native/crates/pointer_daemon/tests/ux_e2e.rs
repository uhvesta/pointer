//! End-to-End Representative UX Tests for Pointer (RSCode core + Copilot SDK + Gemini Neon + pointerd).
//!
//! Exercises real child-process transport (`CopilotSdkBackend` -> `copilot_sdk_sim.mjs`),
//! real HTTP transport (`OpenAiCompatBackend` -> `gemini_neon_sim.mjs`), and real JSON-RPC
//! daemon sessions across multi-file refactors, 0ms speculative forward stability,
//! online RL noise suppression, and mid-session backend hot-swapping.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pointer_backends::{
    BackendSpec, CopilotSdkConfig, OpenAiCompatConfig, PointerConfig,
};
use pointer_core::{
    Diagnostic, DiagnosticSeverity, FeedbackOutcome, Position, PredictionAction, PromptFormat,
    Range, TriggerKind,
};
use pointer_daemon::protocol::{DaemonState, RpcRequest, handle_request};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

struct NeonServerGuard {
    child: Child,
    port: u16,
}

impl NeonServerGuard {
    fn start() -> Self {
        let script = repo_root().join("tests/e2e/backends/gemini_neon_sim.mjs");
        let mut child = Command::new("node")
            .arg(&script)
            .env("POINTER_NEON_PORT", "0")
            .env("POINTER_NEON_LATENCY_MS", "12")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn gemini_neon_sim.mjs");

        // Wait for ready line `{ "ready": true, "port": N }`
        let stdout = child.stdout.take().expect("neon stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read neon ready line");
        let ready: Value = serde_json::from_str(&line).expect("parse neon ready json");
        let port = ready["port"].as_u64().expect("port") as u16;
        Self { child, port }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn metrics(&self) -> Value {
        let url = format!("http://127.0.0.1:{}/metrics", self.port);
        let output = Command::new("curl")
            .args(["-sS", &url])
            .output()
            .expect("curl neon metrics");
        serde_json::from_slice(&output.stdout).expect("parse neon metrics")
    }
}

impl Drop for NeonServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn build_realistic_config(neon_base_url: String) -> PointerConfig {
    let copilot_script = repo_root()
        .join("tests/e2e/backends/copilot_sdk_sim.mjs")
        .to_string_lossy()
        .into_owned();
    PointerConfig {
        active_backend: "copilot-sdk".to_owned(),
        backends: vec![
            BackendSpec::CopilotSdk(CopilotSdkConfig {
                name: "copilot-sdk".to_owned(),
                runtime: "node".to_owned(),
                bridge_script: copilot_script,
                model: "gpt-4.1".to_owned(),
                prompt_format: PromptFormat::StructuredJson,
            }),
            BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                name: "gemini-neon".to_owned(),
                base_url: neon_base_url,
                model: "gemini-neon-fast".to_owned(),
                api_key_env: None,
                api_key: None,
                prompt_format: PromptFormat::EditRegion,
                speculative_edits: true,
                timeout_ms: 5_000,
                temperature: 0.0,
            }),
        ],
    }
}

fn rpc(state: &Arc<Mutex<DaemonState>>, method: &str, params: Value) -> Value {
    let resp = handle_request(
        state,
        RpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(json!(1)),
            method: method.into(),
            params,
        },
    )
    .expect("rpc response");
    if let Some(err) = resp.error {
        panic!("RPC `{method}` failed: {}", err.message);
    }
    resp.result.expect("rpc result")
}

#[test]
fn ux_e2e_cursor_flow_cross_file_refactor_with_copilot_sdk_and_gemini_neon() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));

    // === Open 3-file Rust project (simulating RSCode workspace) ===
    let types_v1 = "pub struct ButtonProps {\n    pub label: String,\n}\n";
    let button_v1 = "use crate::types::ButtonProps;\n\npub fn save_button() -> ButtonProps {\n    ButtonProps {\n        label: \"Save\".into(),\n    }\n}\n";
    let form_v1 = "use crate::types::ButtonProps;\n\npub fn cancel_button() -> ButtonProps {\n    ButtonProps {\n        label: \"Cancel\".into(),\n    }\n}\n";

    rpc(&state, "pointer/didOpen", json!({ "uri": "src/types.rs", "language_id": "rust", "text": types_v1, "version": 1 }));
    rpc(&state, "pointer/didOpen", json!({ "uri": "src/button.rs", "language_id": "rust", "text": button_v1, "version": 1 }));
    rpc(&state, "pointer/didOpen", json!({ "uri": "src/form.rs", "language_id": "rust", "text": form_v1, "version": 1 }));

    // === Step 1: Developer adds `aria_label: String` to ButtonProps in src/types.rs ===
    let types_v2 = "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n";
    rpc(&state, "pointer/didChange", json!({ "uri": "src/types.rs", "text": types_v2, "version": 2 }));

    // Rust-analyzer reports missing field errors in both callers
    let missing_diag = |line: usize| Diagnostic {
        range: Range::new(Position::new(line, 4), Position::new(line, 15)),
        severity: DiagnosticSeverity::Error,
        message: "missing field `aria_label` in initializer of `ButtonProps`".into(),
        code: Some("E0063".into()),
    };
    rpc(&state, "pointer/didUpdateDiagnostics", json!({ "uri": "src/button.rs", "diagnostics": [missing_diag(3)] }));
    rpc(&state, "pointer/didUpdateDiagnostics", json!({ "uri": "src/form.rs", "diagnostics": [missing_diag(3)] }));

    // Predict while cursor is still in src/types.rs -> Copilot SDK predicts cross-file jump to src/button.rs!
    let p1 = rpc(&state, "pointer/predict", json!({
        "uri": "src/types.rs",
        "position": { "line": 2, "column": 27 },
        "trigger": "automatic"
    }));
    assert_eq!(p1["backend"], "copilot-sdk");
    assert_eq!(p1["action"]["kind"], "jump");
    assert_eq!(p1["action"]["target"]["uri"], "src/button.rs");
    assert_eq!(p1["action"]["target"]["position"]["line"], 3);
    rpc(&state, "pointer/feedback", json!({ "id": p1["id"], "outcome": "accepted" }));

    // === Step 2: Developer presses Tab -> lands in src/button.rs -> predicts edit + chained next_jump to src/form.rs ===
    let p2 = rpc(&state, "pointer/predict", json!({
        "uri": "src/button.rs",
        "position": { "line": 3, "column": 4 },
        "trigger": "automatic"
    }));
    assert_eq!(p2["action"]["kind"], "edit");
    let edit_text = p2["action"]["edits"][0]["new_text"].as_str().unwrap();
    assert!(edit_text.contains("aria_label"), "expected aria_label edit, got: {edit_text}");
    assert_eq!(p2["action"]["next_jump"]["uri"], "src/form.rs");

    // Accept edit in src/button.rs and clear its diagnostic
    let button_v2 = button_v1.replace("label: \"Save\".into(),", "label: \"Save\".into(),\n        aria_label: \"Save Changes\".into(),");
    rpc(&state, "pointer/didChange", json!({ "uri": "src/button.rs", "text": button_v2, "version": 2 }));
    rpc(&state, "pointer/didUpdateDiagnostics", json!({ "uri": "src/button.rs", "diagnostics": [] }));
    rpc(&state, "pointer/feedback", json!({ "id": p2["id"], "outcome": "accepted" }));

    // === Step 3: Tab-Tab-Tab chain! AfterAccept immediately returns 0ms cached jump to src/form.rs ===
    let t_jump = Instant::now();
    let p3 = rpc(&state, "pointer/predict", json!({
        "uri": "src/button.rs",
        "position": { "line": 5, "column": 42 },
        "trigger": "after_accept"
    }));
    assert_eq!(p3["action"]["kind"], "jump");
    assert_eq!(p3["action"]["target"]["uri"], "src/form.rs");
    assert_eq!(p3["from_cache"], true);
    assert_eq!(p3["latency_ms"], 0);
    assert!(t_jump.elapsed().as_millis() < 20);
    rpc(&state, "pointer/feedback", json!({ "id": p3["id"], "outcome": "accepted" }));

    // === Step 4: Mid-session hot-swap to Gemini Neon fast subagent! ===
    let sw = rpc(&state, "pointer/switchBackend", json!({ "name": "gemini-neon" }));
    assert_eq!(sw["active_backend"], "gemini-neon");

    // Verify history was preserved across backend swap and Gemini Neon receives Speculative Edits!
    let status = rpc(&state, "pointer/status", json!({}));
    assert_eq!(status["status"]["active_backend"], "gemini-neon");
    assert!(status["status"]["history_hunks"].as_u64().unwrap() >= 2);

    // Trigger two consecutive predictions on Gemini Neon to verify Speculative Edits + KV-cache prefix stability
    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/calc.rs",
        "language_id": "rust",
        "text": "fn run(items: &[i32]) {\n    let total = comp\n}\n",
        "version": 1
    }));
    let neon_p1 = rpc(&state, "pointer/predict", json!({
        "uri": "src/calc.rs",
        "position": { "line": 1, "column": 20 },
        "trigger": "explicit"
    }));
    assert_eq!(neon_p1["backend"], "gemini-neon");
    assert_eq!(neon_p1["action"]["kind"], "edit");
    assert_eq!(neon_p1["action"]["edits"][0]["new_text"], "ute_total(items);");

    // === Step 5: Zero-Latency Forward Stability (user types ahead of model) ===
    rpc(&state, "pointer/didChange", json!({
        "uri": "src/calc.rs",
        "text": "fn run(items: &[i32]) {\n    let total = compute_\n}\n",
        "version": 2
    }));
    let spec_hit = rpc(&state, "pointer/predict", json!({
        "uri": "src/calc.rs",
        "position": { "line": 1, "column": 24 },
        "trigger": "automatic"
    }));
    assert_eq!(spec_hit["from_cache"], true);
    assert_eq!(spec_hit["latency_ms"], 0);
    assert_eq!(spec_hit["action"]["edits"][0]["new_text"], "total(items);");

    // Second real call to Gemini Neon on same file to measure KV-cache prefix hit ratio
    rpc(&state, "pointer/didChange", json!({
        "uri": "src/calc.rs",
        "text": "fn run(items: &[i32]) {\n    let total = compute_total(items);\n    pub fn greet(name: &str) {}\n}\n",
        "version": 3
    }));
    let neon_p2 = rpc(&state, "pointer/predict", json!({
        "uri": "src/calc.rs",
        "position": { "line": 2, "column": 28 },
        "trigger": "explicit"
    }));
    assert_eq!(neon_p2["action"]["kind"], "edit");

    let metrics = neon.metrics();
    assert!(
        metrics["speculative_drafts"].as_u64().unwrap() >= 2,
        "expected Speculative Edits prediction.content on Gemini Neon requests, got: {metrics}"
    );
    assert!(
        metrics["avg_kv_prefix_ratio"].as_f64().unwrap() >= 0.50,
        "expected high KV-cache prefix stability across consecutive keystrokes, got: {metrics}"
    );
}

#[test]
fn ux_e2e_online_rl_calibration_suppresses_noisy_suggestions() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let mut daemon = DaemonState::from_config(&cfg).unwrap();

    daemon.engine.did_open(
        "src/noisy.rs".into(),
        "rust".into(),
        "// TODO: noisy_probe\nfn idle() {}\n",
        1,
    );

    // Initially the noisy suggestion is shown; user repeatedly dismisses (Esc -> Rejected).
    let mut suppressed = false;
    for _ in 0..25 {
        let pred = daemon
            .engine
            .predict("src/noisy.rs", Position::new(0, 20), TriggerKind::Automatic)
            .unwrap();
        if matches!(pred.action, PredictionAction::Keep) {
            suppressed = true;
            break;
        }
        daemon.engine.record_feedback(&pred.id, FeedbackOutcome::Rejected);
    }
    assert!(suppressed, "online calibrator should suppress repeatedly rejected automatic suggestions");

    // Explicit trigger (user actively pressing Alt+\) MUST bypass the automatic confidence gate!
    let explicit = daemon
        .engine
        .predict("src/noisy.rs", Position::new(0, 20), TriggerKind::Explicit)
        .unwrap();
    assert!(
        matches!(explicit.action, PredictionAction::Edit { .. }),
        "explicit trigger must still surface suggestion even when automatic gate suppresses noise"
    );
}

#[test]
fn ux_e2e_pointerd_binary_stdio_protocol_with_real_copilot_sim() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let cfg_path = std::env::temp_dir().join(format!("pointer-e2e-{}.json", std::process::id()));
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let pointerd_bin = env!("CARGO_BIN_EXE_pointerd");
    let mut child = Command::new(pointerd_bin)
        .args(["--stdio", "--config", cfg_path.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn pointerd");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |req: Value| -> Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let init = send(json!({ "jsonrpc": "2.0", "id": 1, "method": "pointer/initialize", "params": {} }));
    assert_eq!(init["result"]["active_backend"], "copilot-sdk");

    send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "pointer/didOpen",
        "params": { "uri": "src/calc.rs", "language_id": "rust", "text": "let total = comp", "version": 1 }
    }));
    let pred = send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "pointer/predict",
        "params": { "uri": "src/calc.rs", "position": { "line": 0, "column": 16 }, "trigger": "explicit" }
    }));
    assert_eq!(pred["result"]["action"]["kind"], "edit");
    assert_eq!(pred["result"]["action"]["edits"][0]["new_text"], "ute_total(items);");

    let shut = send(json!({ "jsonrpc": "2.0", "id": 4, "method": "pointer/shutdown", "params": {} }));
    assert_eq!(shut["result"]["ok"], true);
    let _ = child.wait();
    let _ = std::fs::remove_file(&cfg_path);
}
