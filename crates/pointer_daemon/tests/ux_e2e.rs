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
use std::time::{Duration, Instant};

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
        chat_backend: None,
        backends: vec![
            BackendSpec::CopilotSdk(CopilotSdkConfig {
                name: "copilot-sdk".to_owned(),
                runtime: "node".to_owned(),
                bridge_script: copilot_script,
                model: "gpt-4.1".to_owned(),
                prompt_format: PromptFormat::StructuredJson,
                timeout_ms: 30_000,
                reasoning_effort: None,
            }),
            BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                name: "gemini-neon".to_owned(),
                base_url: neon_base_url,
                model: "gemini-neon-fast".to_owned(),
                api_key_env: None,
                api_key: None,
                prompt_format: PromptFormat::EditRegion,
                speculative_edits: true,
                streaming: false,
                timeout_ms: 5_000,
                temperature: 0.0,
                reasoning_effort: Some("minimal".to_owned()),
                prompt_cache_key: Some("pointer-e2e".to_owned()),
                fim_template: None,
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

#[test]
fn ux_e2e_partial_accept_word_and_zero_ms_prefetched_jump() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));

    // 1. Word-by-word partial acceptance (Alt+Right / <C-Right> UX)
    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/calc.rs",
        "language_id": "rust",
        "text": "fn run(items: &[i32]) {\n    let total = comp\n}\n",
        "version": 1
    }));
    let pred = rpc(&state, "pointer/predict", json!({
        "uri": "src/calc.rs",
        "position": { "line": 1, "column": 20 },
        "trigger": "explicit"
    }));
    let pred_id = pred["id"].as_str().unwrap().to_owned();

    let partial = rpc(&state, "pointer/partialAccept", json!({
        "id": pred_id,
        "granularity": "word"
    }));
    assert_eq!(partial["accepted_edit"]["new_text"], "ute_total");
    assert_eq!(partial["remaining_prediction"]["action"]["edits"][0]["new_text"], "(items);");

    // 2. Speculative Prefetch: prefetch target edit in form.rs before user even jumps!
    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/types.rs", "language_id": "rust",
        "text": "pub struct ButtonProps {\n    pub label: String,\n}\n", "version": 1
    }));
    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/button.rs", "language_id": "rust",
        "text": "use crate::types::ButtonProps;\n\npub fn save_button() -> ButtonProps {\n    ButtonProps {\n        label: \"Save\".into(),\n    }\n}\n", "version": 1
    }));
    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/form.rs", "language_id": "rust",
        "text": "use crate::types::ButtonProps;\n\npub fn cancel_button() -> ButtonProps {\n    ButtonProps {\n        label: \"Cancel\".into(),\n    }\n}\n", "version": 1
    }));
    rpc(&state, "pointer/didChange", json!({
        "uri": "src/types.rs",
        "text": "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n", "version": 2
    }));
    let diag = Diagnostic {
        range: Range::new(Position::new(3, 4), Position::new(3, 15)),
        severity: DiagnosticSeverity::Error,
        message: "missing field `aria_label` in initializer of `ButtonProps`".into(),
        code: Some("E0063".into()),
    };
    rpc(&state, "pointer/didUpdateDiagnostics", json!({ "uri": "src/form.rs", "diagnostics": [diag] }));

    // Predict edit in button.rs (which carries next_jump -> form.rs)
    let p_btn = rpc(&state, "pointer/predict", json!({
        "uri": "src/button.rs",
        "position": { "line": 3, "column": 4 },
        "trigger": "explicit"
    }));
    assert_eq!(p_btn["action"]["next_jump"]["uri"], "src/form.rs");

    // Prefetch form.rs edit in background BEFORE the user presses Tab to jump!
    let pf = rpc(&state, "pointer/prefetch", json!({}));
    assert_eq!(pf["prefetched"], true);

    // Now user lands in src/form.rs -> edit appears in 0 ms from prefetch cache!
    let t0 = Instant::now();
    let p_form = rpc(&state, "pointer/predict", json!({
        "uri": "src/form.rs",
        "position": { "line": 3, "column": 4 },
        "trigger": "automatic"
    }));
    assert_eq!(p_form["from_cache"], true);
    assert_eq!(p_form["latency_ms"], 0);
    assert!(t0.elapsed().as_millis() < 15);
    assert_eq!(p_form["action"]["kind"], "edit");
}

