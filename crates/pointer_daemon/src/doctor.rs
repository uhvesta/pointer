//! Backend readiness inspector for `pointerd --doctor` and `pointer/doctor`.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use pointer_backends::{BackendSpec, PointerConfig};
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
    let mut out = Vec::with_capacity(config.backends.len());
    for spec in &config.backends {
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
                let has_loc = config.backends.iter().any(|b| b.name() == localizer);
                let has_ed = config.backends.iter().any(|b| b.name() == editor);
                let ok = has_loc && has_ed;
                let msg = if ok {
                    format!("localizer `{localizer}` -> editor `{editor}`")
                } else {
                    format!("missing stage(s): localizer={has_loc}, editor={has_ed}")
                };
                ("dual_stage", ok, msg)
            }
            BackendSpec::Mock { .. } => ("mock", true, "ready (in-process test backend)".to_owned()),
        };
        out.push(BackendHealth {
            name,
            kind: kind.to_owned(),
            active,
            ready,
            detail,
        });
    }
    out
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
    if program.contains('/') {
        return Path::new(program).exists();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return true;
        }
    }
    false
}
