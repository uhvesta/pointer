//! Keeps the engine's idea of the project's files current, without holding up the editor.
//!
//! Files change behind the editor's back: another branch, a pull, a generator. No editor tells us
//! about those, so we look for ourselves every few seconds, as long as someone is typing.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use pointer_core::ProjectFiles;

use crate::protocol::DaemonState;

const LOOK_EVERY: Duration = Duration::from_secs(3);
/// In a project where a look takes long, spend at most this part of the time on it.
const TIME_BETWEEN_LOOKS: u32 = 20;
/// Requests can come in between two parts.
const FILES_AT_ONCE: usize = 40;

/// Ends the watch when it is dropped.
pub struct Watch {
    look_now: Sender<()>,
}

impl Watch {
    /// Something was saved.
    pub fn look_now(&self) {
        let _ = self.look_now.send(());
    }
}

/// Watch the project at `root`. The receiver gets a message once all of it has been read.
pub fn watch(state: &Arc<Mutex<DaemonState>>, root: PathBuf, ignored: Vec<String>) -> (Watch, Receiver<()>) {
    let (look_now, asked) = channel();
    let (read_all, is_read) = channel();
    let state = Arc::downgrade(state);
    std::thread::spawn(move || run(&state, ProjectFiles::new(&root, ignored), &asked, &read_all));
    (Watch { look_now }, is_read)
}

fn run(state: &Weak<Mutex<DaemonState>>, mut files: ProjectFiles, asked: &Receiver<()>, read_all: &Sender<()>) {
    let mut edits_then = 0;
    let mut wait = LOOK_EVERY;
    let mut is_due = true;
    loop {
        if is_due {
            let started = Instant::now();
            let mut was_asked = false;
            let mut changes = files.changes().into_iter().peekable();
            let git = files.git_state();
            while changes.peek().is_some() {
                let part = changes.by_ref().take(FILES_AT_ONCE).collect();
                let Some(state) = state.upgrade() else { return };
                let mut state = state.lock().expect("daemon mutex");
                // The editor may have moved on to another project, with a watch of its own.
                match asked.try_recv() {
                    Ok(()) => was_asked = true,
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => return,
                }
                state.engine.workspace_mut().apply_changes(part);
                drop(state);
                // Whoever waits for the lock would not get it without a pause.
                std::thread::sleep(Duration::from_millis(2));
            }
            let Some(state) = state.upgrade() else { return };
            let mut state = state.lock().expect("daemon mutex");
            let head = git.head.clone();
            state.engine.workspace_mut().set_git_state(git);
            state.follow_goal(head);
            edits_then = state.engine.edit_count();
            let _ = read_all.send(());
            wait = LOOK_EVERY.max(started.elapsed() * TIME_BETWEEN_LOOKS);
            if was_asked {
                continue;
            }
        }
        is_due = match asked.recv_timeout(wait) {
            Ok(()) => {
                while asked.try_recv().is_ok() {}
                true
            }
            Err(RecvTimeoutError::Timeout) => {
                let Some(state) = state.upgrade() else { return };
                state.lock().expect("daemon mutex").engine.edit_count() != edits_then
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
    }
}
