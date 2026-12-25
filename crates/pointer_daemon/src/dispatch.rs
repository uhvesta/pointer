//! Decides which model requests run while the user types, and which editor request each answers.
//!
//! People type a key every 100 to 200 ms and a model takes longer than that, so a request made for
//! one keystroke comes back several keystrokes later. Throwing it away and starting over on each
//! key would show nothing until the user stops. Instead:
//!
//! - The editor's newest request is the only one that waits. Older ones are answered `keep`.
//! - Two model requests may run: the oldest, which will be back first, and the newest, which knows
//!   the most. Whichever comes back first with something that still fits what the user typed
//!   answers the waiting request (`PointerEngine::finalize_prediction` does the fitting).
//! - When the editor cancels, it is told `keep` at once, and the model request lives on for a
//!   moment: editors cancel on every keystroke, just before they ask again.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use pointer_core::{
    BackendCompletion, JumpTarget, PointerEngine, Position, Prediction, PredictionAction,
    PreparedPrediction, TriggerKind,
};
use serde_json::Value;

use crate::protocol::{DaemonState, Framing, RpcResponse, write_shared};

const MAX_FLIGHTS: usize = 2;
/// A request that is given up on may keep its thread until the server sends something. Not letting
/// many of those pile up matters most for a local server that answers one at a time.
const MAX_THREADS: usize = 4;
/// How long a model request outlives the editor request it was made for.
const GRACE: Duration = Duration::from_millis(120);

pub(crate) enum Event {
    Predict(Request),
    /// The reader answered a newer editor request by itself, from the cache.
    AnsweredElsewhere,
    /// A jump is on screen that no model was asked for. Ask for the edit at the other end.
    FetchAhead,
    Cancel(Value),
    Landed {
        ticket: u64,
        prepared: Box<PreparedPrediction>,
        result: Result<(BackendCompletion, u64)>,
    },
    /// Finish what is waiting, then stop.
    EndOfInput,
    Shutdown,
}

/// An editor's `pointer/predict` that the cache could not answer.
pub(crate) struct Request {
    pub(crate) id: Value,
    pub(crate) framing: Framing,
    pub(crate) uri: String,
    pub(crate) position: Position,
    pub(crate) trigger: TriggerKind,
    /// Don't bother the model before this, in case the user is still typing.
    pub(crate) not_before: Instant,
}

struct Waiting {
    request: Request,
    /// The model request made for this one, once there is one.
    ticket: Option<u64>,
    /// The answer, if the edit that it leads to turns out to be one. Then `ticket` is for that.
    held: Option<Prediction>,
    error: Option<anyhow::Error>,
}

struct Flight {
    ticket: u64,
    uri: String,
    /// Set when this fetches the edit at a place the user may jump to next.
    prefetch: Option<JumpTarget>,
    /// Set when it was made ahead of time, and the user has since asked for just that.
    was_prefetch: bool,
    cancel: Arc<AtomicBool>,
    abandon_at: Option<Instant>,
}

pub(crate) struct Dispatcher<W> {
    state: Arc<Mutex<DaemonState>>,
    writer: Arc<Mutex<W>>,
    events: Receiver<Event>,
    sender: Sender<Event>,
    waiting: Option<Waiting>,
    /// Oldest first.
    flights: VecDeque<Flight>,
    threads: usize,
    last_ticket: u64,
}

impl<W: Write> Dispatcher<W> {
    pub(crate) fn new(
        state: Arc<Mutex<DaemonState>>,
        writer: Arc<Mutex<W>>,
        events: Receiver<Event>,
        sender: Sender<Event>,
    ) -> Self {
        Self {
            state,
            writer,
            events,
            sender,
            waiting: None,
            flights: VecDeque::new(),
            threads: 0,
            last_ticket: 0,
        }
    }