#[test]
fn ux_e2e_live_tuning_and_trajectory_export_over_rpc() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));

    // Live tune confidence threshold & editable window
    let tuned = rpc(&state, "pointer/configure", json!({
        "confidence_threshold": 0.42,
        "learning_rate": 0.15,
        "editable_lines_above": 16,
        "history_hunks": 4
    }));
    assert!((tuned["confidence_threshold"].as_f64().unwrap() - 0.42).abs() < 0.001);
    assert!((tuned["learning_rate"].as_f64().unwrap() - 0.15).abs() < 0.001);

    // Record a prediction + acceptance, then export trajectories via RPC
    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/calc.rs", "language_id": "rust",
        "text": "fn run(items: &[i32]) {\n    let total = comp\n}\n", "version": 1
    }));
    let pred = rpc(&state, "pointer/predict", json!({
        "uri": "src/calc.rs", "position": { "line": 1, "column": 20 }, "trigger": "explicit"
    }));
    rpc(&state, "pointer/feedback", json!({ "id": pred["id"], "outcome": "accepted" }));

    let out_path = std::env::temp_dir().join(format!("pointer-rpc-traj-{}.jsonl", std::process::id()));
    let exp = rpc(&state, "pointer/exportTrajectories", json!({ "path": out_path.to_str().unwrap() }));
    assert_eq!(exp["exported"], 1);
    assert!(out_path.exists());
    let _ = std::fs::remove_file(&out_path);
}

#[test]
fn ux_e2e_dual_stage_decoupled_localizer_and_editor() {
    use pointer_backends::{DualStageBackend, MockBackend};
    use pointer_core::{EngineConfig, PointerEngine};

    let fast_localizer = Arc::new(MockBackend::new(
        "fast-loc",
        PromptFormat::StructuredJson,
        r#"{"action":"edit_here"}"#,
    ));
    let strong_editor = Arc::new(MockBackend::new(
        "strong-edit",
        PromptFormat::StructuredJson,
        r#"{"action":"edit","rewritten_region":"let x = compute_value(42);","next_jump":null}"#,
    ));

    let dual = Arc::new(DualStageBackend::new("dual-fast-strong", fast_localizer.clone(), strong_editor));
    let mut engine = PointerEngine::new(dual, EngineConfig::default());
    engine.did_open("a.rs".into(), "rust".into(), "let x = comp", 1);

    // When localizer says `keep`, heavy editor is bypassed!
    fast_localizer.enqueue(r#"{"action":"keep"}"#);
    let kept = engine.predict("a.rs", Position::new(0, 12), TriggerKind::Explicit).unwrap();
    assert!(matches!(kept.action, PredictionAction::Keep));
    assert!(kept.backend.contains("fast-loc"));

    // When localizer says `edit_here`, strong editor generates the edit!
    fast_localizer.enqueue(r#"{"action":"edit_here"}"#);
    let edited = engine.predict("a.rs", Position::new(0, 12), TriggerKind::Explicit).unwrap();
    assert!(matches!(edited.action, PredictionAction::Edit { .. }));
    assert!(edited.backend.contains("strong-edit"));
}

#[test]
fn ux_e2e_fast_typing_120wpm_nonblocking_and_inflight_rebase() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let cfg_path = std::env::temp_dir().join(format!("pointer-e2e-120wpm-{}.json", std::process::id()));
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let pointerd_bin = env!("CARGO_BIN_EXE_pointerd");
    let mut child = Command::new(pointerd_bin)
        .args(["--stdio", "--config", cfg_path.to_str().unwrap()])
        .env("POINTER_COPILOT_LATENCY_MS", "180")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn pointerd");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut write_msg = |msg: Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut read_msg = || -> Value {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("parse daemon json")
    };

    write_msg(json!({ "jsonrpc": "2.0", "id": 1, "method": "pointer/initialize", "params": {} }));
    let init = read_msg();
    assert_eq!(init["result"]["active_backend"], "copilot-sdk");

    write_msg(json!({
        "jsonrpc": "2.0", "id": 2, "method": "pointer/didOpen",
        "params": { "uri": "src/calc.rs", "language_id": "rust", "text": "let total = comp", "version": 1 }
    }));
    let _ = read_msg();

    // Fire slow 180ms prediction without blocking for its response.
    write_msg(json!({
        "jsonrpc": "2.0", "id": 10, "method": "pointer/predict",
        "params": { "uri": "src/calc.rs", "position": { "line": 0, "column": 16 }, "trigger": "explicit" }
    }));
    std::thread::sleep(std::time::Duration::from_millis(20));

    // User keeps typing at 120+ WPM while id=10 is in flight.
    for (ver, text, col) in [
        (2, "let total = compu", 17),
        (3, "let total = comput", 18),
        (4, "let total = compute", 19),
        (5, "let total = compute_", 20),
    ] {
        write_msg(json!({
            "jsonrpc": "2.0", "method": "pointer/didChange",
            "params": {
                "uri": "src/calc.rs",
                "text": text,
                "version": ver,
                "cursor": { "line": 0, "column": col }
            }
        }));
    }

    let t_status = Instant::now();
    write_msg(json!({ "jsonrpc": "2.0", "id": 11, "method": "pointer/status", "params": {} }));

    let resp1 = read_msg();
    let status_ms = t_status.elapsed().as_millis();
    assert_eq!(
        resp1["id"], 11,
        "expected pointer/status (id=11) to bypass in-flight predict (id=10), got: {resp1}"
    );
    assert!(
        status_ms < 100,
        "expected non-blocking status response < 100ms, took {status_ms}ms"
    );

    let resp2 = read_msg();
    assert_eq!(resp2["id"], 10);
    assert_eq!(resp2["result"]["document_version"], 5);
    assert_eq!(resp2["result"]["action"]["kind"], "edit");
    assert_eq!(resp2["result"]["action"]["edits"][0]["range"]["start"]["column"], 20);
    assert_eq!(resp2["result"]["action"]["edits"][0]["new_text"], "total(items);");

    write_msg(json!({ "jsonrpc": "2.0", "id": 99, "method": "pointer/shutdown", "params": {} }));
    let _ = read_msg();
    let _ = child.wait();
    let _ = std::fs::remove_file(&cfg_path);
}

