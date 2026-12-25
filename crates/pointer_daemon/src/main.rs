//! `pointerd`: Editor-agnostic Next Edit Prediction daemon.
//!
//! Usage:
//!   pointerd [--config <path>] [--backend <name>] [--stdio | --socket <path> | --doctor | --test | --init | --trust]
//!   pointerd --install | --uninstall [vscode] [nvim] [copilot]
//!   pointerd --version

use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use pointer_backends::{BackendRegistry, PointerConfig, ProjectConfig};
use pointer_daemon::doctor::{format_doctor_table, generate_init_config, run_doctor, test_backend};
use pointer_daemon::install::{install, uninstall};
use pointer_daemon::protocol::{DaemonState, serve_connection};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut backend_override: Option<String> = None;
    let mut socket_path: Option<PathBuf> = None;
    let mut doctor_mode = false;
    let mut init_mode = false;
    let mut trust_mode = false;
    let mut test_mode = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config_path = args.next().map(PathBuf::from),
            "--backend" => backend_override = args.next(),
            "--socket" => socket_path = args.next().map(PathBuf::from),
            "--stdio" => {}
            "--doctor" => doctor_mode = true,
            "--init" => init_mode = true,
            "--trust" => trust_mode = true,
            "--test" => test_mode = true,
            "--install" => {
                println!("{}", install(&args.collect::<Vec<_>>())?);
                return Ok(());
            }
            "--uninstall" => {
                println!("{}", uninstall(&args.collect::<Vec<_>>())?);
                return Ok(());
            }
            "--version" | "-V" => {
                println!("pointerd {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!(
                    "pointerd {}\nUsage: pointerd [--config PATH] [--backend NAME] [--stdio | --socket PATH | --doctor | --test | --init | --trust]\n       pointerd --install | --uninstall [vscode] [nvim] [copilot]",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }

    if trust_mode {
        let project = ProjectConfig::read(&std::env::current_dir()?)?;
        let project = project.ok_or_else(|| anyhow::anyhow!("there is no .pointer.json here"))?;
        project.trust()?;
        println!("From now on, pointer follows {}. It may:", project.path.display());
        for effect in project.effects() {
            println!("  {effect}");
        }
        return Ok(());
    }

    if init_mode {
        let is_for_project = config_path.is_none();
        let out_path = config_path.unwrap_or_else(|| PathBuf::from(".pointer.json"));
        let (cfg, summary) = generate_init_config();
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out_path, serde_json::to_string_pretty(&cfg)?)?;
        println!("Wrote {}\n{summary}\n", out_path.display());
        if is_for_project && let Some(project) = ProjectConfig::read(&std::env::current_dir()?)? {
            project.trust()?;
        }
        let report = run_doctor(&cfg, &cfg.active_backend);
        print!("{}", format_doctor_table(&report));
        return Ok(());
    }

    let has_chosen_config = config_path.is_some();
    let mut cfg = match config_path {
        Some(path) => PointerConfig::load_from_path(&path)?,
        // An editor says itself which project it is in, and that can change.
        None if !doctor_mode && !test_mode => PointerConfig::load_default(None),
        None => PointerConfig::load_default(std::env::current_dir().ok().as_deref()),
    };
    if let Some(name) = backend_override {
        cfg.active_backend = name;
    }

    if doctor_mode {
        let report = run_doctor(&cfg, &cfg.active_backend);
        print!("{}", format_doctor_table(&report));
        return Ok(());
    }

    if test_mode {
        let result = test_backend(&BackendRegistry::from_config(&cfg)?.active());
        if let Some(problem) = result.problem {
            anyhow::bail!("{}: {problem}\n{}", result.backend, result.detail.unwrap_or_default());
        }
        println!("{} works. It answered in {} ms.", result.backend, result.latency_ms);
        return Ok(());
    }

    let mut state = DaemonState::from_config(&cfg)?;
    state.has_chosen_config = has_chosen_config;
    let state = Arc::new(Mutex::new(state));

    if let Some(sock) = socket_path {
        serve_unix_socket(&sock, state)
    } else {
        serve_stdio(state)
    }
}

fn serve_stdio(state: Arc<Mutex<DaemonState>>) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout);
    serve_connection(reader, writer, state)
}

#[cfg(unix)]
fn serve_unix_socket(path: &PathBuf, state: Arc<Mutex<DaemonState>>) -> Result<()> {
    use std::os::unix::net::UnixListener;

    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)?;
    for stream in listener.incoming() {
        let stream = stream?;
        let state = Arc::clone(&state);
        std::thread::spawn(move || {
            let Ok(read_stream) = stream.try_clone() else { return };
            let reader = BufReader::new(read_stream);
            let writer = BufWriter::new(stream);
            let _ = serve_connection(reader, writer, state);
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn serve_unix_socket(_path: &PathBuf, _state: Arc<Mutex<DaemonState>>) -> Result<()> {
    anyhow::bail!("--socket mode is only supported on Unix platforms; use --stdio")
}