    pub(crate) fn run(mut self) {
        let mut ending = false;
        while !(ending && self.waiting.is_none()) {
            let event = match self.next_deadline() {
                Some(at) => self.events.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self.events.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(Event::Predict(request)) => self.predict(request),
                Ok(Event::AnsweredElsewhere) => self.withdraw_waiting(),
                Ok(Event::FetchAhead) => self.fetch_ahead(),
                Ok(Event::Cancel(id)) => {
                    if self.waiting.as_ref().is_some_and(|w| w.request.id == id) {
                        self.withdraw_waiting();
                    }
                }
                Ok(Event::Landed { ticket, prepared, result }) => self.land(ticket, *prepared, result),
                Ok(Event::EndOfInput) => ending = true,
                Ok(Event::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            self.drop_flights(|flight| flight.abandon_at.is_some_and(|at| at <= now));
            self.launch_waiting(now);
        }
        self.drop_flights(|_| true);
    }

    fn fetch_ahead(&mut self) {
        let next = self.state.lock().expect("daemon mutex").engine.prepare_prefetch();
        if let Some((target, prepared)) = next.filter(|_| self.threads < MAX_THREADS) {
            self.drop_flights(|flight| flight.prefetch.is_some());
            self.launch(prepared, Some(target));
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let launch = self
            .waiting
            .as_ref()
            .filter(|w| w.ticket.is_none() && self.threads < MAX_THREADS)
            .map(|w| w.request.not_before);
        self.flights.iter().filter_map(|flight| flight.abandon_at).chain(launch).min()
    }

    fn predict(&mut self, request: Request) {
        self.withdraw_waiting();
        let mut ticket = None;
        for flight in &mut self.flights {
            match &flight.prefetch {
                // The user jumped before the edit there was back. It is on its way already.
                Some(target) if target.uri == request.uri && target.position.line == request.position.line => {
                    flight.prefetch = None;
                    flight.was_prefetch = true;
                    ticket = Some(flight.ticket);
                }
                Some(_) => continue,
                None => {}
            }
            if flight.uri == request.uri {
                flight.abandon_at = None;
            }
        }
        self.drop_flights(|flight| flight.prefetch.is_some() || flight.uri != request.uri);
        self.waiting = Some(Waiting { request, ticket, held: None, error: None });
    }

    /// Nobody waits for the current request any more: its editor cancelled it or asked anew.
    fn withdraw_waiting(&mut self) {
        let abandon_at = Some(Instant::now() + GRACE);
        for flight in self.flights.iter_mut().filter(|flight| flight.prefetch.is_none()) {
            flight.abandon_at = flight.abandon_at.or(abandon_at);
        }
        if let Some(waiting) = self.waiting.take() {
            let keep = {
                let mut state = self.state.lock().expect("daemon mutex");
                state.engine.record_cancelled();
                if let Some(PredictionAction::Jump { target }) = waiting.held.map(|held| held.action) {
                    state.engine.withdraw_guess(&target);
                }
                state.engine.keep_prediction(0, 0)
            };
            self.answer(waiting.request, Ok(keep));
        }
    }

    fn drop_flights(&mut self, unwanted: impl Fn(&Flight) -> bool) {
        self.flights.retain(|flight| {
            let drop = unwanted(flight);
            if drop {
                flight.cancel.store(true, Ordering::SeqCst);
            }
            !drop
        });
    }

    fn launch_waiting(&mut self, now: Instant) {
        let Some(waiting) = &self.waiting else { return };
        if waiting.ticket.is_some() || waiting.request.not_before > now || self.threads >= MAX_THREADS {
            return;
        }
        let Request { uri, position, trigger, .. } = &waiting.request;
        let mut state = self.state.lock().expect("daemon mutex");
        let Some(prepared) = state.engine.prepare_prediction(uri, *position, *trigger) else {
            let keep = state.engine.keep_prediction(0, 0);
            drop(state);
            if let Some(waiting) = self.waiting.take() {
                self.answer(waiting.request, Ok(keep));
            }
            return;
        };
        drop(state);
        while self.flights.len() >= MAX_FLIGHTS {
            if let Some(newest) = self.flights.pop_back() {
                newest.cancel.store(true, Ordering::SeqCst);
            }
        }
        let ticket = self.launch(prepared, None);
        if let Some(waiting) = &mut self.waiting {
            waiting.ticket = Some(ticket);
        }
    }

    /// Ask the model on a thread of its own, without holding the daemon's state.
    fn launch(&mut self, prepared: PreparedPrediction, prefetch: Option<JumpTarget>) -> u64 {
        self.last_ticket += 1;
        let ticket = self.last_ticket;
        let cancel = Arc::new(AtomicBool::new(false));
        self.flights.push_back(Flight {
            ticket,
            uri: prepared.ctx.uri.clone(),
            prefetch,
            was_prefetch: false,
            cancel: Arc::clone(&cancel),
            abandon_at: None,
        });
        self.threads += 1;
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let result = prepared.execute_cancellable(&cancel);
            let _ = sender.send(Event::Landed { ticket, prepared: Box::new(prepared), result });
        });
        ticket
    }

    fn land(&mut self, ticket: u64, prepared: PreparedPrediction, result: Result<(BackendCompletion, u64)>) {
        self.threads -= 1;
        let at = self.flights.iter().position(|flight| flight.ticket == ticket);
        let Some(flight) = at.and_then(|at| self.flights.remove(at)) else { return };
        let state = Arc::clone(&self.state);
        let mut state = state.lock().expect("daemon mutex");
        if let Some(target) = flight.prefetch {
            let is_ready = match result {
                Ok((completion, _)) => state.engine.finalize_prefetch(target, prepared, completion),
                Err(_) => {
                    state.engine.withdraw_guess(&target);
                    false
                }
            };
            if let Some(mut waiting) = self.waiting.take_if(|waiting| waiting.ticket == Some(ticket))
                && let Some(held) = waiting.held.take()
            {
                let answer = if is_ready { held } else { state.engine.keep_prediction(0, 0) };
                drop(state);
                self.answer(waiting.request, Ok(answer));
            }
            return;
        }
        let Some(mut waiting) = self.waiting.take() else {
            if let Ok((completion, elapsed_ms)) = result {
                state.engine.keep_for_later(prepared, completion, elapsed_ms);
            }
            return;
        };

        let is_own = waiting.ticket == Some(ticket);
        let is_outdated = state.engine.is_outdated(&prepared);
        let is_current = !is_outdated && state.engine.is_current(&prepared);
        // Made for the same text, but for another place in it.
        let is_elsewhere = !is_own && is_current && waiting.request.position != prepared.ctx.cursor;
        let prediction = match result {
            Ok((completion, elapsed_ms)) => {
                waiting.error = None;
                if is_elsewhere {
                    state.engine.keep_for_later(prepared, completion, elapsed_ms);
                    state.engine.keep_prediction(0, 0)
                } else {
                    state.engine.finalize_prediction(prepared, completion, elapsed_ms)
                }
            }
            Err(error) => {
                waiting.error = Some(error);
                state.engine.keep_prediction(0, 0)
            }
        };
        let has_answer = prediction.action != PredictionAction::Keep;
        if !has_answer && is_own && (is_outdated || (flight.was_prefetch && !is_current)) {
            // The goal or the text turned out differently from what was expected. Ask again.
            waiting.ticket = None;
        }
        let more_to_come = !self.flights.is_empty() || waiting.ticket.is_none();
        let is_settled = is_own && waiting.ticket.is_some() && waiting.error.is_none();
        if !has_answer && !is_settled && more_to_come {
            self.waiting = Some(waiting);
            return;
        }
        let next = if has_answer { state.engine.prepare_prefetch() } else { None };
        drop(state);
        self.drop_flights(|_| true);
        if PointerEngine::is_guess(&prediction) && let Some((target, prepared)) = next {
            waiting.ticket = Some(self.launch(prepared, Some(target)));
            waiting.held = Some(prediction);
            self.waiting = Some(waiting);
            return;
        }
        self.answer(waiting.request, match waiting.error {
            Some(error) if !has_answer => Err(error),
            _ => Ok(prediction),
        });
        if let Some((target, prepared)) = next.filter(|_| self.threads < MAX_THREADS) {
            self.launch(prepared, Some(target));
        }
    }

    fn answer(&self, request: Request, prediction: Result<Prediction>) {
        let response = match prediction.and_then(|p| Ok(serde_json::to_value(p)?)) {
            Ok(value) => RpcResponse::ok(request.id, value),
            Err(error) => RpcResponse::model_error(request.id, &error),
        };
        write_shared(&self.writer, &response, request.framing);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, PipeWriter, pipe};
    use std::sync::atomic::AtomicUsize;

    use pointer_backends::{BackendSpec, PointerConfig};
    use pointer_core::{CompiledPrompt, PredictionBackend, PromptFormat};
    use serde_json::json;

    use super::*;
    use crate::protocol::serve_connection;

    /// Answers from what the prompt contains, after a delay.
    struct Model {
        delay: Duration,
        /// `(when the region contains this, reply with this)`, first match wins. `<here>` and
        /// `<below>` stand for the tags around the cursor.
        replies: Vec<(&'static str, &'static str)>,
        asked: AtomicUsize,
        stopped: AtomicUsize,
    }

    impl PredictionBackend for Model {
        fn name(&self) -> &str {
            "model"
        }

        fn prompt_format(&self) -> PromptFormat {
            PromptFormat::EditSpan
        }

        fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
            self.complete_cancellable(prompt, &AtomicBool::new(false))
        }

        fn complete_cancellable(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let done = Instant::now() + self.delay;
            while Instant::now() < done {
                if cancel.load(Ordering::SeqCst) {
                    self.stopped.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("cancelled");
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let region = prompt.prompt.rsplit("### Editable Region").next().unwrap_or_default();
            let reply = self.replies.iter().find(|(needle, _)| region.contains(needle)).map(|(_, reply)| *reply);
            anyhow::ensure!(reply != Some("fail"), "the server is busy");
            let above = region.split("<|user_cursor|>").next().unwrap_or_default();
            let here = above.matches("<|marker_").count();
            let reply = reply
                .unwrap_or("<|marker_1|><|marker_1|>")
                .replace("<here>", &format!("<|marker_{here}|>"))
                .replace("<below>", &format!("<|marker_{}|>", here + 1));
            Ok(BackendCompletion::new(reply, "model", 0))
        }
    }

    struct Editor {
        to_daemon: PipeWriter,
        answers: Receiver<(Value, Instant)>,
        model: Arc<Model>,
        opened: Vec<String>,
        version: u64,
    }

    impl Editor {
        fn start(delay_ms: u64, replies: &[(&'static str, &'static str)]) -> Self {
            let model = Arc::new(Model {
                delay: Duration::from_millis(delay_ms),
                replies: replies.to_vec(),
                asked: AtomicUsize::new(0),
                stopped: AtomicUsize::new(0),
            });
            let config = PointerConfig {
                active_backend: "unused".into(),
                chat_backend: None,
                backends: vec![BackendSpec::Mock {
                    name: "unused".into(),
                    prompt_format: PromptFormat::EditSpan,
                    default_response: String::new(),
                }],
            };
            let mut state = DaemonState::from_config(&config).unwrap();
            state.engine.set_backend(Arc::<Model>::clone(&model));
            let (from_editor, to_daemon) = pipe().unwrap();
            let (from_daemon, to_editor) = pipe().unwrap();
            std::thread::spawn(move || {
                serve_connection(BufReader::new(from_editor), to_editor, Arc::new(Mutex::new(state)))
            });
            let (tx, answers) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                use std::io::BufRead;
                for line in BufReader::new(from_daemon).lines().map_while(|line| line.ok()) {
                    let _ = tx.send((serde_json::from_str(&line).unwrap(), Instant::now()));
                }
            });
            Self { to_daemon, answers, model, opened: Vec::new(), version: 0 }
        }

        fn send(&mut self, message: Value) {
            writeln!(self.to_daemon, "{message}").unwrap();
        }

        fn set_text(&mut self, uri: &str, text: &str) {
            self.version += 1;
            let is_open = self.opened.iter().any(|open| open == uri);
            let method = if is_open { "pointer/didChange" } else { "pointer/didOpen" };
            self.opened.push(uri.to_owned());
            let params = json!({ "uri": uri, "language_id": "rust", "text": text, "version": self.version });
            self.send(json!({ "method": method, "params": params }));
        }

        fn ask(&mut self, id: u64, uri: &str, line: usize, column: usize, debounce_ms: u64) {
            let position = json!({ "line": line, "column": column });
            let params = json!({ "uri": uri, "position": position, "trigger": "automatic", "debounce_ms": debounce_ms });
            self.send(json!({ "id": id, "method": "pointer/predict", "params": params }));
        }

        fn cancel(&mut self, id: u64) {
            self.send(json!({ "method": "$/cancelRequest", "params": { "id": id } }));
        }

        fn answer(&self) -> (u64, Value, Instant) {
            let (answer, at) = self.answers.recv_timeout(Duration::from_secs(3)).unwrap();
            (answer["id"].as_u64().unwrap(), answer["result"]["action"].clone(), at)
        }

        fn answer_to(&self, id: u64) -> Value {
            loop {
                let (answered, action, _) = self.answer();
                if answered == id {
                    return action;
                }
            }
        }

        fn asked(&self) -> usize {
            self.model.asked.load(Ordering::SeqCst)
        }
    }