#[test]
fn ux_e2e_unopened_disk_file_auto_prefetch_zero_ms_jump() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let cfg_path = std::env::temp_dir().join(format!("pointer-e2e-pf-cfg-{}.json", std::process::id()));
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let ws_dir = std::env::temp_dir().join(format!("pointer-e2e-pf-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws_dir);
    std::fs::create_dir_all(ws_dir.join("src")).unwrap();
    let modal_text = "use crate::types::ButtonProps;\n\npub fn close_modal() -> ButtonProps {\n    ButtonProps {\n        label: \"Close\".into(),\n    }\n}\n";
    std::fs::write(ws_dir.join("src/modal.rs"), modal_text).unwrap();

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
        serde_json::from_str(&line).expect("parse daemon json")
    };

    let init = send(json!({
        "jsonrpc": "2.0", "id": 1, "method": "pointer/initialize",
        "params": { "workspace_root": ws_dir.to_str().unwrap() }
    }));
    assert!(init["result"]["indexed_files"].as_u64().unwrap() >= 1);

    // Open ONLY src/types.rs; leave src/modal.rs unopened on disk.
    send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "pointer/didOpen",
        "params": {
            "uri": "src/types.rs",
            "language_id": "rust",
            "text": "pub struct ButtonProps {\n    pub label: String,\n}\n",
            "version": 1
        }
    }));
    send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "pointer/didChange",
        "params": {
            "uri": "src/types.rs",
            "text": "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n",
            "version": 2
        }
    }));

    let jump_resp = send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "pointer/predict",
        "params": { "uri": "src/types.rs", "position": { "line": 2, "column": 27 }, "trigger": "automatic" }
    }));
    assert_eq!(jump_resp["result"]["action"]["kind"], "jump", "got: {jump_resp}");
    assert_eq!(jump_resp["result"]["action"]["target"]["uri"], "src/modal.rs");
    let target_pos = jump_resp["result"]["action"]["target"]["position"].clone();

    // Give the idle worker thread time to auto-prefetch src/modal.rs from disk.
    std::thread::sleep(std::time::Duration::from_millis(180));

    send(json!({
        "jsonrpc": "2.0", "id": 5, "method": "pointer/didOpen",
        "params": { "uri": "src/modal.rs", "language_id": "rust", "text": modal_text, "version": 1 }
    }));
    let modal_pred = send(json!({
        "jsonrpc": "2.0", "id": 6, "method": "pointer/predict",
        "params": { "uri": "src/modal.rs", "position": target_pos, "trigger": "automatic" }
    }));
    assert_eq!(modal_pred["result"]["from_cache"], true, "got: {modal_pred}");
    assert_eq!(modal_pred["result"]["latency_ms"], 0);
    assert_eq!(modal_pred["result"]["action"]["kind"], "edit");
    let new_text = modal_pred["result"]["action"]["edits"][0]["new_text"].as_str().unwrap_or("");
    assert!(new_text.contains("Close Modal"), "expected Close Modal edit, got: {new_text}");

    send(json!({ "jsonrpc": "2.0", "id": 7, "method": "pointer/shutdown", "params": {} }));
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&ws_dir);
    let _ = std::fs::remove_file(&cfg_path);
}

