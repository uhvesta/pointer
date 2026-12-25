//! Backend readiness inspector for `pointerd --doctor` and `pointer/doctor`.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pointer_backends::{BackendSpec, PointerConfig, Provider, retirement_notice};
use pointer_core::{
    EngineConfig, PointerEngine, Position, PredictionAction, PredictionBackend, PromptFormat, TriggerKind,
};
use serde::{Deserialize, Serialize};

/// Health status of a single configured backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendHealth {
    pub name: String,
    pub kind: String,
    pub active: bool,
    pub ready: bool,
    pub detail: String,
}

/// Inspect every backend in `config` without making expensive LLM inference calls.
pub fn run_doctor(config: &PointerConfig, active_name: &str) -> Vec<BackendHealth> {
    let mut specs = config.backends.clone();
    if specs.iter().all(|spec| spec.name() != active_name) {
        specs.extend(config.spec(active_name));
    }
    let mut out = Vec::with_capacity(specs.len());
    for spec in &specs {
        let name = spec.name().to_owned();
        let active = name == active_name;
        let (kind, ready, detail) = match spec {
            BackendSpec::CopilotSdk(c) => {
                let runtime_ok = command_exists(&c.runtime);
                let script_path = Path::new(&c.bridge_script);
                let script_ok = script_path.exists();
                let needs_npm = script_path
                    .parent()
                    .is_some_and(|p| p.join("package.json").exists() && !p.join("node_modules").exists());
                if !runtime_ok {
                    ("copilot_sdk", false, format!("runtime `{}` not found on PATH", c.runtime))
                } else if !script_ok {
                    ("copilot_sdk", false, format!("bridge script missing: {}", c.bridge_script))
                } else if needs_npm {
                    (
                        "copilot_sdk",
                        false,
                        format!(
                            "bridge found, run `cd {} && npm install`",
                            script_path.parent().map_or(".", |p| p.to_str().unwrap_or("."))
                        ),
                    )
                } else {
                    ("copilot_sdk", true, format!("ready ({} {} · model {})", c.runtime, c.bridge_script, c.model))
                }
            }
            BackendSpec::Ollama(c) => {
                let (ok, msg) = tcp_probe_url(&c.base_url);
                ("ollama", ok, format!("{msg} (model {})", c.model))
            }
            BackendSpec::OpenAiCompat(c) => {
                let (ok, msg) = check_http_or_key(&c.base_url, c.api_key.as_deref(), c.api_key_env.as_deref());
                ("open_ai_compat", ok, format!("{msg} (model {})", c.model))
            }
            BackendSpec::Gemini(c) => {
                let (ok, msg) = check_http_or_key(&c.base_url, c.api_key.as_deref(), c.api_key_env.as_deref());
                ("gemini", ok, format!("{msg} (model {})", c.model))
            }
            BackendSpec::Anthropic(c) => {
                let (ok, msg) = check_http_or_key(&c.base_url, c.api_key.as_deref(), c.api_key_env.as_deref());
                ("anthropic", ok, format!("{msg} (model {})", c.model))
            }
            BackendSpec::Command(c) => {
                let ok = command_exists(&c.program) || Path::new(&c.program).exists();
                let msg = if ok {
                    format!("executable `{}` found", c.program)
                } else {
                    format!("executable `{}` not found", c.program)
                };
                ("command", ok, msg)
            }
            BackendSpec::DualStage { localizer, editor, .. } => {
                let has_loc = config.spec(localizer).is_some();
                let has_ed = config.spec(editor).is_some();
                let ok = has_loc && has_ed;
                let msg = if ok {
                    format!("localizer `{localizer}` -> editor `{editor}`")
                } else {
                    format!("missing stage(s): localizer={has_loc}, editor={has_ed}")
                };
                ("dual_stage", ok, msg)
            }
            BackendSpec::Fallback { backends: members, .. } => {
                let existing: Vec<&str> = members
                    .iter()
                    .filter(|m| config.spec(m).is_some())
                    .map(String::as_str)
                    .collect();
                let all_present = existing.len() == members.len() && !members.is_empty();
                let msg = if all_present {
                    format!("chain [{}]", members.join(" -> "))
                } else {
                    format!("missing member(s) in [{}]", members.join(", "))
                };
                ("fallback", all_present, msg)
            }
            BackendSpec::Router { fast, deep, complexity_chars, .. } => {
                let has_fast = config.spec(fast).is_some();
                let has_deep = config.spec(deep).is_some();
                let ok = has_fast && has_deep;
                let msg = if ok {
                    format!("fast `{fast}` / deep `{deep}` (threshold {complexity_chars} chars)")
                } else {
                    format!("missing route(s): fast={has_fast}, deep={has_deep}")
                };
                ("router", ok, msg)
            }
            BackendSpec::Mock { .. } => ("mock", true, "ready (in-process test backend)".to_owned()),
        };
        let model = match spec {
            BackendSpec::OpenAiCompat(c) => Some(&c.model),
            BackendSpec::Anthropic(c) => Some(&c.model),
            BackendSpec::Gemini(c) => Some(&c.model),
            _ => None,
        };
        let detail = match model.and_then(|m| retirement_notice(m)) {
            Some(notice) => format!("{detail}. This model {notice}"),
            None => detail,
        };
        out.push(BackendHealth {
            name,
            kind: kind.to_owned(),
            active,
            ready,
            detail,
        });
    }
    // A chain works as soon as one of its members does.
    for spec in &config.backends {
        let BackendSpec::Fallback { name, backends: members, .. } = spec else { continue };
        let is_ready = |member: &String| out.iter().any(|h| h.name == *member && h.ready);
        let any_ready = members.iter().any(is_ready);
        if let Some(chain) = out.iter_mut().find(|h| h.name == *name && h.ready) {
            chain.ready = any_ready;
            if !any_ready {
                chain.detail.push_str(", none of which is ready");
            }
        }
    }
    out
}