    const TOTAL: &str = "<|marker_1|>\nlet total = compute(items);\n<|marker_2|>";

    fn renamed_signature(editor: &mut Editor) -> String {
        let gap = (0..100).map(|i| format!("\nlet v{i} = 1;")).collect::<String>();
        let after = format!("{gap}\nfn caller() {{ load() }}");
        editor.set_text("a.rs", &format!("fn load() {{ get() }}{after}"));
        editor.set_text("a.rs", &format!("fn load(id: u8) {{ get() }}{after}"));
        after
    }

    /// A busy machine takes its time, so wait for what should happen rather than for a while.
    fn wait_for(what: &str, is_so: impl Fn() -> bool) {
        let started = Instant::now();
        while !is_so() {
            assert!(started.elapsed() < Duration::from_secs(20), "waited 20 s for {what}");
            pause(5);
        }
    }

    fn pause(ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    #[test]
    fn a_suggestion_shows_up_while_the_user_is_still_typing() {
        let mut editor = Editor::start(300, &[("let", TOTAL)]);
        let line = "let total = compute(";
        let mut last_key = Instant::now();
        // A key every 100 ms, cancelling the previous request each time as VS Code does.
        for (id, length) in (12..=line.len()).enumerate() {
            let id = id as u64;
            if id > 0 {
                pause(100);
                editor.cancel(id - 1);
            }
            editor.set_text("a.rs", &line[..length]);
            editor.ask(id, "a.rs", 0, length, 0);
            last_key = Instant::now();
        }
        let shown = loop {
            let (_, action, at) = editor.answer();
            if action["kind"] == "edit" {
                break at;
            }
        };
        assert!(shown < last_key, "nothing was shown before the typing stopped");
    }

    #[test]
    fn a_later_request_wins_when_the_user_went_another_way() {
        let mut editor = Editor::start(150, &[("let user", "<|marker_1|>\nlet user = load();\n<|marker_2|>"), ("let", TOTAL)]);
        editor.set_text("a.rs", "let ");
        editor.ask(1, "a.rs", 0, 4, 0);
        pause(50);
        editor.set_text("a.rs", "let user");
        editor.ask(2, "a.rs", 0, 8, 0);
        assert_eq!(editor.answer_to(2)["edits"][0]["new_text"], " = load();");
    }

    #[test]
    fn a_request_nobody_repeats_is_stopped() {
        let mut editor = Editor::start(60_000, &[]);
        editor.set_text("a.rs", "let ");
        editor.ask(1, "a.rs", 0, 4, 0);
        wait_for("the model to be asked", || editor.asked() == 1);
        let cancelled = Instant::now();
        editor.cancel(1);
        assert_eq!(editor.answer_to(1)["kind"], "keep");
        assert!(cancelled.elapsed() < GRACE, "the editor needn't wait for the model to stop");
        wait_for("the model to be stopped", || editor.model.stopped.load(Ordering::SeqCst) == 1);
    }

    #[test]
    fn fast_keys_reach_the_model_once_when_the_editor_asks_to_wait() {
        let mut editor = Editor::start(10, &[("let", TOTAL)]);
        for (id, length) in (4..12).enumerate() {
            editor.set_text("a.rs", &"let total = "[..length]);
            editor.ask(id as u64, "a.rs", 0, length, 80);
            pause(10);
        }
        assert_eq!(editor.answer_to(7)["kind"], "edit");
        assert_eq!(editor.asked(), 1);
    }

    #[test]
    fn a_jump_picks_up_the_edit_that_is_being_fetched_for_it() {
        let mut editor = Editor::start(
            200,
            &[
                ("caller", "<|marker_1|>\nfn caller() { load(1) }\n<|marker_2|>"),
                ("load", "<|marker_1|>\nfn load(count: u8) { get(count) }\n<|marker_2|>\n<|jump_1|>"),
            ],
        );
        editor.set_text("b.rs", "fn caller() { load() }\n");
        editor.set_text("a.rs", "fn load() { get() }\n");
        editor.set_text("a.rs", "fn load(count: u8) { get() }\n");
        editor.ask(1, "a.rs", 0, 17, 0);
        let first = editor.answer_to(1);
        assert_eq!(first["next_jump"]["uri"], "b.rs", "{first}");
        pause(50);
        editor.ask(2, "b.rs", first["next_jump"]["position"]["line"].as_u64().unwrap() as usize, 14, 0);
        assert_eq!(editor.answer_to(2)["kind"], "edit");
        assert_eq!(editor.asked(), 2);
    }

    const BODY: (&str, &str) = ("{ get() }", "<|marker_1|>\nfn load(id: u8) {\n    get(id)\n}\n<|marker_2|>");

    #[test]
    fn a_jump_within_the_file_uses_the_edit_fetched_ahead_of_it() {
        let mut editor = Editor::start(150, &[BODY, ("caller", "<here>\nfn caller() { load(1) }\n<below>")]);
        let after = renamed_signature(&mut editor);
        editor.ask(1, "a.rs", 0, 14, 0);
        let line = editor.answer_to(1)["next_jump"]["position"]["line"].as_u64().unwrap() as usize;
        editor.set_text("a.rs", &format!("fn load(id: u8) {{\n    get(id)\n}}{after}"));
        // The answer says where the call is now, and accepting adds two lines above it.
        editor.ask(2, "a.rs", line + 2, 14, 0);
        assert_eq!(editor.answer_to(2)["edits"][0]["range"]["start"]["line"], line + 2);
        assert_eq!(editor.asked(), 2);
    }

    #[test]
    fn an_edit_fetched_for_text_that_turned_out_differently_is_asked_for_again() {
        let mut editor = Editor::start(150, &[BODY, ("load() }", "<here>\nfn caller() { load(1) }\n<below>")]);
        let after = renamed_signature(&mut editor);
        editor.ask(1, "a.rs", 0, 14, 0);
        let line = editor.answer_to(1)["next_jump"]["position"]["line"].as_u64().unwrap() as usize;
        // One of the user's own, as long as the suggestion.
        editor.set_text("a.rs", &format!("fn load(id: u8) {{\n    fetch(id)\n}}{after}"));
        editor.ask(2, "a.rs", line + 2, 14, 0);
        assert_eq!(editor.answer_to(2)["kind"], "edit");
        assert_eq!(editor.asked(), 3);
    }

    #[test]
    fn an_answer_that_was_made_for_an_earlier_goal_is_asked_for_again() {
        let mut editor = Editor::start(150, &[("let", TOTAL)]);
        editor.set_text("a.rs", "let ");
        editor.ask(1, "a.rs", 0, 4, 0);
        wait_for("the model to be asked", || editor.asked() == 1);
        editor.send(json!({ "id": 2, "method": "pointer/setGoal", "params": { "text": "add up the bill" } }));
        assert_eq!(editor.answer_to(1)["kind"], "edit");
        assert_eq!(editor.asked(), 2);
    }

    #[test]
    fn a_place_that_the_model_only_guessed_is_offered_once_there_is_an_edit() {
        let gap = (0..60).map(|i| format!("    step({i});\n")).collect::<String>();
        let text = |name: &str| format!("fn {name}() {{\n{gap}}}\n\nfn caller() {{\n    run();\n}}\n");
        for (there, offered) in [("<here>\nfn caller() {\n    walk();\n<below>", "jump"), ("<|marker_1|><|marker_1|>", "keep")] {
            let mut editor = Editor::start(50, &[("caller", there), ("walk", "<|line_64|>")]);
            editor.set_text("a.rs", &text("run"));
            editor.set_text("a.rs", &text("walk"));
            editor.ask(1, "a.rs", 0, 7, 0);
            let answer = editor.answer_to(1);
            assert_eq!(answer["kind"], offered, "{answer}");
            assert_eq!(editor.asked(), 2);
        }
    }

    #[test]
    fn a_reply_for_another_place_in_the_same_text_is_not_shown_here() {
        let mut editor = Editor::start(
            200,
            &[
                ("v5<|user_cursor|>", "<here>\nfar\n<below>"),
                ("v150<|user_cursor|>", "<here>\nnear\n<below>"),
            ],
        );
        let text: Vec<String> = (0..200).map(|i| format!("v{i} = old({i});")).collect();
        editor.set_text("a.rs", &text.join("\n"));
        editor.ask(1, "a.rs", 5, 2, 0);
        pause(100);
        editor.ask(2, "a.rs", 150, 4, 0);
        assert_eq!(editor.answer_to(2)["edits"][0]["range"]["start"]["line"], 150);
    }

    #[test]
    fn a_failure_on_the_way_is_not_reported_when_the_answer_came_after_all() {
        let mut editor = Editor::start(150, &[("let <|", "fail"), ("let", "<|marker_1|><|marker_1|>")]);
        editor.set_text("a.rs", "let ");
        editor.ask(1, "a.rs", 0, 4, 0);
        pause(50);
        editor.set_text("a.rs", "let x");
        editor.ask(2, "a.rs", 0, 5, 0);
        assert_eq!(editor.answer_to(2)["kind"], "keep");
    }

    #[test]
    fn a_message_that_makes_no_sense_gets_an_error_and_nothing_else_stops() {
        let mut editor = Editor::start(10, &[("let", TOTAL)]);
        editor.set_text("a.rs", "let ");
        for (line, code) in [(&b"{\"id\":7,\"params\":{}}\n"[..], -32600), (b"{\"id\":\n", -32700), (b"{\"a\":\"\xff\"}\n", -32700), (b"hello\n", -32700)] {
            editor.to_daemon.write_all(line).unwrap();
            let (answer, _) = editor.answers.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(answer["error"]["code"], code, "{answer}");
        }
        editor.ask(1, "a.rs", 0, 4, 0);
        assert_eq!(editor.answer_to(1)["kind"], "edit");
    }

    #[test]
    fn input_that_ends_still_gets_its_answer() {
        let mut editor = Editor::start(100, &[("let", TOTAL)]);
        editor.set_text("a.rs", "let ");
        editor.ask(1, "a.rs", 0, 4, 0);
        let Editor { to_daemon, answers, .. } = editor;
        drop(to_daemon);
        assert_eq!(answers.recv_timeout(Duration::from_secs(2)).unwrap().0["result"]["action"]["kind"], "edit");
    }
}