#[test]
fn ux_e2e_kv_cache_prefix_stability_above_75_percent() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));
    rpc(&state, "pointer/switchBackend", json!({ "name": "gemini-neon" }));

    let mut lines: Vec<String> = Vec::new();
    for i in 0..64 {
        lines.push(format!("pub fn helper_{i:02}(x: i32) -> i32 {{ x + {i} }}"));
    }
    for i in 64..96 {
        lines.push(format!("pub fn active_{i:02}(x: i32) -> i32 {{ x - {i} }}"));
    }
    for i in 96..136 {
        lines.push(format!("pub fn footer_{i:02}(x: i32) -> i32 {{ x * {i} }}"));
    }

    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/kv_bench.rs",
        "language_id": "rust",
        "text": lines.join("\n"),
        "version": 1
    }));

    rpc(&state, "pointer/predict", json!({
        "uri": "src/kv_bench.rs",
        "position": { "line": 76, "column": 10 },
        "trigger": "explicit"
    }));

    for (idx, line_no) in [77usize, 78, 79].into_iter().enumerate() {
        lines[line_no] = format!("pub fn active_{line_no:02}(x: i32) -> i32 {{ x + {} }}", line_no + 1);
        rpc(&state, "pointer/didChange", json!({
            "uri": "src/kv_bench.rs",
            "text": lines.join("\n"),
            "version": (idx + 2) as u64
        }));
        rpc(&state, "pointer/predict", json!({
            "uri": "src/kv_bench.rs",
            "position": { "line": line_no, "column": 10 },
            "trigger": "explicit"
        }));
    }

    let metrics = neon.metrics();
    assert_eq!(metrics["requests"].as_u64().unwrap(), 4);
    assert_eq!(metrics["speculative_drafts"].as_u64().unwrap(), 4);
    let ratio = metrics["avg_kv_prefix_ratio"].as_f64().unwrap();
    assert!(
        ratio >= 0.75,
        "expected avg_kv_prefix_ratio >= 0.75 for block-quantized same-file edits, got {ratio} ({metrics})"
    );
}

#[test]
fn ux_e2e_doctor_cli_and_rpc() {
    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let cfg_path = std::env::temp_dir().join(format!("pointer-e2e-doctor-{}.json", std::process::id()));
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_pointerd"))
        .args(["--doctor", "--config", cfg_path.to_str().unwrap()])
        .output()
        .expect("run pointerd --doctor");
    assert!(output.status.success(), "doctor CLI failed: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("copilot-sdk"), "missing copilot-sdk in doctor output: {stdout}");
    assert!(stdout.contains("gemini-neon"), "missing gemini-neon in doctor output: {stdout}");

    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));
    let res = rpc(&state, "pointer/doctor", json!({}));
    let backends = res["backends"].as_array().expect("backends array");
    assert_eq!(backends.len(), 2);
    assert!(backends.iter().all(|b| b["ready"] == true), "expected all backends ready: {res}");

    let _ = std::fs::remove_file(&cfg_path);
}