/// What came of asking a model for one small completion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    pub ok: bool,
    pub backend: String,
    pub latency_ms: u64,
    /// What went wrong, for a person to read.
    pub problem: Option<String>,
    /// The error as it came.
    pub detail: Option<String>,
}

/// Ask `backend` for a real, tiny completion, the way typing does.
pub fn test_backend(backend: &Arc<dyn PredictionBackend>) -> TestResult {
    let mut engine = PointerEngine::new(Arc::clone(backend), EngineConfig::default());
    engine.did_open("add.py".into(), "python".into(), "def add(a, b):\n    return ", 1);
    let started = Instant::now();
    let outcome = engine.predict("add.py", Position::new(1, 11), TriggerKind::Explicit);
    let result = TestResult {
        ok: true,
        backend: backend.name().to_owned(),
        latency_ms: started.elapsed().as_millis() as u64,
        problem: None,
        detail: None,
    };
    match outcome {
        Ok(prediction) if prediction.action != PredictionAction::Keep => result,
        Ok(_) => TestResult {
            ok: false,
            problem: Some("The model answered, but suggested nothing for a simple test. Another model or prompt_format may do better.".into()),
            ..result
        },
        Err(error) => {
            let detail = format!("{error:#}");
            TestResult { ok: false, problem: Some(explain(&detail).to_owned()), detail: Some(detail), ..result }
        }
    }
}

/// Say what to do about a model error, in words that don't take knowing how pointer works.
pub fn explain(error: &str) -> &'static str {
    let has = |parts: &[&str]| parts.iter().any(|part| error.contains(part));
    if has(&["only completes code"]) {
        "This model only completes code. Choose another one to talk with, or type the goal yourself."
    } else if has(&["not installed", "Cannot find package"]) {
        "GitHub Copilot needs its SDK. Run `npm install` in tools/copilot-bridge of your Pointer checkout."
    } else if has(&["Not authenticated", "No GitHub OAuth token"]) {
        "You aren't signed in to GitHub Copilot on this computer. Run `gh auth login` in a terminal, or `/login` in Copilot CLI."
    } else if has(&["is not set", "no API key"]) {
        "Pointer has no key for this model yet."
    } else if has(&["answered 401", "answered 403"]) {
        "The model's provider refused the API key."
    } else if has(&["answered 429"]) {
        "The model's provider says there were too many requests, or that the account is out of credit."
    } else if has(&["answered 404"]) {
        "The server doesn't know this model. It may have been retired, or not be downloaded yet."
    } else if has(&["certificate"]) {
        "This computer doesn't trust the certificate that came back. A company network may need its own installed."
    } else if has(&["refused", "Connection", "connection"]) {
        "The model's server isn't running, or can't be reached."
    } else if has(&["timeout", "timed out", "did not answer within"]) {
        "The model took too long to answer."
    } else if has(&["dns", "resolve", "lookup"]) {
        "The model's server can't be found. Is this computer online?"
    } else if has(&["failed to spawn"]) {
        "A program that this model needs isn't installed."
    } else {
        "The model couldn't be used."
    }
}

