//! `pointerd`: Editor-agnostic Next Edit Prediction daemon.
//!
//! Usage:
//!   pointerd [--config <path>] [--backend <name>] [--stdio | --socket <path>]

use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use pointer_backends::PointerConfig;
use pointer_daemon::protocol::{DaemonState, handle_request, read_message, write_response};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut backend_override: Option<String> = None;
    let mut socket_path: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config_path = args.next().map(PathBuf::from),
            "--backend" => backend_override = args.next(),
            "--socket" => socket_path = args.next().map(PathBuf::from),
            "--stdio" => {}
            "--help" | "-h" => {
                println!(
                    "pointerd {}\nUsage: pointerd [--config PATH] [--backend NAME] [--stdio | --socket PATH]",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }

    let mut cfg = match config_path {
        Some(path) => PointerConfig::load_from_path(&path)?,
        None => PointerConfig::load_default(std::env::current_dir().ok().as_deref()),
    };
    if let Some(name) = backend_override {
        cfg.active_backend = name;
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
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    while let Some((req, framing)) = read_message(&mut reader)? {
        if let Some(resp) = handle_request(&state, req) {
            write_response(&mut writer, &resp, framing)?;
        }
        if state.lock().expect("daemon mutex").shutdown {
            break;
        }
    }
    Ok(())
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
            let mut reader = BufReader::new(read_stream);
            let mut writer = BufWriter::new(stream);
            while let Ok(Some((req, framing))) = read_message(&mut reader) {
                if let Some(resp) = handle_request(&state, req)
                    && write_response(&mut writer, &resp, framing).is_err()
                {
                    break;
                }
                if state.lock().expect("daemon mutex").shutdown {
                    break;
                }
            }
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn serve_unix_socket(_path: &PathBuf, _state: Arc<Mutex<DaemonState>>) -> Result<()> {
    anyhow::bail!("--socket mode is only supported on Unix platforms; use --stdio")
}