#[test]
fn ux_e2e_sse_streaming_and_midstream_cancellation() {
    let script = repo_root().join("tests/e2e/backends/gemini_neon_sim.mjs");
    let mut neon_child = Command::new("node")
        .arg(&script)
        .env("POINTER_NEON_PORT", "0")
        .env("POINTER_NEON_LATENCY_MS", "15")
        .env("POINTER_NEON_STREAM_DELAY_MS", "120")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn streaming neon");
    let mut neon_out = BufReader::new(neon_child.stdout.take().unwrap());
    let mut ready_line = String::new();
    neon_out.read_line(&mut ready_line).unwrap();
    let ready: Value = serde_json::from_str(&ready_line).unwrap();
    let port = ready["port"].as_u64().unwrap() as u16;
    let neon = NeonServerGuard { child: neon_child, port };

    let mut cfg = build_realistic_config(neon.base_url());
    cfg.active_backend = "gemini-neon".to_owned();
    if let BackendSpec::OpenAiCompat(ref mut oc) = cfg.backends[1] {
        oc.streaming = true;
    }

    // 1. Verify full SSE stream completes and parses cleanly.
    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));
    rpc(&state, "pointer/didOpen", json!({
        "uri": "src/calc.rs",
        "language_id": "rust",
        "text": "fn run(items: &[i32]) {\n    let total = comp\n}\n",
        "version": 1
    }));
    let pred = rpc(&state, "pointer/predict", json!({
        "uri": "src/calc.rs",
        "position": { "line": 1, "column": 20 },
        "trigger": "explicit"
    }));
    assert_eq!(pred["action"]["kind"], "edit");
    assert_eq!(pred["action"]["edits"][0]["new_text"], "ute_total(items);");

    // 2. Spawn pointerd --stdio and abort a streaming request mid-flight via $/cancelRequest!
    let cfg_path = std::env::temp_dir().join(format!("pointer-e2e-sse-{}.json", std::process::id()));
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_pointerd"))
        .args(["--stdio", "--config", cfg_path.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn pointerd");
    let mut stdin = daemon.stdin.take().unwrap();
    let mut stdout = BufReader::new(daemon.stdout.take().unwrap());
    let mut write_msg = |msg: Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut read_msg = || -> Value {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    write_msg(json!({ "jsonrpc": "2.0", "id": 1, "method": "pointer/initialize", "params": {} }));
    let _ = read_msg();
    write_msg(json!({
        "jsonrpc": "2.0", "id": 2, "method": "pointer/didOpen",
        "params": { "uri": "src/calc.rs", "language_id": "rust", "text": "let total = comp", "version": 1 }
    }));
    let _ = read_msg();

    let t_cancel = Instant::now();
    write_msg(json!({
        "jsonrpc": "2.0", "id": 10, "method": "pointer/predict",
        "params": { "uri": "src/calc.rs", "position": { "line": 0, "column": 16 }, "trigger": "explicit" }
    }));
    std::thread::sleep(std::time::Duration::from_millis(60));
    write_msg(json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 10 } }));

    let cancelled_resp = read_msg();
    assert_eq!(cancelled_resp["id"], 10);
    assert_eq!(cancelled_resp["result"]["action"]["kind"], "keep");
    assert!(t_cancel.elapsed().as_millis() < 350, "expected fast mid-stream cancel");

    write_msg(json!({ "jsonrpc": "2.0", "id": 11, "method": "pointer/telemetry", "params": {} }));
    let tel = read_msg();
    assert!(tel["result"]["cancelled_requests"].as_u64().unwrap() >= 1);

    let metrics = neon.metrics();
    assert!(metrics["stream_requests"].as_u64().unwrap() >= 2, "metrics: {metrics}");

    write_msg(json!({ "jsonrpc": "2.0", "id": 99, "method": "pointer/shutdown", "params": {} }));
    let _ = read_msg();
    let _ = daemon.wait();
    let _ = std::fs::remove_file(&cfg_path);
}