/// A reachable port is not enough to choose a local server by: check what it serves.
fn serves_the_right_model(config: &PointerConfig, name: &str) -> bool {
    config.backends.iter().find(|b| b.name() == name).is_none_or(|spec| match spec {
        BackendSpec::OpenAiCompat(c) if is_local_url(&c.base_url) => {
            served_models(&c.base_url).is_some_and(|models| {
                // Zeta's prompt means nothing to another model.
                c.prompt_format != PromptFormat::Zeta2_1 || models.contains(&c.model)
            })
        }
        _ => true,
    })
}

/// Probe the local environment and generate a zero-friction `PointerConfig` for `pointerd --init`.
pub fn generate_init_config() -> (PointerConfig, String) {
    let mut cfg = PointerConfig::default();
    let probe = run_doctor(&cfg, &cfg.active_backend);

    let ready_names: Vec<String> = probe
        .iter()
        .filter(|h| h.ready && h.kind != "mock" && serves_the_right_model(&cfg, &h.name))
        .map(|h| h.name.clone())
        .collect();

    let preferred_order = [
        // A local model first: it is quickest, free, and the code stays on this machine.
        "zeta",
        "llamacpp",
        "claude-haiku",
        "openai",
        "gemini-flash",
        "copilot-sdk",
        "ollama-qwen",
    ];
    let mut fallback_chain = Vec::new();
    for name in preferred_order {
        if ready_names.iter().any(|r| r == name) {
            fallback_chain.push(name.to_owned());
        }
    }

    let chosen_active = if !fallback_chain.is_empty() {
        cfg.backends.push(BackendSpec::Fallback {
            name: "resilient-auto".to_owned(),
            backends: fallback_chain.clone(),
            failure_threshold: 3,
            cooldown_secs: 30,
        });
        "resilient-auto".to_owned()
    } else {
        "copilot-sdk".to_owned()
    };
    cfg.active_backend = chosen_active.clone();

    let summary = if fallback_chain.is_empty() {
        "No live API keys, local servers, or installed Copilot SDK detected yet; defaulted active_backend to `copilot-sdk`.".to_owned()
    } else {
        format!(
            "Detected {} ready backend(s): [{}]. Set active_backend to `{chosen_active}`.",
            fallback_chain.len(),
            fallback_chain.join(" -> ")
        )
    };
    (cfg, summary)
}

/// Format a doctor report as a readable terminal table.
pub fn format_doctor_table(report: &[BackendHealth]) -> String {
    let mut out = String::from("Pointer Backend Doctor\n");
    out.push_str("----------------------\n");
    for item in report {
        let marker = if item.ready { "OK  " } else { "WARN" };
        let active = if item.active { " [active]" } else { "" };
        out.push_str(&format!(
            "[{marker}] {} ({}){active}: {}\n",
            item.name, item.kind, item.detail
        ));
    }
    out
}

/// Every model that can be used now, by the name to choose it by.
pub fn format_models(providers: &[Provider]) -> String {
    let mut out = String::new();
    for Provider { label, models, problem, .. } in providers {
        out.push_str(&format!("{label}\n"));
        for model in models {
            let note = model.note.as_ref().map(|note| format!(", {note}")).unwrap_or_default();
            out.push_str(&format!("  {}  ({}{note})\n", model.backend, model.label));
        }
        if let Some(problem) = problem {
            out.push_str(&format!("  {}\n  {problem}\n", explain(problem)));
        }
    }
    if providers.is_empty() {
        out.push_str("No provider has a model that can be used yet.\n");
    }
    out
}

