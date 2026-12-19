//! `pointerd`: Editor-agnostic Next Edit Prediction daemon.
//!
//! Usage:
//!   pointerd [--config <path>] [--backend <name>] [--stdio | --socket <path> | --doctor]

use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use pointer_backends::PointerConfig;
use pointer_daemon::doctor::{format_doctor_table, generate_init_config, run_doctor};
use pointer_daemon::protocol::{DaemonState, serve_connection};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut backend_override: Option<String> = None;
    let mut socket_path: Option<PathBuf> = None;
    let mut doctor_mode = false;
    let mut init_mode = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config_path = args.next().map(PathBuf::from),
            "--backend" => backend_override = args.next(),
            "--socket" => socket_path = args.next().map(PathBuf::from),
            "--stdio" => {}
            "--doctor" => doctor_mode = true,
            "--init" => init_mode = true,
            "--help" | "-h" => {
                println!(
                    "pointerd {}\nUsage: pointerd [--config PATH] [--backend NAME] [--stdio | --socket PATH | --doctor | --init]",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }

    if init_mode {
        let out_path = config_path.unwrap_or_else(|| PathBuf::from(".pointer.json"));
        let (cfg, summary) = generate_init_config();
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out_path, serde_json::to_string_pretty(&cfg)?)?;
        println!("Wrote {}\n{summary}\n", out_path.display());
        let report = run_doctor(&cfg, &cfg.active_backend);
        print!("{}", format_doctor_table(&report));
        return Ok(());
    }

    let mut cfg = match config_path {
        Some(path) => PointerConfig::load_from_path(&path)?,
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

    let state = Arc::new(Mutex::new(DaemonState::from_config(&cfg)?));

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