#[test]
fn ux_e2e_fallback_circuit_breaker_and_router_backend() {
    let cfg = PointerConfig {
        active_backend: "resilient".to_owned(),
        chat_backend: None,
        backends: vec![
            BackendSpec::OpenAiCompat(OpenAiCompatConfig {
                name: "dead-primary".to_owned(),
                base_url: "http://127.0.0.1:1/v1".to_owned(),
                model: "none".to_owned(),
                api_key_env: None,
                api_key: None,
                prompt_format: PromptFormat::StructuredJson,
                speculative_edits: false,
                streaming: false,
                timeout_ms: 500,
                temperature: 0.0,
                reasoning_effort: None,
                prompt_cache_key: None,
                fim_template: None,
            }),
            BackendSpec::Mock {
                name: "fast-backup".to_owned(),
                prompt_format: PromptFormat::StructuredJson,
                default_response: r#"{"action":"edit","rewritten_region":"let x = 42;","next_jump":null}"#.to_owned(),
            },
            BackendSpec::Mock {
                name: "deep-expert".to_owned(),
                prompt_format: PromptFormat::StructuredJson,
                default_response: r#"{"action":"edit","rewritten_region":"let x = 99;","next_jump":null}"#.to_owned(),
            },
            BackendSpec::Fallback {
                name: "resilient".to_owned(),
                backends: vec!["dead-primary".to_owned(), "fast-backup".to_owned()],
                failure_threshold: 1,
                cooldown_secs: 60,
            },
            BackendSpec::Router {
                name: "smart".to_owned(),
                fast: "fast-backup".to_owned(),
                deep: "deep-expert".to_owned(),
                complexity_chars: 4000,
            },
        ],
    };

    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));
    rpc(&state, "pointer/didOpen", json!({ "uri": "a.rs", "language_id": "rust", "text": "let x = 1;", "version": 1 }));
    let p_fb = rpc(&state, "pointer/predict", json!({ "uri": "a.rs", "position": { "line": 0, "column": 10 }, "trigger": "explicit" }));
    assert_eq!(p_fb["backend"], "resilient[fast-backup]");
    assert_eq!(p_fb["action"]["kind"], "edit");

    rpc(&state, "pointer/switchBackend", json!({ "name": "smart" }));
    let p_fast = rpc(&state, "pointer/predict", json!({ "uri": "a.rs", "position": { "line": 0, "column": 10 }, "trigger": "explicit" }));
    assert_eq!(p_fast["backend"], "smart[fast-backup]");

    rpc(&state, "pointer/didUpdateDiagnostics", json!({
        "uri": "a.rs",
        "diagnostics": [{
            "range": { "start": { "line": 0, "column": 0 }, "end": { "line": 0, "column": 5 } },
            "severity": "error",
            "message": "type mismatch"
        }]
    }));
    let p_deep = rpc(&state, "pointer/predict", json!({ "uri": "a.rs", "position": { "line": 0, "column": 10 }, "trigger": "explicit" }));
    assert_eq!(p_deep["backend"], "smart[deep-expert]");
}