fn check_http_or_key(base_url: &str, api_key: Option<&str>, api_key_env: Option<&str>) -> (bool, String) {
    if is_local_url(base_url) {
        return tcp_probe_url(base_url);
    }
    if api_key.is_some_and(|k| !k.is_empty()) {
        return (true, "inline API key configured".to_owned());
    }
    if let Some(env_var) = api_key_env {
        if std::env::var(env_var).is_ok_and(|v| !v.is_empty()) {
            (true, format!("env `{env_var}` is set"))
        } else {
            (false, format!("env `{env_var}` is not set"))
        }
    } else {
        (true, format!("endpoint {base_url} (no API key required)"))
    }
}

/// What `GET {base_url}/models` answers, when an OpenAI-compatible server is behind it. Ports like
/// 8080 are as likely to be someone's web app.
fn served_models(base_url: &str) -> Option<String> {
    let (authority, path) = base_url.strip_prefix("http://")?.split_once('/')?;
    let addr = authority.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(1_000))).ok()?;
    let path = path.trim_end_matches('/');
    let request = format!("GET /{path}/models HTTP/1.0\r\nHost: {authority}\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = Vec::new();
    stream.take(64 * 1024).read_to_end(&mut answer).ok()?;
    let answer = String::from_utf8_lossy(&answer).into_owned();
    let ok = answer.split(' ').nth(1) == Some("200") && answer.contains("\"data\"");
    ok.then_some(answer)
}

fn is_local_url(url: &str) -> bool {
    let host_part = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or("");
    host_part.starts_with("127.0.0.1")
        || host_part.starts_with("localhost")
        || host_part.starts_with("[::1]")
}

fn tcp_probe_url(url: &str) -> (bool, String) {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let authority = rest.split('/').next().unwrap_or("");
    let default_port = if scheme == "https" { 443 } else { 80 };
    let target = if authority.contains(':') && !authority.ends_with(']') {
        authority.to_owned()
    } else {
        format!("{authority}:{default_port}")
    };

    let Ok(mut addrs) = target.to_socket_addrs() else {
        return (false, format!("could not resolve `{target}`"));
    };
    let Some(addr) = addrs.next() else {
        return (false, format!("no address for `{target}`"));
    };
    match TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
        Ok(_) => (true, format!("reachable at {target}")),
        Err(_) => (false, format!("not listening at {target}")),
    }
}

fn command_exists(program: &str) -> bool {
    if Path::new(program).components().count() > 1 {
        return Path::new(program).exists();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        // Windows leaves the ending out when it is asked for a program.
        let with_ending = format!("{program}{}", std::env::consts::EXE_SUFFIX);
        if dir.join(program).is_file() || dir.join(with_ending).is_file() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn zeta_at_a_server_answering(reply: &'static str) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 512]);
            let _ = stream.write_all(reply.as_bytes());
        });
        let mut config = PointerConfig::default();
        for backend in &mut config.backends {
            if let BackendSpec::OpenAiCompat(c) = backend {
                c.base_url.clone_from(&url);
            }
        }
        serves_the_right_model(&config, "zeta")
    }

    #[test]
    fn the_active_model_is_looked_at_even_if_only_its_provider_is_configured() {
        let report = run_doctor(&PointerConfig::default(), "copilot/some-model");
        let active: Vec<&BackendHealth> = report.iter().filter(|health| health.active).collect();
        assert_eq!((active.len(), active[0].kind.as_str()), (1, "copilot_sdk"));
    }

    #[test]
    fn init_checks_what_a_local_port_serves() {
        assert!(zeta_at_a_server_answering(
            "HTTP/1.0 200 OK\r\n\r\n{\"data\":[{\"id\":\"zed-industries/zeta-2.1\"}]}"
        ));
        assert!(!zeta_at_a_server_answering("HTTP/1.0 200 OK\r\n\r\n{\"data\":[{\"id\":\"other\"}]}"));
        assert!(!zeta_at_a_server_answering("HTTP/1.0 200 OK\r\n\r\n<html>"));
    }
}