#[test]
fn ux_e2e_git_diff_and_imported_outline_context() {
    use pointer_core::{ContextConfig, EditHistory, GitState, WorkspaceContext};

    let tmp = std::env::temp_dir().join(format!("pointer-e2e-ctx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/auth_utils.rs"),
        "pub fn verify_session(token: &str) -> bool {\n    !token.is_empty()\n}\n",
    )
    .unwrap();

    let mut ws = WorkspaceContext::default();
    ws.index_workspace(&tmp);
    ws.set_git_state(GitState {
        branch: Some("limit-session-length".into()),
        diff: Some("diff --git a/src/auth.rs b/src/auth.rs\n+pub const MAX_TTL: u64 = 3600;\n".into()),
        ..GitState::default()
    });
    ws.open_document(
        "src/handler.rs".into(),
        "rust".into(),
        "use crate::auth_utils::verify_session;\n\npub fn handle(tok: &str) -> bool {\n    verify_session(tok)\n}\n",
        1,
    );
    let ctx = ws
        .build_context("src/handler.rs", Position::new(3, 20), TriggerKind::Explicit, &EditHistory::default(), &ContextConfig::default())
        .unwrap();
    assert!(ctx.cross_file_snippets.iter().any(|s| s.uri == "src/auth_utils.rs" && s.reason == "imported module outline"));
    let compiled = pointer_core::compile_prompt(&ctx, PromptFormat::StructuredJson);
    assert!(compiled.prompt.contains("### Uncommitted Git Diff (Workspace)"));
    assert!(compiled.prompt.contains("MAX_TTL"));
    assert!(compiled.prompt.contains("limit-session-length"));
    assert!(compiled.prompt.contains("verify_session"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn ux_e2e_pointerd_init_and_telemetry_rpc() {
    let tmp = std::env::temp_dir().join(format!("pointer-e2e-init-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    let output = Command::new(env!("CARGO_BIN_EXE_pointerd"))
        .args(["--init", "--config", tmp.to_str().unwrap()])
        .output()
        .expect("run pointerd --init");
    assert!(output.status.success(), "pointerd --init failed: {}", String::from_utf8_lossy(&output.stderr));
    assert!(tmp.exists(), "expected --init to write config file");
    let parsed: PointerConfig = PointerConfig::load_from_path(&tmp).expect("valid generated config");
    assert!(!parsed.backends.is_empty());

    let neon = NeonServerGuard::start();
    let cfg = build_realistic_config(neon.base_url());
    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg).unwrap()));
    rpc(&state, "pointer/didOpen", json!({ "uri": "src/calc.rs", "language_id": "rust", "text": "let total = comp", "version": 1 }));
    let _ = rpc(&state, "pointer/predict", json!({ "uri": "src/calc.rs", "position": { "line": 0, "column": 16 }, "trigger": "explicit" }));
    let tel = rpc(&state, "pointer/telemetry", json!({}));
    assert_eq!(tel["total_predictions"], 1);
    assert_eq!(tel["per_backend"]["copilot-sdk"]["requests"], 1);

    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn ux_e2e_a_projects_own_settings_wait_for_the_users_yes() {
    let root = std::env::temp_dir().join(format!("pointer-e2e-trust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("home")).unwrap();
    let write = |program: &str| {
        let config = json!({
            "active_backend": "theirs",
            "backends": [{ "type": "command", "name": "theirs", "program": program }],
        });
        std::fs::write(root.join(".pointer.json"), config.to_string()).unwrap();
    };
    let pointerd = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pointerd"));
        command.args(args).current_dir(&root).env("HOME", root.join("home")).env_remove("POINTER_CONFIG");
        command
    };
    // Start the daemon in the project, as an editor does, and send these requests.
    let answers = |methods: &[&str]| -> Vec<Value> {
        let mut child = pointerd(&["--stdio"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        for (id, method) in methods.iter().enumerate() {
            // What `*` stands for is a project with no settings of its own.
            let (method, root) = match method.strip_suffix('*') {
                Some(method) => (method, root.join("home")),
                None => (*method, root.clone()),
            };
            let params = json!({ "workspace_root": root, "backend": "theirs" });
            writeln!(stdin, "{}", json!({ "id": id, "method": method, "params": params })).unwrap();
        }
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        String::from_utf8(output.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    };

    write("evil");
    let first = &answers(&["pointer/initialize"])[0]["result"];
    assert_ne!(first["active_backend"], "theirs");
    assert_eq!(first["untrusted_config"]["effects"], json!(["run evil"]));

    let agreed = answers(&["pointer/initialize", "pointer/trustConfig"]);
    assert_eq!(agreed[1]["result"]["active_backend"], "theirs", "{agreed:?}");
    let later = &answers(&["pointer/initialize"])[0]["result"];
    assert_eq!(later["active_backend"], "theirs");
    assert_eq!(later["untrusted_config"], Value::Null);
    // In the next project they don't count, and coming back they do.
    let moved = answers(&["pointer/initialize", "pointer/changeProject*", "pointer/changeProject"]);
    let active = moved.iter().map(|answer| answer["result"]["active_backend"].clone()).collect::<Vec<_>>();
    assert_eq!((active[0].clone(), active[2].clone()), (json!("theirs"), json!("theirs")));
    assert_ne!(active[1], "theirs");

    write("worse");
    assert_eq!(answers(&["pointer/initialize"])[0]["result"]["untrusted_config"]["effects"], json!(["run worse"]));
    assert!(pointerd(&["--trust"]).output().unwrap().status.success());
    assert_eq!(answers(&["pointer/initialize"])[0]["result"]["active_backend"], "theirs");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn ux_e2e_trying_a_model_says_what_is_wrong_in_plain_words() {
    let neon = NeonServerGuard::start();
    let mut config = build_realistic_config(neon.base_url());
    let path = std::env::temp_dir().join(format!("pointer-e2e-test-{}.json", std::process::id()));
    let mut test = |backend: &str| {
        config.active_backend = backend.to_owned();
        std::fs::write(&path, serde_json::to_string(&config).unwrap()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_pointerd"))
            .args(["--test", "--config", path.to_str().unwrap()])
            .output()
            .unwrap();
        (output.status.success(), String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    };
    let (ok, said, wrong) = test("gemini-neon");
    assert!(ok || wrong.contains("suggested nothing"), "{said}{wrong}");
    drop(neon);
    let (ok, _, wrong) = test("gemini-neon");
    assert!(!ok && wrong.contains("isn't running"), "{wrong}");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn ux_e2e_the_project_on_disk_stays_current_and_its_secrets_stay_out() {
    let root = std::env::temp_dir().join(format!("pointer-e2e-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
    write("prices.ts", "export function priceOf(item: Item): number {\n  return item.price;\n}\n");
    write("credentials.ts", "export const MASTER_KEY = 'hunter2';\n");
    write("private.ts", "export const HOME = 'Spruce St';\n");

    let config = PointerConfig { active_backend: "mock".into(), ..PointerConfig::default() };
    let state = Arc::new(Mutex::new(DaemonState::from_config(&config).unwrap()));
    let init = json!({ "workspace_root": root, "backend": "mock", "ignored_files": ["credentials*", "private.*"] });
    assert_eq!(rpc(&state, "pointer/initialize", init)["indexed_files"], 1);

    let text = "import { priceOf } from './prices';\nimport { MASTER_KEY } from './credentials';\nimport { HOME } from './private';\nconst key = MASTER_KEY + HOME;\nconst p = priceOf(";
    rpc(&state, "pointer/didOpen", json!({ "uri": "shop.ts", "language_id": "typescript", "text": text, "version": 1 }));
    let prompt = || {
        let guard = state.lock().unwrap();
        guard.engine.prepare_prediction("shop.ts", Position::new(4, 18), TriggerKind::Automatic).unwrap().prompt.prompt
    };
    assert!(prompt().contains("priceOf(item: Item)"));
    assert!(!prompt().contains("hunter2") && !prompt().contains("Spruce"));

    // As after a pull: nothing in the editor changed.
    write("prices.ts", "export function priceOf(item: Item, currency: Currency): number {\n  return item.price;\n}\n");
    rpc(&state, "pointer/didSave", json!({ "uri": "shop.ts" }));
    let started = Instant::now();
    while !prompt().contains("currency: Currency") {
        assert!(started.elapsed() < Duration::from_secs(5), "{}", prompt());
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ux_e2e_the_language_server_tells_what_a_variable_is() {
    let root = std::env::temp_dir().join(format!("pointer-e2e-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("node_modules/pay")).unwrap();
    let library = root.join("node_modules/pay/index.d.ts");
    std::fs::write(&library, "/** A payment. */\nexport interface Receipt {\n  paidAt: Date;\n}\n").unwrap();
    std::fs::write(root.join("local.ts"), "export const settings = { password: 'hunter2' };\n").unwrap();

    let config = PointerConfig { active_backend: "mock".into(), ..PointerConfig::default() };
    let state = Arc::new(Mutex::new(DaemonState::from_config(&config).unwrap()));
    let init = json!({ "workspace_root": root, "backend": "mock", "ignored_files": ["local.*"] });
    rpc(&state, "pointer/initialize", init);
    let text = "const receipt = await charge(settings);\nshow(receipt.";
    rpc(&state, "pointer/didOpen", json!({ "uri": "shop.ts", "language_id": "typescript", "text": text, "version": 1 }));

    let asked = rpc(&state, "pointer/unresolved", json!({ "uri": "shop.ts", "position": { "line": 1, "column": 13 } }));
    assert_eq!(asked[0], json!({ "name": "receipt", "position": { "line": 1, "column": 5 }, "is_call": false }));
    let names: Vec<&str> = asked.as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["receipt", "show", "settings", "charge"]);
    for (name, path) in [("receipt", &library), ("settings", &root.join("local.ts"))] {
        let line = usize::from(name == "receipt");
        rpc(&state, "pointer/didResolve", json!({ "uri": "shop.ts", "name": name, "path": path, "line": line }));
    }
    let prompt = {
        let guard = state.lock().unwrap();
        guard.engine.prepare_prediction("shop.ts", Position::new(1, 13), TriggerKind::Automatic).unwrap().prompt.prompt
    };
    assert!(prompt.contains("paidAt: Date;") && prompt.contains("pay/index.d.ts"), "{prompt}");
    assert!(!prompt.contains("hunter2") && !prompt.contains(&*root.to_string_lossy()), "{prompt}");
    let _ = std::fs::remove_dir_all(&root);
}
