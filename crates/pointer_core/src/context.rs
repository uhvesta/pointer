//! Cross-File Intent & Context Engine.
//!
//! Combines:
//! 1. Multi-file open document snapshots & recent visit order (Supermaven stream model)
//! 2. Recently viewed viewport snapshots (passive reading context when glancing at APIs/types)
//! 3. On-disk `WorkspaceIndex` so **unopened** callers/types across the repo are discovered
//! 4. Structural scope-aware editable window snapping (complete functions/structs/blocks)
//! 5. Changed-symbol propagation from `EditHistory`, import neighborhood, and diagnostics
//! 6. Deterministic ranking of same-file and cross-file jump candidates
//! 7. Prefix-cache-aware token budgeting (stable context first, volatile context last)

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::blanks::{Blank, find_blanks};
use crate::breakage::{Breakage, find_breakages};
use crate::history::{EditHistory, EditHunk, compute_localized_hunk, extract_identifiers};
use crate::manifest::{Manifest, covers, is_manifest};
use crate::missing::{Missing, Project, find_missing, places_of, unknown_name};
use crate::noise::LastEdit;
use crate::outline::{FarLines, far_lines};
use crate::project::{FileChange, GitState, ProjectFiles, SECRET_FILES, is_source_file, read_source};
use crate::prose::is_prose_file;
use crate::rebase::text_between;
use crate::types::{Cause, Diagnostic, DiagnosticSeverity, DocumentUri, JumpTarget, Position, Range, TriggerKind};
use crate::repeats::Repeat;
use crate::words::{is_everyday, is_import_line, lines_of_code, names_in_code};
use crate::workspace_index::{SymbolHit, WorkspaceIndex, declared_name, module_name};

/// Snapshot of an open document tracked by Pointer.
#[derive(Clone, Debug)]
pub struct DocumentState {
    pub uri: DocumentUri,
    pub language_id: String,
    pub lines: Arc<Vec<String>>,
    pub version: u64,
    pub cursor: Position,
    pub diagnostics: Vec<Diagnostic>,
    /// The text that it had when the user opened it. What is not in there, they have just written.
    pub opened: Arc<Vec<String>>,
    /// Monotonic counter incremented on every open/edit/focus for recency ranking.
    pub last_touched: u64,
    /// When the diagnostics came, as `EditHistory::now` has it.
    diagnosed_at: u64,
    /// When each of them was new, by message. Editors send them all again when one changes.
    first_seen: HashMap<String, u64>,
    /// The user saved it and has changed nothing since.
    is_saved: bool,
    /// The lines without what is in strings and comments, once someone asked for them.
    code: OnceLock<Vec<String>>,
}

impl DocumentState {
    pub fn from_text(uri: DocumentUri, language_id: String, text: &str, version: u64, touched: u64) -> Self {
        let lines = Arc::new(split_lines(text));
        Self {
            uri,
            language_id,
            opened: Arc::clone(&lines),
            lines,
            version,
            cursor: Position::default(),
            diagnostics: Vec::new(),
            last_touched: touched,
            diagnosed_at: 0,
            first_seen: HashMap::new(),
            is_saved: false,
            code: OnceLock::new(),
        }
    }

    /// The lines without what is in strings and comments.
    fn code(&self) -> &[String] {
        self.code.get_or_init(|| lines_of_code(&self.lines, &self.uri))
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The text inside `range`, or nothing if it lies outside the document.
    pub fn text_in(&self, range: Range) -> String {
        text_between(&self.lines, range)
    }
}

/// A recently viewed viewport region (Supermaven-style passive reading context).
#[derive(Clone, Debug)]
pub struct ViewportSnapshot {
    pub uri: DocumentUri,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub touched: u64,
}

/// A ranked cross-file (or distant same-file) snippet packed into the prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnippet {
    pub uri: DocumentUri,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub reason: String,
    pub score: u32,
}

/// A candidate next-edit location (same-file or cross-file) discovered locally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpCandidate {
    pub target: JumpTarget,
    pub score: u32,
    /// The user's own edit broke this place: it still uses a name they removed, or has an error
    /// about something they changed. Only these are worth offering without the model's say-so.
    pub broken_by_edit: bool,
    /// Something that the user's code uses belongs here, and nobody has written it yet. Worth
    /// offering without the model's say-so as well.
    pub is_missing: bool,
}

/// How many of the missing pieces to list at once.
const MOST_MISSING: usize = 4;
/// How far back to look for declarations that the user has removed.
const HUNKS_WITH_REMOVED: usize = 20;

/// Parameters controlling editable window size and prompt token budget.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContextConfig {
    /// Lines above cursor included in the editable region.
    pub editable_lines_above: usize,
    /// Lines below cursor included in the editable region.
    pub editable_lines_below: usize,
    /// Snap editable bounds to enclosing function/block boundaries (up to +8 lines each side).
    #[serde(default = "default_true")]
    pub scope_aware_window: bool,
    /// Lines of read-only file prefix above the editable region.
    pub prefix_lines: usize,
    /// Lines of read-only file suffix below the editable region.
    pub suffix_lines: usize,
    /// Number of recent merged edit hunks to include (ablation optimal: 3-5).
    pub history_hunks: usize,
    /// Approximate character budget for cross-file snippets (~4 chars/token).
    pub cross_file_char_budget: usize,
    /// Maximum cross-file/same-file jump candidates to include.
    pub max_jump_candidates: usize,
}

fn default_true() -> bool {
    true
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            editable_lines_above: 12,
            editable_lines_below: 16,
            scope_aware_window: true,
            prefix_lines: 60,
            suffix_lines: 40,
            history_hunks: 5,
            cross_file_char_budget: 7_500,
            max_jump_candidates: 8,
        }
    }
}

/// Fully assembled, prefix-cache-ordered context for a single prediction request.
#[derive(Clone, Debug)]
pub struct PredictionContext {
    pub uri: DocumentUri,
    pub language_id: String,
    pub document_version: u64,
    /// The whole document this context was built from.
    pub document: Arc<Vec<String>>,
    pub cursor: Position,
    pub trigger: TriggerKind,
    /// The user saved the file and has changed nothing since.
    pub is_saved: bool,
    /// The latest edit, when it was in this file.
    pub last_edit: Option<LastEdit>,
    /// Stable cross-file snippets, deterministically sorted by `(uri, start_line)` for KV-cache hits.
    pub cross_file_snippets: Vec<ContextSnippet>,
    /// Declarations of what the code around the cursor uses, wherever they are.
    pub definitions: Vec<ContextSnippet>,
    /// How the code would have read with suggestions that the user turned down around here.
    pub turned_down: Vec<String>,
    /// Read-only lines above the editable region (`[prefix_start, editable_start)`).
    pub prefix_start_line: usize,
    pub file_prefix: String,
    /// Editable region `[editable_start_line, editable_end_line)` (0-indexed lines, exclusive end).
    pub editable_start_line: usize,
    pub editable_end_line: usize,
    pub editable_lines: Vec<String>,
    /// Cursor position relative to `editable_start_line`.
    pub cursor_in_editable: Position,
    /// Lines elsewhere in this file that may be next.
    pub far_lines: FarLines,
    /// Read-only lines below the editable region (`[editable_end_line, suffix_end)`).
    pub file_suffix: String,
    /// Active diagnostics in the current file (and top cross-file errors).
    pub diagnostics: Vec<(DocumentUri, Diagnostic)>,
    /// NES-formatted recent merged edit trajectory.
    pub edit_trajectory: String,
    /// The edits behind `edit_trajectory`, oldest first.
    pub recent_edits: Vec<EditHunk>,
    /// Ranked same-file and cross-file jump candidates.
    pub jump_candidates: Vec<JumpCandidate>,
    /// Changed identifiers from recent edits (used by online confidence calibrator).
    pub changed_symbols: BTreeSet<String>,
    /// Deterministic summary of detected renames and added/removed symbols.
    pub refactor_signals: String,
    /// Recently yanked/copied text snippet `(source_uri, text)` if still fresh.
    pub recent_yank: Option<(DocumentUri, String)>,
    pub git: GitState,
    /// What the user said that they are working on.
    pub goal: Option<Arc<str>>,
    /// See `WorkspaceContext::era`.
    pub era: u64,
    /// What this file lacks that other code uses already.
    pub to_write: Option<ToWrite>,
    /// Where the cursor is they left code out, and now they want it.
    pub blank: Option<Blank>,
    /// What the project is called and depends on.
    pub manifest: Option<String>,
}

/// What to write in a file, because the code that uses it is there already. With no `names` it is a
/// new file that nothing uses yet, to be written for the user's goal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToWrite {
    pub names: Vec<String>,
    /// What the file lacks as well. In one that has code already, they go from piece to piece.
    pub later: Vec<String>,
    /// The file has nothing in it so far.
    pub is_blank: bool,
    /// The cursor is where it belongs.
    pub is_here: bool,
    /// The files that use it: `(uri, code)`.
    pub users: Vec<(DocumentUri, String)>,
    /// Other files that those use, which this one may need too.
    pub beside: Vec<(DocumentUri, String)>,
}

/// A name to ask the editor's language server about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Unresolved {
    pub name: String,
    pub position: Position,
    /// The name is called, so its own signature matters. For anything else its type does.
    pub is_call: bool,
}

/// What the language server said about a name, or that it was asked.
#[derive(Clone, Debug)]
struct Resolution {
    line: usize,
    version: u64,
    snippet: Option<ContextSnippet>,
}

impl Resolution {
    /// Far away or much later, the same name may stand for something else.
    fn holds_for(&self, document: &DocumentState, line: usize) -> bool {
        // Without an answer, asking again soon is worth it: the server may have been starting.
        let edits = if self.snippet.is_some() { 150 } else { 15 };
        self.line.abs_diff(line) <= 40 && document.version.saturating_sub(self.version) <= edits
    }
}

/// Code that the user copied.
#[derive(Clone, Debug)]
struct Yank {
    uri: DocumentUri,
    text: String,
    at: Instant,
    edits_since: usize,
}

impl Yank {
    /// Finding the place to use it can take many moves of the cursor, so those don't count.
    fn is_fresh(&self) -> bool {
        self.edits_since <= 40 && self.at.elapsed() < Duration::from_secs(10 * 60)
    }
}

/// Maintains live open documents, passive viewport history, yank memory, git diff, and on-disk `WorkspaceIndex`.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceContext {
    documents: HashMap<DocumentUri, DocumentState>,
    recent_viewports: VecDeque<ViewportSnapshot>,
    recent_yank: Option<Yank>,
    git: GitState,
    goal: Option<Arc<str>>,
    /// How many times the user has turned to another goal or project. What was made before that
    /// no longer fits.
    era: u64,
    /// By document and name.
    resolved: HashMap<DocumentUri, HashMap<String, Resolution>>,
    index: WorkspaceIndex,
    manifests: BTreeMap<DocumentUri, Manifest>,
    /// Files where the user went to write something that was missing, and whether that was for code
    /// from before, which counts only for someone who asked.
    filled_in: HashMap<DocumentUri, bool>,
    /// Names of files to leave alone.
    ignored: Vec<String>,
    /// Which files may be created, as far as someone asked.
    may_create: Arc<Mutex<HashMap<DocumentUri, bool>>>,
    touch_clock: u64,
}

/// What the file `uri` of the project at `before` is called in the one at `root`.
pub(crate) fn name_from(uri: &str, before: Option<&Path>, root: &Path) -> DocumentUri {
    if uri.contains("://") {
        return uri.to_owned();
    }
    let path = before.map_or_else(|| PathBuf::from(uri), |before| before.join(uri));
    match path.strip_prefix(root) {
        Ok(name) => name.to_string_lossy().replace('\\', "/"),
        // One that has no place yet, as in a test, keeps its name.
        Err(_) if before.is_none() => uri.to_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

impl WorkspaceContext {
    /// Read the whole project at once. The daemon does the same in the background, in parts.
    pub fn index_workspace(&mut self, root: &Path) {
        let ignored: Vec<String> = SECRET_FILES.map(str::to_owned).into();
        let mut files = ProjectFiles::new(root, ignored.clone());
        self.start_project(root);
        self.set_ignored(ignored);
        self.apply_changes(files.changes());
        self.git = files.git_state();
    }

    /// Forget the files of the project before, and wait for those of the one at `root`. What is open
    /// stays, under the names that it has from there.
    pub fn start_project(&mut self, root: &Path) {
        let before = self.index.root().map(Path::to_path_buf);
        let name = |uri: &str| name_from(uri, before.as_deref(), root);
        for (uri, mut document) in std::mem::take(&mut self.documents) {
            document.uri = name(&uri);
            self.documents.insert(document.uri.clone(), document);
        }
        for uri in self.recent_viewports.iter_mut().map(|view| &mut view.uri).chain(self.recent_yank.as_mut().map(|yank| &mut yank.uri)) {
            *uri = name(uri);
        }
        self.resolved.clear();
        self.git = GitState::default();
        self.era += 1;
        self.index.clear(root);
        self.manifests.clear();
        self.filled_in.clear();
        self.may_create = Arc::default();
        for (uri, document) in &self.documents {
            self.index.index_file_content(uri.clone(), &document.text());
        }
    }

    /// Take in what is different on disk.
    pub fn apply_changes(&mut self, changes: Vec<FileChange>) {
        for FileChange { uri, text } in changes {
            if is_manifest(&uri) {
                match text {
                    Some(text) => self.manifests.insert(uri.clone(), Manifest::parse(&uri, &text)),
                    None => self.manifests.remove(&uri),
                };
                continue;
            }
            // What is open may be newer than what is on disk.
            if self.documents.contains_key(&uri) {
                continue;
            }
            match text {
                Some(text) => self.index.index_file_content(uri, &text),
                None => self.index.remove_file(&uri),
            }
        }
    }

    /// What the user says they are working on, in their own words.
    pub(crate) fn set_goal(&mut self, goal: Option<&str>) {
        self.goal = goal.map(Arc::from);
        self.era += 1;
    }

    pub(crate) fn root(&self) -> Option<&Path> {
        self.index.root()
    }

    pub(crate) fn era(&self) -> u64 {
        self.era
    }

    /// Whether `uri` is a file outside of the project, whose surroundings we don't know.
    fn is_outside(&self, uri: &str) -> bool {
        self.index.root().is_some() && Path::new(uri).is_absolute()
    }

    pub fn goal(&self) -> Option<&str> {
        self.goal.as_deref()
    }

    pub fn set_git_state(&mut self, git: GitState) {
        self.git = git;
    }

    /// Never offer to create files whose names fit one of `patterns`.
    pub fn set_ignored(&mut self, patterns: Vec<String>) {
        self.ignored = patterns;
        self.may_create = Arc::default();
    }

    /// The project in a few words: what it depends on, its files, and what the user has open, that
    /// which they worked on last first.
    pub fn overview(&self, most_chars: usize) -> String {
        const MOST_FILES: usize = 120;
        const MOST_LINES: usize = 120;
        let mut out = String::new();
        for (uri, manifest) in self.manifests.iter().take(3) {
            out.push_str(&manifest.describe(uri));
        }
        let mut files: Vec<&str> = self.index.uris().map(String::as_str).collect();
        files.sort_unstable();
        if files.is_empty() {
            out.push_str("There is no code yet.\n");
        } else {
            let more = files.len().saturating_sub(MOST_FILES);
            files.truncate(MOST_FILES);
            let more = if more > 0 { format!(", and {more} more") } else { String::new() };
            out.push_str(&format!("Files: {}{more}\n", files.join(", ")));
        }
        let mut open: Vec<&DocumentState> = self.documents.values().collect();
        open.sort_by_key(|doc| (std::cmp::Reverse(doc.last_touched), &doc.uri));
        for doc in open {
            let text = doc.lines[..doc.lines.len().min(MOST_LINES)].join("\n");
            let part = format!("Open file {}:\n```\n{text}\n```\n", doc.uri);
            if !text.trim().is_empty() && out.len() + part.len() <= most_chars {
                out.push_str(&part);
            }
        }
        out
    }

    pub fn has_file(&self, uri: &str) -> bool {
        self.documents.contains_key(uri) || self.index.file(uri).is_some()
    }

    pub fn file_line_count(&self, uri: &str) -> Option<usize> {
        self.documents
            .get(uri)
            .map(|d| d.lines.len())
            .or_else(|| self.index.file(uri).map(|f| f.lines.len()))
    }

    /// The names of all files that it knows.
    pub fn files(&self) -> impl Iterator<Item = &DocumentUri> {
        self.index.uris()
    }

    pub fn indexed_file_count(&self) -> usize {
        self.index.file_count()
    }

    pub fn open_document(&mut self, uri: DocumentUri, language_id: String, text: &str, version: u64) {
        self.touch_clock += 1;
        // An editor may not have worked it out yet for a file that is new.
        let language_id = if language_id.is_empty() { infer_language_from_uri(&uri).to_owned() } else { language_id };
        let state = DocumentState::from_text(uri.clone(), language_id, text, version, self.touch_clock);
        self.index.index_file_content(uri.clone(), text);
        self.documents.insert(uri, state);
    }

    pub fn close_document(&mut self, uri: &str) {
        self.documents.remove(uri);
        self.resolved.remove(uri);
        // Without what was never saved.
        if let Some(root) = self.index.root() {
            match read_source(root, uri) {
                Some(text) => self.index.index_file_content(uri.to_owned(), &text),
                None => self.index.remove_file(uri),
            }
        }
    }

    pub fn update_document(
        &mut self,
        uri: &str,
        text: &str,
        version: u64,
        history: &mut EditHistory,
    ) {
        self.touch_clock += 1;
        if let Some(yank) = &mut self.recent_yank {
            yank.edits_since += 1;
        }
        let new_lines = split_lines(text);
        if let Some(doc) = self.documents.get_mut(uri) {
            history.record_edit(uri, &doc.lines, &new_lines);
            move_diagnostics(&mut doc.diagnostics, &doc.lines, &new_lines);
            doc.lines = Arc::new(new_lines);
            doc.code = OnceLock::new();
            doc.is_saved = false;
            doc.version = version;
            doc.last_touched = self.touch_clock;
        } else {
            let state = DocumentState {
                uri: uri.to_owned(),
                language_id: infer_language_from_uri(uri).to_owned(),
                lines: Arc::new(new_lines),
                version,
                cursor: Position::default(),
                diagnostics: Vec::new(),
                opened: Arc::default(),
                last_touched: self.touch_clock,
                diagnosed_at: 0,
                first_seen: HashMap::new(),
                is_saved: false,
                code: OnceLock::new(),
            };
            self.documents.insert(uri.to_owned(), state);
        }
        self.index.index_file_content(uri.to_owned(), text);
    }

    pub fn update_cursor(&mut self, uri: &str, cursor: Position) {
        self.touch_clock += 1;
        if let Some(doc) = self.documents.get_mut(uri) {
            doc.cursor = cursor;
            doc.last_touched = self.touch_clock;
        }
    }

    /// Record a viewport region the developer recently viewed (even without editing it).
    pub fn record_viewport(&mut self, uri: &str, start_line: usize, end_line: usize) {
        self.touch_clock += 1;
        let lines = self
            .documents
            .get(uri)
            .map(|d| &*d.lines)
            .or_else(|| self.index.file(uri).map(|f| &f.lines));
        let Some(lines) = lines else { return };
        if lines.is_empty() {
            return;
        }
        let s = start_line.min(lines.len() - 1);
        let e = end_line.max(s + 1).min(lines.len()).min(s + 30);
        let mut content = String::new();
        for (i, line) in lines[s..e].iter().enumerate() {
            content.push_str(&format!("{:>4} | {line}\n", s + i + 1));
        }
        self.recent_viewports.retain(|v| v.uri != uri);
        self.recent_viewports.push_back(ViewportSnapshot {
            uri: uri.to_owned(),
            start_line: s,
            end_line: e,
            content,
            touched: self.touch_clock,
        });
        while self.recent_viewports.len() > 8 {
            self.recent_viewports.pop_front();
        }
    }

    /// Record recently yanked/copied code for cross-file intent inference.
    pub fn record_yank(&mut self, uri: &str, text: &str) {
        let trimmed = text.trim();
        // Neovim also reports each deleted character.
        if trimmed.chars().count() < 3 {
            return;
        }
        let truncated_lines: String = trimmed.lines().take(30).collect::<Vec<_>>().join("\n");
        let truncated: String = truncated_lines.chars().take(1_500).collect();
        self.recent_yank = Some(Yank { uri: uri.to_owned(), text: truncated, at: Instant::now(), edits_since: 0 });
    }

    /// Names around `cursor` that the project's own files don't explain, to ask the language server
    /// about. Each is given once.
    pub fn unresolved(&mut self, uri: &str, cursor: Position) -> Vec<Unresolved> {
        const AT_ONCE: usize = 6;
        let Some(document) = self.documents.get(uri) else { return Vec::new() };
        let known = self.resolved.entry(uri.to_owned()).or_default();
        known.retain(|_, resolution| resolution.holds_for(document, cursor.line));
        let mut names = Vec::new();
        // One declaration of that name leaves no doubt, unless it gives a value and not its type.
        let is_clear = |name: &str| match self.index.declarations_of(name) {
            [hit] => {
                let line = self.index.file(&hit.uri).and_then(|file| file.lines.get(hit.line));
                line.is_some_and(|line| !line.split_whitespace().take(3).any(|w| ["const", "static"].contains(&w)))
            }
            _ => false,
        };
        for name in names_near(&document.lines, cursor) {
            if names.len() >= AT_ONCE
                || known.contains_key(&name)
                || is_everyday(&name)
                || is_clear(&name)
            {
                continue;
            }
            let Some((position, is_call)) = nearest_use(&document.lines, cursor, &name) else { continue };
            let asked = Resolution { line: position.line, version: document.version, snippet: None };
            known.insert(name.clone(), asked);
            names.push(Unresolved { name, position, is_call });
        }
        names
    }

    /// The language server says that `name` in `uri`, or its type, is declared on line `at` of
    /// `lines`, which are those of `declared_in`.
    pub fn resolve(&mut self, uri: &str, name: &str, declared_in: &str, lines: &[String], at: usize) {
        let resolution = self.resolved.get_mut(uri).and_then(|known| known.get_mut(name));
        if let Some(resolution) = resolution.filter(|_| at < lines.len()) {
            resolution.snippet = Some(describe_declaration(declared_in, lines, at, format!("what `{name}` is")));
        }
    }

    /// Whether `name` occurs anywhere in the project.
    pub fn is_known_name(&self, name: &str) -> bool {
        self.index.is_known(name)
    }

    /// The text of a file that is open or part of the project.
    pub fn lines_of(&self, uri: &str) -> Option<&[String]> {
        let open = self.documents.get(uri).map(|document| document.lines.as_slice());
        open.or_else(|| self.index.file(uri).map(|file| file.lines.as_slice()))
    }

    pub fn update_diagnostics(&mut self, uri: &str, diagnostics: Vec<Diagnostic>, history: &EditHistory) {
        if let Some(doc) = self.documents.get_mut(uri) {
            let seen = |d: &Diagnostic| doc.first_seen.get(&d.message).copied().unwrap_or(history.now());
            doc.first_seen = diagnostics.iter().map(|d| (d.message.clone(), seen(d))).collect();
            doc.diagnostics = diagnostics;
            doc.diagnosed_at = history.now();
        }
    }

    /// The user saved `uri` themselves, so for now they are done with it.
    pub fn save_document(&mut self, uri: &str) {
        if let Some(doc) = self.documents.get_mut(uri) {
            doc.is_saved = true;
        }
    }

    /// Whether the editor shows an error on that line which is still to be dealt with there.
    pub(crate) fn has_error_at(&self, uri: &str, line: usize, history: &EditHistory) -> bool {
        self.documents.get(uri).is_some_and(|doc| {
            doc.diagnostics.iter().any(|d| d.range.start.line == line && !is_settled(d, doc, history))
        })
    }

    pub fn document(&self, uri: &str) -> Option<&DocumentState> {
        self.documents.get(uri)
    }

    /// Put other text into an open document, and return what was there. For a look at what a
    /// suggestion would lead to; put the old text back afterwards.
    pub(crate) fn swap_lines(&mut self, uri: &str, lines: Arc<Vec<String>>) -> Option<Arc<Vec<String>>> {
        let doc = self.documents.get_mut(uri)?;
        doc.code = OnceLock::new();
        Some(std::mem::replace(&mut doc.lines, lines))
    }

    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    /// Build a complete, prefix-cache-friendly `PredictionContext` for `uri` at `cursor`.
    /// Supports both open buffers and unopened files indexed on disk by `WorkspaceIndex`.
    pub fn build_context(
        &self,
        uri: &str,
        cursor: Position,
        trigger: TriggerKind,
        history: &EditHistory,
        config: &ContextConfig,
    ) -> Option<PredictionContext> {
        let owned_doc: DocumentState;
        let doc = if let Some(open) = self.documents.get(uri) {
            open
        } else {
            let lines = match self.index.file(uri) {
                Some(indexed) => Arc::new(indexed.lines.clone()),
                // What it will be like once it has been created.
                None if self.missing(uri, true, history).iter().any(|m| m.is_new && m.uri == uri) => {
                    Arc::new(vec![String::new()])
                }
                None => return None,
            };
            owned_doc = DocumentState {
                uri: uri.to_owned(),
                language_id: infer_language_from_uri(uri).to_owned(),
                opened: Arc::clone(&lines),
                lines,
                version: 0,
                cursor,
                diagnostics: Vec::new(),
                last_touched: self.touch_clock,
                diagnosed_at: 0,
                first_seen: HashMap::new(),
                is_saved: false,
                code: OnceLock::new(),
            };
            &owned_doc
        };

        let total_lines = doc.lines.len().max(1);
        let clamped_line = cursor.line.min(total_lines - 1);
        let line_len = doc.lines.get(clamped_line).map_or(0, |l| l.chars().count());
        let clamped_cursor = Position::new(clamped_line, cursor.column.min(line_len));

        // 16-line block-quantized editable window for KV-cache prefix stability across keystrokes.
        let raw_start = clamped_line.saturating_sub(config.editable_lines_above);
        let mut editable_start = (raw_start / 16) * 16;
        let raw_end = (clamped_line + config.editable_lines_below + 1).min(doc.lines.len());
        let mut editable_end = (raw_end.div_ceil(16) * 16)
            .min(doc.lines.len())
            .max(editable_start + 1)
            .min(doc.lines.len());
        if config.scope_aware_window && !doc.lines.is_empty() {
            (editable_start, editable_end) = snap_editable_bounds(&doc.lines, editable_start, editable_end, 8);
        }

        let editable_lines = if doc.lines.is_empty() {
            vec![String::new()]
        } else {
            doc.lines[editable_start..editable_end].to_vec()
        };

        // Quantize prefix start down to a 32-line boundary.
        let prefix_start = (editable_start.saturating_sub(config.prefix_lines) / 32) * 32;
        let file_prefix = doc.lines[prefix_start..editable_start].join("\n");
        let suffix_end = (editable_end + config.suffix_lines).min(doc.lines.len());
        let file_suffix = doc.lines[editable_end..suffix_end].join("\n");

        let changed_symbols = history.recent_changed_symbols(config.history_hunks);
        let removed_symbols = history.recent_removed_symbols(config.history_hunks);
        let breakages: Vec<Breakage> = history
            .recent_hunks(config.history_hunks)
            .into_iter()
            .filter_map(|hunk| Some(find_breakages(hunk, &self.documents.get(&hunk.uri)?.lines)))
            .flatten()
            .collect();
        // What the last edit is about, which may be repairing what one before it broke. That comes
        // before what is left from earlier.
        let mut latest = history.recent_changed_symbols(1);
        if let Some(last) = history.recent_hunks(1).pop() {
            let lines = || last.old_lines.iter().chain(&last.new_lines);
            let own = self.documents.get(&last.uri).map(|doc| find_breakages(last, &doc.lines)).unwrap_or_default();
            let is_about = |b: &&Breakage| own.contains(b) || lines().any(|line| b.is_mentioned_in(line));
            latest.extend(breakages.iter().filter(is_about).map(|b| b.name().to_owned()));
        }
        let broken = Broken {
            latest,
            affected: history.recent_affected_names(config.history_hunks),
            gone: self.gone_names(history, config.history_hunks),
            breakages,
            written: history.lines_with_later_changes(config.history_hunks),
        };
        // Adding a parameter called `id` changes no name long enough to search for, but it does
        // change every caller.
        let signature_changed = history.recent_hunks(1).last().is_some_and(|hunk| {
            // So does a new field, for everywhere a struct is built.
            hunk.uri == doc.uri
                && (hunk.new_lines.iter().any(|l| parse_declaration_name(l.trim()).is_some())
                    || is_in_type_with_fields(&doc.lines, hunk.start_line))
        });
        let local_symbols = extract_identifiers(&editable_lines);
        let imports = extract_import_tokens(&doc.lines);

        let (mut cross_file_snippets, mut jump_candidates) = self.gather_cross_file_signals(
            doc,
            clamped_cursor,
            editable_start,
            editable_end,
            &changed_symbols,
            &removed_symbols,
            &broken,
            signature_changed,
            &local_symbols,
            &imports,
            config,
            history,
        );

        for candidate in self.repeats(doc, history, config.history_hunks) {
            let is_same = |c: &JumpCandidate| {
                let (a, b) = (&c.target, &candidate.target);
                a.uri == b.uri && a.position.line == b.position.line
            };
            // Nearby it is there for the model to edit.
            let is_in_view = candidate.target.uri == doc.uri
                && (editable_start..editable_end).contains(&candidate.target.position.line);
            if !is_in_view {
                jump_candidates.retain(|c| !is_same(c));
                let comes_first = |c: &&JumpCandidate| {
                    (c.broken_by_edit, c.score) >= (candidate.broken_by_edit, candidate.score)
                };
                let at = jump_candidates.iter().take_while(comes_first).count();
                jump_candidates.insert(at, candidate);
            }
        }
        jump_candidates.truncate(config.max_jump_candidates);

        let is_asked = matches!(trigger, TriggerKind::Explicit | TriggerKind::Missing);
        // In the middle of a line this would change nothing, and in a long file it takes a while.
        let is_blank = doc.lines.iter().all(|line| line.trim().is_empty());
        let is_worth_a_look = is_at_rest(doc, clamped_cursor, trigger)
            || is_blank
            || self.filled_in.contains_key(uri)
            || jump_candidates.iter().any(|c| c.broken_by_edit);
        let mut missing = if is_worth_a_look { self.missing(uri, is_asked, history) } else { Vec::new() };
        if !self.documents.contains_key(uri) && !missing.iter().any(|m| m.uri == uri) {
            missing = self.missing(uri, true, history);
        }
        let to_write = missing.iter().find(|m| m.uri == uri).map(|m| self.to_write(doc, clamped_cursor, m));
        let to_write = to_write.or_else(|| (is_blank && self.goal.is_some()).then(|| self.first_draft(doc))?);
        // An error about something that is missing goes away when that is written.
        jump_candidates.retain(|c| {
            let at = |(uri, line): &(DocumentUri, usize)| *uri == c.target.uri && *line == c.target.position.line;
            c.target.cause != Cause::Error || !missing.iter().any(|m| m.uses.iter().any(at))
        });
        if to_write.as_ref().is_some_and(|w| w.is_here) || is_at_rest(doc, clamped_cursor, trigger) {
            // After what the last edit broke, which the user knows less about.
            let at = jump_candidates.iter().take_while(|c| c.broken_by_edit).count();
            let is_here = |m: &&Missing| m.uri == uri && to_write.as_ref().is_some_and(|w| w.is_here);
            let new = missing.iter().filter(|m| !is_here(m)).take(MOST_MISSING).map(offer);
            let blanks = self.blanks(uri, clamped_cursor.line, is_asked);
            let new = new.chain(blanks.iter().take(MOST_MISSING).map(|(uri, blank)| self.offer_blank(uri, blank)));
            jump_candidates.splice(at..at, new.collect::<Vec<_>>());
            jump_candidates.truncate(config.max_jump_candidates);
        }
        if let Some(ToWrite { users, beside, .. }) = &to_write {
            cross_file_snippets.retain(|s| !users.iter().chain(beside).any(|(uri, _)| *uri == s.uri));
        }

        // Without an edit there is nothing to carry on elsewhere.
        let last = history.recent_hunks(1).pop().filter(|_| !is_prose_file(uri));
        let far_lines = last.map(|last| {
            let edited: Vec<String> = last.old_lines.iter().chain(&last.new_lines).cloned().collect();
            far_lines(&doc.lines, doc.code(), uri, &(editable_start..editable_end), &edited)
        });
        let far_lines = far_lines.unwrap_or_default();

        let visible = prefix_start..suffix_end;
        let definitions = self.definitions_near(doc, clamped_cursor, visible, &cross_file_snippets, &imports);

        let mut diagnostics = Vec::new();
        // There is room for a few only, so take those closest to the cursor.
        let mut in_this_file: Vec<&Diagnostic> = doc.diagnostics.iter().filter(|d| !is_settled(d, doc, history)).collect();
        in_this_file.sort_by_key(|d| {
            (d.severity != DiagnosticSeverity::Error, d.range.start.line.abs_diff(clamped_cursor.line))
        });
        for d in in_this_file.into_iter().take(10) {
            diagnostics.push((doc.uri.clone(), d.clone()));
        }
        let mut other_uris: Vec<&String> = self.documents.keys().filter(|u| u.as_str() != uri).collect();
        other_uris.sort();
        for other_uri in other_uris {
            if let Some(other) = self.documents.get(other_uri) {
                for d in &other.diagnostics {
                    if d.severity == DiagnosticSeverity::Error && !is_settled(d, other, history) {
                        diagnostics.push((other.uri.clone(), d.clone()));
                    }
                }
            }
        }
        diagnostics.truncate(16);

        let recent_yank = self.recent_yank.as_ref().filter(|yank| yank.is_fresh());
        let recent_yank = recent_yank.map(|yank| (yank.uri.clone(), yank.text.clone()));

        Some(PredictionContext {
            uri: doc.uri.clone(),
            language_id: doc.language_id.clone(),
            document_version: doc.version,
            document: Arc::clone(&doc.lines),
            cursor: clamped_cursor,
            trigger,
            is_saved: doc.is_saved,
            last_edit: history.recent_hunks(1).last().filter(|h| h.uri == doc.uri).map(|h| LastEdit {
                start_line: h.start_line,
                old_lines: h.old_lines.clone(),
                new_lines: h.new_lines.clone(),
            }),
            cross_file_snippets,
            definitions,
            turned_down: Vec::new(),
            prefix_start_line: prefix_start,
            file_prefix,
            editable_start_line: editable_start,
            editable_end_line: editable_end,
            editable_lines,
            cursor_in_editable: Position::new(clamped_line - editable_start, clamped_cursor.column),
            far_lines,
            file_suffix,
            diagnostics,
            edit_trajectory: history.format_trajectory(config.history_hunks),
            recent_edits: history.recent_hunks(config.history_hunks).into_iter().cloned().collect(),
            jump_candidates,
            changed_symbols,
            refactor_signals: history.format_refactor_signals(config.history_hunks),
            recent_yank,
            git: self.git.clone(),
            goal: self.goal.clone(),
            era: self.era,
            to_write,
            blank: self.blank_at(uri, clamped_cursor.line),
            manifest: self.manifest_for(uri).map(|(at, manifest)| manifest.describe(at)),
        })
    }

    /// What the user's code uses and nobody has written yet, that of file `uri` first. Unless they
    /// asked, only what they have written since they opened a file counts: what is missing for
    /// longer may be missing for a reason.
    pub fn missing(&self, uri: &str, is_asked: bool, history: &EditHistory) -> Vec<Missing> {
        const MOST_FILES: usize = 5;
        // In the middle of something else they needn't hear about other files.
        let is_filling_in = self.filled_in.contains_key(uri) || !self.documents.contains_key(uri);
        let is_asked = is_asked || self.filled_in.get(uri) == Some(&true);
        let counts = |doc: &&DocumentState| {
            // What seems to be missing there may well be in a file that we can't see.
            !self.is_outside(&doc.uri)
                && (is_asked || (doc.lines != doc.opened && (doc.uri == uri || is_filling_in)))
        };
        let mut sources: Vec<&DocumentState> = self.documents.values().filter(counts).collect();
        sources.sort_by_key(|doc| (doc.uri != uri, std::cmp::Reverse(doc.last_touched)));
        // What they have just taken out is not missing.
        let removed = history.recent_removed_declarations(HUNKS_WITH_REMOVED);
        let project =
            Project { index: &self.index, manifests: &self.manifests, lines_of: &|uri| self.lines_of(uri) };
        let mut found: Vec<Missing> = Vec::new();
        for doc in sources.into_iter().take(MOST_FILES) {
            for mut missing in find_missing(&project, &doc.uri, &doc.diagnostics) {
                missing.names.retain(|name| !removed.contains(name));
                let is_wanted = is_asked || self.is_for_new_code(&missing);
                if missing.names.is_empty() || !is_wanted || (missing.is_new && !self.may_create(&missing.uri)) {
                    continue;
                }
                match found.iter_mut().find(|m| m.uri == missing.uri) {
                    Some(earlier) => earlier.join(missing),
                    None => found.push(missing),
                }
            }
        }
        found
    }

    /// Where the user left code out, that in file `uri` first, apart from where the cursor is. Unless
    /// they asked, only what they have written since they opened the file counts. One from before may
    /// be there for a reason, and people leave most of those alone.
    fn blanks(&self, uri: &str, cursor_line: usize, is_asked: bool) -> Vec<(DocumentUri, Blank)> {
        const MOST_FILES: usize = 5;
        let mut sources: Vec<&DocumentState> =
            self.documents.values().filter(|doc| is_asked || doc.lines != doc.opened).collect();
        sources.sort_by_key(|doc| (doc.uri != uri, std::cmp::Reverse(doc.last_touched)));
        let mut found = Vec::new();
        for doc in sources.into_iter().take(MOST_FILES) {
            for blank in find_blanks(&doc.lines, doc.code(), &doc.uri) {
                let is_here = doc.uri == uri && blank.line == cursor_line;
                if !is_here && (is_asked || !doc.opened.contains(&doc.lines[blank.line])) {
                    found.push((doc.uri.clone(), blank));
                }
            }
        }
        found
    }

    pub(crate) fn blank_at(&self, uri: &str, line: usize) -> Option<Blank> {
        let doc = self.documents.get(uri)?;
        // Most lines hold none of these, and looking at a whole long file takes a moment.
        let text = doc.lines.get(line)?.to_lowercase();
        if !["todo", "fixme", "implemented"].iter().any(|word| text.contains(word)) {
            return None;
        }
        find_blanks(&doc.lines, doc.code(), uri).into_iter().find(|blank| blank.line == line)
    }

    /// A jump to `blank` in `uri`.
    fn offer_blank(&self, uri: &str, blank: &Blank) -> JumpCandidate {
        let text = self.lines_of(uri).and_then(|lines| lines.get(blank.line)).cloned().unwrap_or_default();
        let reason = match (&blank.says, &blank.name) {
            (Some(says), _) => format!("fill in: {says}"),
            (None, Some(name)) => format!("fill in `{name}`"),
            (None, None) => "fill in what is left out".to_owned(),
        };
        JumpCandidate {
            target: JumpTarget {
                uri: uri.to_owned(),
                position: Position::new(blank.line, text.trim_end().chars().count()),
                reason: Some(reason),
                preview: Some(text),
                is_new: false,
                cause: Cause::Blank,
            },
            score: 90,
            broken_by_edit: false,
            is_missing: true,
        }
    }

    /// Whether something is still to be written in `uri`, for someone in `from`.
    pub(crate) fn is_missing(&self, uri: &str, from: &str, history: &EditHistory) -> bool {
        self.missing(from, true, history).iter().any(|m| m.uri == uri)
    }

    /// Whether the file `uri` still says the same as `text`, which `to_write` took from it.
    pub(crate) fn reads_like(&self, uri: &str, text: &str) -> bool {
        let words = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        self.lines_of(uri).is_some_and(|lines| words(&start_of(lines)) == words(text))
    }

    /// The user follows a jump to `uri`.
    pub(crate) fn go_to(&mut self, uri: &str, history: &EditHistory) {
        if let Some(missing) = self.missing(uri, true, history).iter().find(|missing| missing.uri == uri) {
            self.filled_in.insert(uri.to_owned(), !self.is_for_new_code(missing));
        }
    }

    /// Where the user was to write something missing in `uri`, if that is a file with nothing in it.
    pub(crate) fn left_unwritten(&mut self, uri: &str) -> Option<Position> {
        self.filled_in.remove(uri)?;
        let is_blank = self.documents.get(uri)?.lines.iter().all(|line| line.trim().is_empty());
        is_blank.then(Position::default)
    }

    /// Whether the user has just begun to use something from `missing`. What was used before they
    /// opened the file may be there in a way that we don't see.
    fn is_for_new_code(&self, missing: &Missing) -> bool {
        let mut users: Vec<&DocumentUri> = missing.uses.iter().map(|(uri, _)| uri).collect();
        users.dedup();
        users.iter().filter_map(|uri| self.documents.get(*uri)).any(|doc| {
            missing.names.iter().any(|name| !doc.opened.iter().any(|line| line.contains(name.as_str())))
        })
    }

    fn may_create(&self, uri: &str) -> bool {
        let Some(root) = self.index.root() else { return true };
        let mut known = self.may_create.lock().expect("no panic while it is held");
        *known.entry(uri.to_owned()).or_insert_with(|| crate::project::may_create(root, uri, &self.ignored))
    }

    /// What `missing` says to write in `doc`, with the code that uses it.
    fn to_write(&self, doc: &DocumentState, cursor: Position, missing: &Missing) -> ToWrite {
        const MOST_CHARS: usize = 12_000;
        const MOST_BESIDE: usize = 4;
        let mut budget = MOST_CHARS;
        let mut take = |uri: &str| {
            let lines = self.lines_of(uri)?;
            let text = start_of(lines);
            budget = budget.checked_sub(text.len())?;
            Some((uri.to_owned(), text))
        };
        let mut uris: Vec<&String> = missing.uses.iter().map(|(uri, _)| uri).filter(|uri| **uri != doc.uri).collect();
        uris.dedup();
        let users: Vec<(DocumentUri, String)> = uris.iter().filter_map(|uri| take(uri)).collect();
        let mut beside: Vec<String> = Vec::new();
        for uri in uris {
            for name in names_in_code(self.lines_of(uri).unwrap_or_default(), uri) {
                if let [hit] = self.index.declarations_of(&name)
                    && hit.uri != doc.uri
                    && !users.iter().any(|(uri, _)| *uri == hit.uri)
                    && !beside.contains(&hit.uri)
                {
                    beside.push(hit.uri.clone());
                }
            }
        }
        // What they are working on too comes first.
        beside.sort_by_key(|uri| std::cmp::Reverse(self.documents.get(uri).map(|doc| doc.last_touched)));
        beside.truncate(MOST_BESIDE);
        let is_blank = doc.lines.iter().all(|line| line.trim().is_empty());
        let is_at_end = doc.lines.get(cursor.line).is_none_or(|line| cursor.column >= line.chars().count());
        let first = if is_blank { missing.names.len() } else { 1 };
        ToWrite {
            names: missing.names[..first].to_vec(),
            later: missing.names[first..].to_vec(),
            is_blank,
            is_here: is_blank || (is_at_end && cursor.line.abs_diff(missing.position.line) <= 1),
            beside: beside.iter().filter_map(|uri| take(uri)).collect(),
            users,
        }
    }

    /// A new file that nothing uses yet, which only the user's goal says something about.
    fn first_draft(&self, doc: &DocumentState) -> Option<ToWrite> {
        const MOST_CHARS: usize = 12_000;
        const MOST_BESIDE: usize = 4;
        // Someone who has just emptied a file doesn't want one written.
        let was_blank = doc.opened.iter().all(|line| line.trim().is_empty());
        if !is_source_file(&doc.uri) || !was_blank {
            return None;
        }
        let mut others: Vec<&DocumentState> = self.documents.values().filter(|other| other.uri != doc.uri).collect();
        others.sort_by_key(|other| (std::cmp::Reverse(other.last_touched), &other.uri));
        let mut budget = MOST_CHARS;
        let beside = others.into_iter().take(MOST_BESIDE).filter_map(|other| {
            let text = start_of(&other.lines);
            budget = budget.checked_sub(text.len())?;
            (!text.trim().is_empty()).then(|| (other.uri.clone(), text))
        });
        let beside = beside.collect();
        Some(ToWrite { names: Vec::new(), later: Vec::new(), is_blank: true, is_here: true, users: Vec::new(), beside })
    }

    /// Where the user's last edits are due again, closest first.
    fn repeats(&self, doc: &DocumentState, history: &EditHistory, limit: usize) -> Vec<JumpCandidate> {
        /// Code that is in more places than this is common, and changing it in one says little.
        const MOST_PLACES: usize = 8;
        let mut found = Vec::new();
        for (age, hunk) in history.recent_hunks(limit).into_iter().rev().enumerate() {
            let Some(repeat) = Repeat::of(hunk) else { continue };
            // The rarest of its names leads there without reading the whole project.
            let names = repeat.names(&hunk.uri);
            let Some(hits) = names.iter().map(|name| self.index.places_of(name)).min_by_key(|hits| hits.len()) else {
                continue;
            };
            let is_place = |hit: &&SymbolHit| {
                related(&extension_of(&hit.uri), &extension_of(&hunk.uri))
                    && repeat.is_at(self.lines_of(&hit.uri).unwrap_or_default(), hit.line)
            };
            let mut places: Vec<(&String, usize)> = hits.iter().filter(is_place).map(|hit| (&hit.uri, hit.line)).collect();
            if places.len() > MOST_PLACES {
                continue;
            }
            places.sort_by_key(|(uri, at)| (**uri != doc.uri, **uri != hunk.uri, uri.as_str(), at.abs_diff(hunk.start_line)));
            let is_only_place = places.len() == 1;
            found.extend(places.into_iter().map(|(uri, at)| {
                // In the file where they were, they have seen it if they went on to something else.
                // In another file, one place is a loose end, and several are a pattern.
                let is_due = if *uri == hunk.uri { age == 0 } else { is_only_place };
                let line = &self.lines_of(uri).unwrap_or_default()[at];
                JumpCandidate {
                    target: JumpTarget {
                        uri: uri.clone(),
                        position: Position::new(at, line.chars().take_while(|c| c.is_whitespace()).count()),
                        reason: Some("the same code as you have just changed".to_owned()),
                        preview: Some(line.trim().to_owned()),
                        is_new: false,
                        cause: Cause::Other,
                    },
                    score: 150,
                    broken_by_edit: is_due,
                    is_missing: false,
                }
            }));
        }
        found
    }

    /// Names that the last `limit` edits took away.
    fn gone_names(&self, history: &EditHistory, limit: usize) -> Vec<Gone> {
        let mut gone = Vec::new();
        for hunk in history.recent_hunks(limit) {
            let lines = self.lines_of(&hunk.uri).unwrap_or_default();
            for name in hunk.removed_declarations() {
                let declares = |line: &&String| line.contains(name.as_str());
                let is_declared = |line: &String| declared_name(line).as_ref() == Some(&name);
                let is_field = is_in_type_with_fields(lines, hunk.start_line);
                let owner = || parse_declaration_name(enclosing_declaration(lines, hunk.start_line)?.trim());
                let of_type = if is_field { owner().map(|owner| (hunk.uri.clone(), owner)) } else { None };
                let within = if hunk.old_lines.iter().any(is_declared) || is_field {
                    // The same name may still be declared elsewhere, and that may be the one in use.
                    let related = |hit: &SymbolHit| related(&extension_of(&hit.uri), &extension_of(&hunk.uri));
                    if self.index.declarations_of(&name).iter().any(related) {
                        continue;
                    }
                    None
                } else {
                    let indent = hunk.old_lines.iter().find(declares).map_or(0, |line| indent_of(line));
                    Some((hunk.uri.clone(), hunk.start_line, indent))
                };
                gone.push(Gone { name, within, of_type });
            }
        }
        gone
    }

    /// The closest manifest above the file `uri`.
    fn manifest_for(&self, uri: &str) -> Option<(&DocumentUri, &Manifest)> {
        self.manifests.iter().filter(|(at, _)| covers(at, uri)).max_by_key(|(at, _)| at.len())
    }

    /// Find what the names around the cursor stand for. `visible` lines of the file, and what is in
    /// `shown`, are in the prompt already.
    fn definitions_near(
        &self,
        active: &DocumentState,
        cursor: Position,
        visible: std::ops::Range<usize>,
        shown: &[ContextSnippet],
        imports: &BTreeSet<String>,
    ) -> Vec<ContextSnippet> {
        let mut found: Vec<ContextSnippet> = Vec::new();
        let mut budget = MAX_DEFINITION_CHARS;
        for (uri, line) in self.names_being_typed(active, cursor, imports) {
            let Some(lines) = self.lines_of(&uri) else { continue };
            // What it is called and takes is enough to choose by.
            let snippet = make_snippet(&uri, lines, line..line + 1, "begins like what is being typed".into(), 0);
            let is_visible = uri == active.uri && visible.contains(&line);
            let is_part = |s: &ContextSnippet| s.uri == uri && (s.start_line..s.end_line).contains(&line);
            if !is_visible && !shown.iter().any(is_part) {
                budget = budget.saturating_sub(snippet.content.len());
                found.push(snippet);
            }
        }
        let most = found.len() + MAX_DEFINITIONS;
        let near = names_near(&active.lines, cursor);
        // What the goal calls by its name in the code matters wherever they are.
        let in_goal: Vec<String> = self.goal.iter().flat_map(|goal| names_in_text(goal)).filter(|name| !near.contains(name)).collect();
        for name in near.into_iter().chain(in_goal) {
            if found.len() >= most {
                break;
            }
            let covers = |snippet: &ContextSnippet| {
                let is_visible = snippet.uri == active.uri && visible.contains(&snippet.start_line);
                let is_part = |s: &ContextSnippet| {
                    s.uri == snippet.uri && s.start_line <= snippet.start_line && snippet.end_line <= s.end_line
                };
                is_visible || shown.iter().chain(&found).any(is_part)
            };
            // The language server knows best. It can tell what a variable is.
            let resolution = self.resolved.get(&active.uri).and_then(|known| known.get(&name));
            let resolution = resolution.filter(|resolution| resolution.holds_for(active, cursor.line));
            if let Some(snippet) = resolution.and_then(|resolution| resolution.snippet.as_ref()) {
                if !covers(snippet)
                    && let Some(left) = budget.checked_sub(snippet.content.len())
                {
                    budget = left;
                    found.push(snippet.clone());
                }
                continue;
            }
            // A name that many places declare, like `new`, says nothing without its type.
            let extension = |uri: &str| uri.rsplit('.').next().unwrap_or_default().to_owned();
            let is_near = |uri: &str| uri == active.uri || uri_matches_imports(uri, imports);
            let hits = self.index.declarations_of(&name);
            let same_language: Vec<_> =
                hits.iter().filter(|h| related(&extension(&h.uri), &extension(&active.uri))).collect();
            let near: Vec<_> = same_language.iter().copied().filter(|h| is_near(&h.uri)).collect();
            let candidates = if near.is_empty() { same_language } else { near };
            if candidates.len() > 2 {
                continue;
            }
            for hit in candidates {
                let open = self.documents.get(&hit.uri).map(|d| &*d.lines);
                let Some(lines) = open.or_else(|| self.index.file(&hit.uri).map(|f| &f.lines)) else { continue };
                if hit.uri == active.uri && visible.contains(&hit.line) {
                    continue;
                }
                let snippet = describe_declaration(&hit.uri, lines, hit.line, format!("defines `{name}`"));
                let is_part = |s: &ContextSnippet| {
                    s.uri == hit.uri && s.start_line <= hit.line && snippet.end_line <= s.end_line
                };
                if shown.iter().chain(&found).any(is_part) {
                    continue;
                }
                if let Some(left) = budget.checked_sub(snippet.content.len()) {
                    budget = left;
                    found.push(snippet);
                }
            }
        }
        found
    }

    /// Where the names are declared that the word in front of the cursor may become, the likeliest
    /// first. Nothing if it is a name already.
    fn names_being_typed(
        &self,
        active: &DocumentState,
        cursor: Position,
        imports: &BTreeSet<String>,
    ) -> Vec<(DocumentUri, usize)> {
        const LEAST_TYPED: usize = 3;
        const MOST_OFFERED: usize = 4;
        const MOST_LOOKED_AT: usize = 400;
        let Some(line) = active.lines.get(cursor.line) else { return Vec::new() };
        let is_word = |c: &char| c.is_alphanumeric() || *c == '_';
        let before: Vec<char> = line.chars().take(cursor.column).collect();
        let typed: String = before[before.iter().rposition(|c| !is_word(c)).map_or(0, |i| i + 1)..].iter().collect();
        let is_done = line.chars().nth(cursor.column).as_ref().is_some_and(is_word)
            || !self.index.declarations_of(&typed).iter().all(|hit| hit.uri == active.uri && hit.line == cursor.line);
        // The name of something new is up to them.
        let is_new = declared_name(line).is_some_and(|name| name == typed);
        if typed.chars().count() < LEAST_TYPED || is_done || is_new {
            return Vec::new();
        }
        let extension = |uri: &str| uri.rsplit('.').next().unwrap_or_default().to_owned();
        let mut offered: Vec<((bool, bool, usize), &SymbolHit)> = self
            .index
            .declarations_after(&typed)
            .flat_map(|(name, hits)| hits.iter().map(move |hit| (name, hit)))
            .take(MOST_LOOKED_AT)
            .filter(|(_, hit)| related(&extension(&hit.uri), &extension(&active.uri)))
            .map(|(name, hit)| {
                let is_near = hit.uri == active.uri || uri_matches_imports(&hit.uri, imports);
                ((!is_near, !self.documents.contains_key(&hit.uri), name.len()), hit)
            })
            .collect();
        offered.sort_by_key(|(order, _)| *order);
        offered.into_iter().take(MOST_OFFERED).map(|(_, hit)| (hit.uri.clone(), hit.line)).collect()
    }

    #[allow(clippy::too_many_arguments, reason = "internal context gathering helper with explicit signals")]
    fn gather_cross_file_signals(
        &self,
        active: &DocumentState,
        cursor: Position,
        editable_start: usize,
        editable_end: usize,
        changed_symbols: &BTreeSet<String>,
        removed_symbols: &BTreeSet<String>,
        broken: &Broken,
        signature_changed: bool,
        local_symbols: &BTreeSet<String>,
        imports: &BTreeSet<String>,
        config: &ContextConfig,
        history: &EditHistory,
    ) -> (Vec<ContextSnippet>, Vec<JumpCandidate>) {
        let mut raw_snippets: Vec<ContextSnippet> = Vec::new();
        let mut candidates: Vec<JumpCandidate> = Vec::new();

        // An error counts as the user's own doing when it, or its line, names something they edited.
        let enclosing_names = extract_enclosing_declaration_symbols(&active.lines, cursor.line);
        let is_broken_by_edit = |uri: &str, diag: &Diagnostic, line: Option<&String>| {
            // They know about an error in a line that they have just written themselves.
            let changed = line.and_then(|line| broken.changed_since(uri, line)).unwrap_or(changed_symbols);
            let mentions = |text: &str| {
                first_matching_symbol(text, changed).is_some()
                    || (!changed.is_empty() && first_matching_symbol(text, &enclosing_names).is_some())
            };
            diag.severity == DiagnosticSeverity::Error
                && (mentions(&diag.message) || line.is_some_and(|l| mentions(l)))
        };

        // 1. Same-file jump candidates outside the editable window.
        for diag in active.diagnostics.iter().filter(|d| can_be_mended(d) && !is_settled(d, active, history)) {
            if diag.range.start.line < editable_start || diag.range.start.line >= editable_end {
                let preview = active.lines.get(diag.range.start.line).cloned();
                let score = if diag.severity == DiagnosticSeverity::Error { 120 } else { 60 };
                candidates.push(JumpCandidate {
                    target: JumpTarget {
                        uri: active.uri.clone(),
                        position: diag.range.start,
                        reason: Some(format!("diagnostic: {}", diag.message)),
                        preview,
                        is_new: false,
                        cause: Cause::Error,
                    },
                    score,
                    broken_by_edit: is_broken_by_edit(&active.uri, diag, active.lines.get(diag.range.start.line)),
                    is_missing: false,
                });
            }
        }
        if !changed_symbols.is_empty() || signature_changed || !broken.breakages.is_empty() {
            let enclosing_symbols = extract_enclosing_declaration_symbols(&active.lines, cursor.line);
            let mut same_file_query = broken.affected.clone();
            same_file_query.extend(broken.breakages.iter().map(|b| b.name().to_owned()));
            for sym in &enclosing_symbols {
                same_file_query.insert(sym.clone());
            }
            for (idx, (line, code)) in active.lines.iter().zip(active.code()).enumerate() {
                if idx >= editable_start && idx < editable_end {
                    continue;
                }
                if let Some(sym) = first_matching_symbol(code, &same_file_query) {
                    let is_direct = broken.affected.contains(&sym);
                    let dist = idx.abs_diff(cursor.line);
                    let proximity_bonus = 40u32.saturating_sub((dist / 10) as u32);
                    let base = if is_direct { 70 } else { 65 };
                    candidates.push(JumpCandidate {
                        target: JumpTarget {
                            uri: active.uri.clone(),
                            position: Position::new(idx, find_symbol_col(line, &sym)),
                            reason: Some(if is_direct {
                                format!("references recently edited symbol `{sym}`")
                            } else {
                                format!("same-file call site of modified `{sym}`")
                            }),
                            preview: Some(line.trim().to_owned()),
                            is_new: false,
                            cause: Cause::Other,
                        },
                        score: base + proximity_bonus,
                        broken_by_edit: broken.is_at(&sym, &active.uri, &active.lines, idx),
                        is_missing: false,
                    });
                }
            }
        }

        // 2. Recently viewed viewport snapshots in other files (Supermaven passive context).
        for vp in &self.recent_viewports {
            if vp.uri == active.uri {
                continue;
            }
            let recency_score = if vp.touched + 6 >= self.touch_clock { 65 } else { 40 };
            raw_snippets.push(ContextSnippet {
                uri: vp.uri.clone(),
                start_line: vp.start_line,
                end_line: vp.end_line,
                content: vp.content.clone(),
                reason: "recently viewed viewport".to_owned(),
                score: recency_score,
            });
        }

        // 3. Cross-file snippets & jump candidates across all other open buffers.
        let mut wanted = changed_symbols.clone();
        wanted.extend(broken.breakages.iter().map(|b| b.name().to_owned()));
        if signature_changed {
            wanted.extend(extract_enclosing_declaration_symbols(&active.lines, cursor.line));
        }
        let mut open_uris: BTreeSet<String> = BTreeSet::new();
        open_uris.insert(active.uri.clone());

        for (other_uri, other) in &self.documents {
            if other_uri == &active.uri {
                continue;
            }
            open_uris.insert(other_uri.clone());
            let import_boost = if uri_matches_imports(other_uri, imports) { 35 } else { 0 };
            let recency_boost = if other.last_touched + 10 >= self.touch_clock { 15 } else { 0 };

            for diag in other.diagnostics.iter().filter(|d| can_be_mended(d) && !is_settled(d, other, history)) {
                let sev_score = match diag.severity {
                    DiagnosticSeverity::Error => 140,
                    DiagnosticSeverity::Warning => 75,
                    _ => 30,
                };
                let score = sev_score + import_boost + recency_boost;
                let line = diag.range.start.line.min(other.lines.len().saturating_sub(1));
                candidates.push(JumpCandidate {
                    target: JumpTarget {
                        uri: other.uri.clone(),
                        position: diag.range.start,
                        reason: Some(format!("{}: {}", severity_label(diag.severity), diag.message)),
                        preview: other.lines.get(line).map(|l| l.trim().to_owned()),
                        is_new: false,
                        cause: Cause::Error,
                    },
                    score,
                    broken_by_edit: is_broken_by_edit(other_uri, diag, other.lines.get(line)),
                    is_missing: false,
                });
                raw_snippets.push(make_window_snippet(
                    &other.uri,
                    &other.lines,
                    line,
                    4,
                    format!("diagnostic: {}", diag.message),
                    score,
                ));
            }

            let mut matched_lines: BTreeMap<usize, (String, u32)> = BTreeMap::new();
            for (idx, (line, code)) in other.lines.iter().zip(other.code()).enumerate() {
                if let Some(sym) = first_matching_symbol(line, &wanted) {
                    let removed_boost = if removed_symbols.contains(&sym) { 25 } else { 0 };
                    let score = 95 + import_boost + recency_boost + removed_boost;
                    matched_lines.entry(idx).or_insert((format!("uses changed symbol `{sym}`"), score));
                    // Text in a string may be good to know about, but it is no use of the name.
                    let Some(sym) = first_matching_symbol(code, &wanted).filter(|sym| broken.is_reason_to_go(sym)) else {
                        continue;
                    };
                    candidates.push(JumpCandidate {
                        target: JumpTarget {
                            uri: other.uri.clone(),
                            position: Position::new(idx, find_symbol_col(line, &sym)),
                            reason: Some(format!("cross-file reference to `{sym}`")),
                            preview: Some(line.trim().to_owned()),
                            is_new: false,
                            cause: Cause::Other,
                        },
                        score,
                        broken_by_edit: broken.is_at(&sym, &other.uri, &other.lines, idx),
                        is_missing: false,
                    });
                } else if import_boost > 0
                    && let Some(sym) = first_matching_symbol(line, local_symbols)
                {
                    let score = 45 + import_boost + recency_boost;
                    matched_lines.entry(idx).or_insert((format!("imported symbol `{sym}`"), score));
                }
            }

            // One snippet for matches that are close together, up to a size.
            let mut windows: Vec<(usize, usize, String, u32)> = Vec::new();
            for (line, (reason, score)) in matched_lines {
                match windows.last_mut() {
                    Some((first, last, _, best)) if line <= *last + 8 && line - *first < 32 => {
                        *last = line;
                        *best = score.max(*best);
                    }
                    _ => windows.push((line, line, reason, score)),
                }
            }
            for (first, last, reason, score) in windows {
                let (center, radius) = (first.midpoint(last), (last - first).div_ceil(2) + 4);
                raw_snippets.push(make_window_snippet(&other.uri, &other.lines, center, radius, reason, score));
            }
        }

        // 4. Unopened workspace files on disk via `WorkspaceIndex`!
        if (!wanted.is_empty() || signature_changed) && self.index.file_count() > 0 {
            let enclosing_symbols = extract_enclosing_declaration_symbols(&active.lines, cursor.line);
            let mut query_symbols = wanted.clone();
            for sym in &enclosing_symbols {
                query_symbols.insert(sym.clone());
            }
            let disk_hits = self.index.find_symbol_hits(&query_symbols, &open_uris, 16);
            for (sym, hit) in disk_hits {
                let Some(indexed) = self.index.file(&hit.uri) else { continue };
                let import_boost = if uri_matches_imports(&hit.uri, imports) { 25 } else { 0 };
                let is_direct = changed_symbols.contains(&sym);
                let removed_boost = if removed_symbols.contains(&sym) { 25 } else { 0 };
                let base_score = if is_direct { 85 } else { 80 };
                let score = base_score + import_boost + removed_boost;
                let line_text = indexed.lines.get(hit.line).map(|l| l.as_str()).unwrap_or("");
                let is_used = || indexed.code().get(hit.line).is_some_and(|code| places_of(code, &sym).next().is_some());
                let reason = if is_direct {
                    format!("workspace file references edited symbol `{sym}`")
                } else {
                    format!("workspace file references enclosing declaration `{sym}`")
                };
                if (enclosing_symbols.contains(&sym) || broken.is_reason_to_go(&sym)) && is_used() {
                    candidates.push(JumpCandidate {
                        target: JumpTarget {
                            uri: hit.uri.clone(),
                            position: Position::new(hit.line, find_symbol_col(line_text, &sym)),
                            reason: Some(reason),
                            preview: Some(line_text.trim().to_owned()),
                            is_new: false,
                            cause: Cause::Other,
                        },
                        score,
                        broken_by_edit: broken.is_at(&sym, &hit.uri, &indexed.lines, hit.line),
                        is_missing: false,
                    });
                }
                raw_snippets.push(make_window_snippet(
                    &hit.uri,
                    &indexed.lines,
                    hit.line,
                    3,
                    if is_direct {
                        format!("unopened workspace file uses `{sym}`")
                    } else {
                        format!("unopened workspace file uses enclosing `{sym}`")
                    },
                    score,
                ));
            }
        }

        // 5. Compact outlines of unopened modules directly imported by the active file.
        if !imports.is_empty() && self.index.file_count() > 0 {
            // On an import, what the module there has to offer comes first.
            let here = extract_import_tokens(active.lines.get(cursor.line..=cursor.line).unwrap_or_default());
            let being_imported = self.index.find_exports(&here, &active.uri, 2);
            let imported = self.index.find_imported_outlines(imports, &open_uris, 3);
            let is_here = |uri: &str| being_imported.iter().any(|(here, _)| here == uri);
            let others: Vec<_> = imported.into_iter().filter(|(uri, _)| !is_here(uri)).collect();
            for (uri, outline, score) in (being_imported.into_iter().map(|(uri, outline)| (uri, outline, 150)))
                .chain(others.into_iter().map(|(uri, outline)| (uri, outline, 60)))
            {
                let end_line = outline.lines().count();
                raw_snippets.push(ContextSnippet {
                    uri,
                    start_line: 0,
                    end_line,
                    content: outline,
                    reason: "imported module outline".to_owned(),
                    score,
                });
            }
        }

        // Select highest-scoring snippets within char budget, then sort deterministically
        // by `(uri, start_line)` so the prompt prefix stays KV-cache stable across keystrokes!
        raw_snippets.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.uri.cmp(&b.uri)));
        let mut chosen = Vec::new();
        let mut used_chars = 0usize;
        for snip in raw_snippets {
            if used_chars + snip.content.len() > config.cross_file_char_budget && !chosen.is_empty() {
                continue;
            }
            if chosen.iter().any(|c: &ContextSnippet| c.uri == snip.uri && c.start_line <= snip.end_line && snip.start_line <= c.end_line) {
                continue;
            }
            used_chars += snip.content.len();
            chosen.push(snip);
        }
        chosen.sort_by(|a, b| a.uri.cmp(&b.uri).then_with(|| a.start_line.cmp(&b.start_line)));

        // Deduplicate & rank jump candidates. The place that uses a name needs the follow-up, not
        // the import of it, unless the name itself is gone.
        for candidate in &mut candidates {
            if candidate.broken_by_edit {
                let JumpTarget { reason, preview, .. } = &candidate.target;
                let is_about_it = |text: &String| first_matching_symbol(text, &broken.latest).is_some();
                let is_latest = [reason, preview].into_iter().flatten().any(is_about_it);
                candidate.score += if is_latest { 200 } else { 30 };
            }
            let preview = candidate.target.preview.as_deref().unwrap_or_default();
            if !candidate.broken_by_edit && is_import_line(preview) {
                candidate.score = candidate.score.saturating_sub(40);
            }
        }
        candidates.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.target.uri.cmp(&b.target.uri)));
        let mut deduped: Vec<JumpCandidate> = Vec::new();
        for cand in candidates {
            let is_same_place = |d: &&mut JumpCandidate| {
                d.target.uri == cand.target.uri && d.target.position.line.abs_diff(cand.target.position.line) <= 2
            };
            if let Some(same) = deduped.iter_mut().find(is_same_place) {
                same.broken_by_edit |= cand.broken_by_edit;
                continue;
            }
            deduped.push(cand);
            if deduped.len() >= config.max_jump_candidates {
                break;
            }
        }

        (chosen, deduped)
    }
}

fn extension_of(uri: &str) -> String {
    uri.rsplit('.').next().unwrap_or_default().to_owned()
}

/// Whether `error` can go away with an edit where it is. A library that isn't there has to be installed.
fn can_be_mended(error: &Diagnostic) -> bool {
    let message = error.message.as_str();
    let is_absent = ["no required module provides package", "missing go.sum entry", "could not be resolved", "Do you need to install"].iter().any(|text| message.contains(text));
    let is_library = || message.split(['"', '\'']).nth(1).is_some_and(|name| !name.starts_with(['.', '/']));
    !(is_absent || message.contains("Cannot find module") && is_library())
}

/// Whether edits made since the editor found `error` in `doc` have probably dealt with it. It takes
/// the language server a moment to notice.
fn is_settled(error: &Diagnostic, doc: &DocumentState, history: &EditHistory) -> bool {
    let first_seen = doc.first_seen.get(&error.message).copied().unwrap_or(doc.diagnosed_at);
    let edits: Vec<&EditHunk> = history.since(first_seen).collect();
    if edits.is_empty() {
        return false;
    }
    // Half a line is no valid code. It was finished since.
    let says = |text: &str| error.message.contains(text);
    let is_syntax = error.message.starts_with("expected ") || ["found 'EOF'", "' expected", "syntax error", "nexpected token", "was never closed"].into_iter().any(says);
    if is_syntax && !says("argument") && history.since(doc.diagnosed_at).any(|edit| edit.uri == doc.uri) {
        return true;
    }
    let name = unknown_name(error);
    let import = doc.lines.get(error.range.start.line).filter(|line| is_import_line(line));
    edits.iter().any(|edit| {
        let declares = |lines: &[String]| name.as_ref().is_some_and(|name| lines.iter().any(|line| is_declared_by(line, name)));
        let is_module = |line: &String| {
            let (folder, _) = edit.uri.rsplit_once('/').unwrap_or_default();
            let names = [module_name(&edit.uri), folder.rsplit('/').next().unwrap_or_default().to_owned()];
            edit.uri != doc.uri && names.iter().any(|name| !name.is_empty() && places_of(line, name).next().is_some())
        };
        declares(&edit.new_lines) && !declares(&edit.old_lines) || import.is_some_and(is_module)
    })
}

/// Whether `line` declares `name`, which may be a field.
fn is_declared_by(line: &str, name: &str) -> bool {
    let is_first = || {
        let line = ["pub ", "public ", "readonly ", "private "].iter().fold(line.trim(), |line, word| line.strip_prefix(word).unwrap_or(line));
        line.strip_prefix(name).is_some_and(|rest| rest.starts_with([' ', ':', '?']))
    };
    declared_name(line).as_deref() == Some(name) || is_first()
}

/// Whether the user has finished a line, so that it is fine to point out what else is to do. With the
/// cursor on an empty line, Tab indents, unless that is the last one, after all of the code.
fn is_at_rest(doc: &DocumentState, cursor: Position, trigger: TriggerKind) -> bool {
    if matches!(trigger, TriggerKind::Explicit | TriggerKind::Missing | TriggerKind::AfterAccept) {
        return true;
    }
    let Some(line) = doc.lines.get(cursor.line) else { return false };
    let is_line_end = cursor.column == line.chars().count();
    let is_finished = line.ends_with([')', '}', ']', ';', ',', '"', '\'', '`', '>']) || line.ends_with(char::is_alphanumeric);
    let is_after_all = || {
        let mut above = doc.lines[..cursor.line].iter().rev();
        cursor.line + 1 == doc.lines.len() && line.is_empty() && above.next().is_some_and(|above| above.starts_with(['}', ')', ']']))
    };
    let mut open = 0;
    (doc.is_saved || is_line_end && is_finished || is_after_all()) && {
        for c in doc.code().iter().flat_map(|line| line.chars()) {
            open += match c {
                '(' | '[' | '{' => 1,
                ')' | ']' | '}' => -1,
                _ => 0,
            };
        }
        open == 0
    }
}

/// Words in a text for people that can only be names from code: `parse_url`, `parseUrl` and whatever
/// stands between backticks.
fn names_in_text(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (i, part) in text.split('`').enumerate() {
        for word in part.split(|c: char| !c.is_alphanumeric() && c != '_') {
            let is_mixed = word.contains('_') || word.chars().skip(1).any(char::is_uppercase) && word.chars().any(char::is_lowercase);
            if word.len() >= 3 && (i % 2 == 1 || is_mixed) && !names.iter().any(|name| name == word) {
                names.push(word.to_owned());
            }
        }
    }
    names
}

/// As much of a file as goes into the instructions for a draft.
fn start_of(lines: &[String]) -> String {
    const MOST_LINES: usize = 220;
    lines[..lines.len().min(MOST_LINES)].join("\n")
}

/// A jump to where `missing` belongs.
fn offer(missing: &Missing) -> JumpCandidate {
    // A new file is written as a whole, and otherwise they go from piece to piece.
    let most = if missing.position == Position::default() { 3 } else { 1 };
    let mut names: Vec<String> = missing.names.iter().take(most).map(|name| format!("`{name}`")).collect();
    if missing.names.len() > most && most > 1 {
        names.push("more".to_owned());
    }
    let last = names.pop().unwrap_or_default();
    let names = if names.is_empty() { last } else { format!("{} and {last}", names.join(", ")) };
    let user = missing.uses.first().map_or("", |(uri, _)| uri.rsplit('/').next().unwrap_or(uri));
    JumpCandidate {
        target: JumpTarget {
            uri: missing.uri.clone(),
            position: missing.position,
            reason: Some(format!("write {names} for {user}")),
            preview: None,
            is_new: missing.is_new,
            cause: Cause::Missing,
        },
        score: 100,
        broken_by_edit: false,
        is_missing: true,
    }
}

pub(crate) fn truncate_at_line_boundary(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_owned();
    }
    let mut out = String::with_capacity(max_chars);
    for line in text.lines() {
        if out.len() + line.len() + 1 > max_chars && !out.is_empty() {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Expand `[start, end)` by up to `max_expand` lines in each direction to align with
/// enclosing top-level/block boundaries (`fn`, `struct`, `impl`, `def`, `class`, `}`).
fn snap_editable_bounds(lines: &[String], start: usize, end: usize, max_expand: usize) -> (usize, usize) {
    let mut new_start = start;
    if start > 0 {
        let floor = start.saturating_sub(max_expand);
        for i in (floor..=start).rev() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with("pub fn ")
                || t.starts_with("fn ")
                || t.starts_with("def ")
                || t.starts_with("class ")
                || t.starts_with("struct ")
                || t.starts_with("pub struct ")
                || t.starts_with("impl ")
                || t.starts_with("function ")
                || t.starts_with("export ")
            {
                new_start = if t.is_empty() { (i + 1).min(start) } else { i };
                break;
            }
        }
    }

    let mut new_end = end;
    if end < lines.len() {
        let ceil = (end + max_expand).min(lines.len());
        for (offset, line) in lines[end..ceil].iter().enumerate() {
            let t = line.trim();
            if t == "}" || t == "};" || t.is_empty() {
                new_end = end + offset + 1;
                break;
            }
        }
    }

    (new_start, new_end)
}

/// Walk upward from `cursor_line` to find the enclosing declaration header
/// (struct/enum/trait/impl/fn/class/interface/function/def/func/type) and extract
/// its primary declared identifier(s) so unopened callers are discovered even when
/// only a field or body line changed.
fn extract_enclosing_declaration_symbols(lines: &[String], cursor_line: usize) -> BTreeSet<String> {
    let mut symbols = BTreeSet::new();
    if lines.is_empty() {
        return symbols;
    }
    let start = cursor_line.min(lines.len() - 1);
    let floor = start.saturating_sub(40);
    for i in (floor..=start).rev() {
        let raw = &lines[i];
        let t = raw.trim();
        // If we cross a top-level closing brace above our starting line, we exited the enclosing item.
        if i < start && raw.starts_with('}') {
            break;
        }
        if let Some(decl_name) = parse_declaration_name(t) {
            if decl_name.len() >= 3 {
                symbols.insert(decl_name);
            }
            break;
        }
    }
    symbols
}

/// Places that the user's own edits left broken.
struct Broken {
    /// Names that are gone. Uses of one are broken, as far as it reached.
    gone: Vec<Gone>,
    breakages: Vec<Breakage>,
    /// What the last edit was about.
    latest: BTreeSet<String>,
    /// Names that mean something else now, or stand for something that has another name.
    affected: BTreeSet<String>,
    /// What the user wrote lately, newest first, with the names they have changed since.
    written: Vec<(DocumentUri, Vec<String>, BTreeSet<String>)>,
}

/// A name that an edit took away.
struct Gone {
    name: String,
    /// For a variable or a parameter: the file, the line, and how far that is indented. It meant
    /// nothing to code outside its function.
    within: Option<(DocumentUri, usize, usize)>,
    /// For a field: the file, and the type that had it.
    of_type: Option<(DocumentUri, String)>,
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

impl Gone {
    fn reaches(&self, uri: &str, lines: &[String], line: usize) -> bool {
        if let Some((own, owner)) = &self.of_type
            && own != uri
        {
            // Many types have a `path`. This is about the one that lost it.
            let is_field = |at: usize| {
                let text = &lines[line];
                text[..at].ends_with('.') || text[at + self.name.len()..].trim_start().starts_with([':', ','])
            };
            return lines[line].match_indices(&self.name).any(|(at, _)| is_field(at)) && lines.iter().any(|l| l.contains(owner));
        }
        let Some((own, at, indent)) = &self.within else { return true };
        let (from, to) = (line.min(*at), line.max(*at).min(lines.len()));
        let starts_another = |l: &String| parse_declaration_name(l.trim()).is_some() && indent_of(l) < (*indent).max(1);
        own == uri && !lines.get(from + 1..to).unwrap_or_default().iter().any(starts_another)
    }
}

impl Broken {
    /// The names changed since the user wrote `line`, if they wrote it lately.
    fn changed_since(&self, uri: &str, line: &str) -> Option<&BTreeSet<String>> {
        let is_there = |(in_uri, lines, _): &&(DocumentUri, Vec<String>, BTreeSet<String>)| {
            in_uri == uri && lines.iter().any(|l| l == line)
        };
        self.written.iter().find(is_there).map(|(_, _, changed)| changed)
    }

    /// Whether a line with `symbol` may need a change because of what became of that. That a name
    /// was used in an edit is no reason.
    fn is_reason_to_go(&self, symbol: &str) -> bool {
        self.affected.contains(symbol) || self.breakages.iter().any(|b| b.name() == symbol)
    }

    fn is_at(&self, symbol: &str, uri: &str, lines: &[String], line: usize) -> bool {
        self.gone.iter().any(|gone| gone.name == symbol && gone.reaches(uri, lines, line)) || self.breakages.iter().any(|b| b.name() == symbol && b.is_at(lines, line))
    }
}

/// The line that starts the declaration around `line`, if it isn't closed before that.
pub(crate) fn enclosing_declaration(lines: &[String], line: usize) -> Option<&String> {
    let above = &lines[..line.min(lines.len())];
    above
        .iter()
        .rev()
        .take(40)
        .take_while(|l| !l.starts_with('}'))
        .find(|l| parse_declaration_name(l.trim()).is_some())
}

/// Whether `line` is between the braces of a struct, enum, interface or object type.
fn is_in_type_with_fields(lines: &[String], line: usize) -> bool {
    enclosing_declaration(lines, line).is_some_and(|head| {
        head.split_whitespace().any(|word| ["struct", "enum", "interface", "type"].contains(&word))
    })
}

pub(crate) fn parse_declaration_name(trimmed: &str) -> Option<String> {
    let mut rest = trimmed;
    for prefix in [
        "export default ",
        "export ",
        "declare ",
        "public ",
        "final ",
        "static ",
        "pub(crate) ",
        "pub(super) ",
        "pub ",
        "async ",
        "unsafe ",
        "abstract ",
        "default ",
    ] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            rest = stripped.trim_start();
        }
    }
    for kw in [
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "fn ",
        "class ",
        "interface ",
        "function ",
        "def ",
        "func ",
        "type ",
    ] {
        if let Some(after_kw) = rest.strip_prefix(kw) {
            let after_kw = after_kw.trim_start();
            // Skip generic params on `impl<T> Foo`
            let after_generics = if after_kw.starts_with('<') {
                let mut depth = 0usize;
                let mut end = 0usize;
                for (idx, ch) in after_kw.char_indices() {
                    if ch == '<' {
                        depth += 1;
                    } else if ch == '>' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            end = idx + 1;
                            break;
                        }
                    }
                }
                after_kw[end..].trim_start()
            } else {
                after_kw
            };
            let ident: String = after_generics
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                return Some(ident);
            }
        }
    }
    None
}

const MAX_DEFINITIONS: usize = 6;
const MAX_DEFINITION_CHARS: usize = 2_500;
const LONGEST_DECLARATION: usize = 16;

/// The names in the code around `cursor`, those most likely to matter for the next edit first.
fn names_near(lines: &[String], cursor: Position) -> Vec<String> {
    let mut nearby: Vec<String> = Vec::new();
    if let Some(line) = lines.get(cursor.line) {
        // What is being typed right now comes first, then the line from right to left.
        nearby.push(line.chars().take(cursor.column).collect());
        nearby.push(line.chars().skip(cursor.column).collect());
    }
    nearby.extend(enclosing_declaration(lines, cursor.line).cloned());
    for distance in 1..=12 {
        nearby.extend(cursor.line.checked_sub(distance).and_then(|i| lines.get(i)).cloned());
        nearby.extend(lines.get(cursor.line + distance).filter(|_| distance <= 3).cloned());
    }
    let mut names: Vec<String> = Vec::new();
    // `self.` and `this.` stand for the type that this code belongs to.
    let means_itself = |text: &String| ["self", "this", "@"].iter().any(|word| text.contains(word));
    if nearby.iter().take(2).any(means_itself) {
        names.extend(enclosing_type(lines, cursor.line));
    }
    for text in nearby {
        let words = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').rev();
        for word in words.filter(|w| w.len() >= 3 && !w.starts_with(|c: char| c.is_ascii_digit())) {
            if !names.iter().any(|known| known == word) {
                names.push(word.to_owned());
            }
        }
    }
    names
}

/// The type whose methods the code on line `at` is part of.
fn enclosing_type(lines: &[String], at: usize) -> Option<String> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut outer = indent(lines.get(at)?);
    lines[..at].iter().rev().find_map(|line| {
        if line.trim().is_empty() || indent(line) >= outer {
            return None;
        }
        outer = indent(line);
        let code = line.trim();
        if is_function(code) {
            return None;
        }
        // `impl Shape for Circle` is about the circle.
        let code = match code.split_once(" for ") {
            Some((head, rest)) if head.starts_with("impl") => format!("struct {rest}"),
            _ => code.to_owned(),
        };
        parse_declaration_name(&code)
    })
}

/// Whether code in files with these extensions can use each other's names.
fn related(a: &str, b: &str) -> bool {
    const FAMILIES: [&[&str]; 3] = [
        &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        &["c", "h", "cc", "cpp", "cxx", "hpp"],
        &["java", "kt"],
    ];
    a == b || FAMILIES.iter().any(|family| family.contains(&a) && family.contains(&b))
}

/// The lines worth showing of what is declared on line `at`: a type with its fields, but only the
/// signature of a function, and the comment above either.
fn declaration_bounds(lines: &[String], at: usize) -> (usize, usize) {
    let is_comment = |line: &String| ["///", "//", "#", "*", "/**", "--"].iter().any(|c| line.trim().starts_with(c));
    let start = at - lines[..at].iter().rev().take(3).take_while(|l| is_comment(l)).count();
    let head = lines[at].trim();
    let has_word = |word: &str| head.split(|c: char| !c.is_alphanumeric()).any(|w| w == word);
    let is_function = ["fn", "function", "def", "func", "const", "static"].iter().any(|w| has_word(w));
    let indent = |line: &String| line.len() - line.trim_start().len();
    let limit = (at + LONGEST_DECLARATION).min(lines.len());
    let mut depth = 0_i32;
    for (i, line) in lines[at..limit].iter().enumerate() {
        depth += line.matches(['(', '[']).count() as i32 - line.matches([')', ']']).count() as i32;
        if is_function && depth <= 0 {
            return (start, at + i + 1);
        }
        let is_closed = i > 0 && !line.trim().is_empty() && indent(line) <= indent(&lines[at]);
        if !is_function && depth <= 0 && (is_closed || (i == 0 && !line.trim_end().ends_with(['{', ':', '=', '(']))) {
            let is_bracket = line.trim_start().starts_with(['}', ')', ']']) || i == 0;
            return (start, at + i + usize::from(is_bracket));
        }
    }
    (start, limit)
}

/// What to show of the thing declared on line `at`. Of a long type that is the names and
/// signatures of its members, and also those that stand outside of it, as in Rust and Go.
fn describe_declaration(uri: &str, lines: &[String], at: usize, reason: String) -> ContextSnippet {
    const MOST_MEMBERS: usize = 40;
    let (start, end) = declaration_bounds(lines, at);
    let mut snippet = make_snippet(uri, lines, start..end, reason, 0);
    let Some(name) = parse_declaration_name(lines[at].trim()).filter(|_| !is_function(lines[at].trim())) else {
        return snippet;
    };
    let names_it = |line: &str| line.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| word == name);
    let mut members: Vec<usize> = Vec::new();
    if end - at > LONGEST_DECLARATION - 1 {
        members.extend(member_lines(lines, at));
    }
    for (i, line) in lines.iter().enumerate() {
        if members.len() >= MOST_MEMBERS {
            break;
        }
        if line.starts_with("impl") && names_it(line) {
            members.extend(member_lines(lines, i));
        } else if line.strip_prefix("func (").and_then(|rest| rest.split_once(')')).is_some_and(|(it, _)| names_it(it)) {
            members.push(i);
        }
    }
    for i in members.into_iter().filter(|i| !(start..end).contains(i)).take(MOST_MEMBERS) {
        let line = lines[i].trim_end();
        snippet.content.push_str(&format!("{:>4} | {}\n", i + 1, line.strip_suffix('{').unwrap_or(line).trim_end()));
    }
    snippet
}

/// The first line of each member of the block that starts on line `at`.
fn member_lines(lines: &[String], at: usize) -> Vec<usize> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let outer = indent(&lines[at]);
    let mut inner = None;
    let mut members = Vec::new();
    for (i, line) in lines.iter().enumerate().skip(at + 1) {
        let code = line.trim();
        if code.is_empty() {
            continue;
        }
        if indent(line) <= outer {
            // A `where` or a `{` on its own line still belongs to the head.
            if members.is_empty() && !code.starts_with('}') {
                continue;
            }
            break;
        }
        let is_member = *inner.get_or_insert(indent(line)) == indent(line);
        let is_aside = ["//", "#", "*", "/*", "}", ")", "\"\"\""].iter().any(|start| code.starts_with(start));
        if is_member && !is_aside {
            members.push(i);
        }
    }
    members
}

fn is_function(declaration: &str) -> bool {
    let words = declaration.split(|c: char| !c.is_alphanumeric());
    words.take(6).any(|word| ["fn", "function", "def", "func"].contains(&word))
}

/// Where `name` is used closest to `cursor`, and whether it is called there.
fn nearest_use(lines: &[String], cursor: Position, name: &str) -> Option<(Position, bool)> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let last = (cursor.line + 13).min(lines.len());
    let mut nearby: Vec<usize> = (cursor.line.saturating_sub(12)..last).collect();
    nearby.sort_by_key(|line| line.abs_diff(cursor.line));
    // The declaration of the function we are in can be further up.
    nearby.extend((0..cursor.line.saturating_sub(12)).rev());
    nearby.into_iter().find_map(|line| {
        let text = lines[line].as_str();
        text.rmatch_indices(name).find_map(|(at, _)| {
            let (before, after) = (&text[..at], &text[at + name.len()..]);
            let is_whole = !before.ends_with(is_word) && !after.starts_with(is_word);
            is_whole.then(|| (Position::new(line, before.chars().count()), after.starts_with('(')))
        })
    })
}

/// Keep errors on the code they are about until the language server reports again.
fn move_diagnostics(diagnostics: &mut [Diagnostic], before: &[String], after: &[String]) {
    if diagnostics.is_empty() {
        return;
    }
    let Some(change) = compute_localized_hunk("", before, after, 0, 0) else { return };
    let old_end = change.start_line + change.old_lines.len();
    let last_line = after.len().saturating_sub(1);
    let moved = |line: usize| {
        if line < change.start_line {
            line
        } else if line >= old_end {
            line + change.new_lines.len() - change.old_lines.len()
        } else {
            line.min((change.start_line + change.new_lines.len()).saturating_sub(1)).max(change.start_line)
        }
    };
    for Diagnostic { range, .. } in diagnostics {
        range.start.line = moved(range.start.line).min(last_line);
        range.end.line = moved(range.end.line).min(last_line).max(range.start.line);
    }
}

fn make_window_snippet(
    uri: &str,
    lines: &[String],
    center: usize,
    radius: usize,
    reason: String,
    score: u32,
) -> ContextSnippet {
    let end = (center + radius + 1).min(lines.len());
    make_snippet(uri, lines, center.saturating_sub(radius)..end, reason, score)
}

fn make_snippet(
    uri: &str,
    lines: &[String],
    std::ops::Range { start, end }: std::ops::Range<usize>,
    reason: String,
    score: u32,
) -> ContextSnippet {
    let mut content = String::new();
    for (offset, line) in lines[start..end].iter().enumerate() {
        let ln = start + offset + 1;
        content.push_str(&format!("{ln:>4} | {line}\n"));
    }
    ContextSnippet {
        uri: uri.to_owned(),
        start_line: start,
        end_line: end,
        content,
        reason,
        score,
    }
}

fn first_matching_symbol(line: &str, symbols: &BTreeSet<String>) -> Option<String> {
    if symbols.is_empty() {
        return None;
    }
    let mut token = String::new();
    for ch in line.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
        } else {
            if symbols.contains(&token) {
                return Some(token);
            }
            token.clear();
        }
    }
    if symbols.contains(&token) {
        return Some(token);
    }
    None
}

fn find_symbol_col(line: &str, sym: &str) -> usize {
    line.find(sym).map_or(0, |byte_idx| line[..byte_idx].chars().count())
}

fn extract_import_tokens(lines: &[String]) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    for line in lines.iter().take(120) {
        let trimmed = line.trim();
        if trimmed.starts_with("use ")
            || trimmed.starts_with("mod ")
            || trimmed.starts_with("import ")
            || trimmed.starts_with("from ")
            || trimmed.starts_with("#include")
            || trimmed.contains("require(")
        {
            for part in trimmed.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                if part.len() >= 3 && !matches!(part, "use" | "mod" | "crate" | "super" | "import" | "from" | "include" | "require" | "std" | "pub") {
                    tokens.insert(part.to_ascii_lowercase());
                }
            }
        }
    }
    tokens
}

fn uri_matches_imports(uri: &str, imports: &BTreeSet<String>) -> bool {
    let stem = module_name(uri);
    !stem.is_empty() && imports.contains(&stem)
}

fn severity_label(sev: DiagnosticSeverity) -> &'static str {
    match sev {
        DiagnosticSeverity::Error => "error",
        DiagnosticSeverity::Warning => "warning",
        DiagnosticSeverity::Information => "info",
        DiagnosticSeverity::Hint => "hint",
    }
}

pub fn split_lines(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    if normalized.is_empty() {
        vec![String::new()]
    } else {
        normalized.split('\n').map(ToOwned::to_owned).collect()
    }
}

pub fn infer_language_from_uri(uri: &str) -> &'static str {
    let ext = uri.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "py" => "python",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "java" => "java",
        "lua" => "lua",
        "json" => "json",
        "toml" => "toml",
        "md" => "markdown",
        _ => "plaintext",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_file_symbol_and_diagnostic_propagation() {
        let mut ws = WorkspaceContext::default();
        let mut history = EditHistory::default();

        ws.open_document(
            "src/types.rs".into(),
            "rust".into(),
            "pub struct ButtonProps {\n    pub label: String,\n}\n",
            1,
        );
        ws.open_document(
            "src/button.rs".into(),
            "rust".into(),
            "use crate::types::ButtonProps;\n\npub fn make_button() -> ButtonProps {\n    ButtonProps {\n        label: \"Save\".into(),\n    }\n}\n",
            1,
        );

        ws.update_document(
            "src/types.rs",
            "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n",
            2,
            &mut history,
        );

        ws.update_diagnostics(
            "src/button.rs",
            vec![Diagnostic {
                range: crate::types::Range::new(Position::new(3, 4), Position::new(3, 15)),
                severity: DiagnosticSeverity::Error,
                message: "missing field `aria_label` in initializer of `ButtonProps`".into(),
                code: Some("E0063".into()),
            }],
            &history,
        );

        let ctx = ws
            .build_context("src/types.rs", Position::new(2, 27), TriggerKind::Automatic, &history, &ContextConfig::default())
            .expect("context");

        assert!(!ctx.jump_candidates.is_empty());
        assert_eq!(ctx.jump_candidates[0].target.uri, "src/button.rs");
        assert_eq!(ctx.jump_candidates[0].target.position.line, 3);
        assert!(ctx.cross_file_snippets.iter().any(|s| s.uri == "src/button.rs"));
    }

    #[test]
    fn discovers_unopened_disk_files_and_recently_viewed_viewports() {
        let tmp = std::env::temp_dir().join(format!("pointer-ctx-idx-{}", std::process::id()));
        let _ = std::fs::create_dir_all(tmp.join("src"));
        std::fs::write(
            tmp.join("src/unopened.rs"),
            "pub fn use_config() {\n    let cfg = WidgetConfig { width: 10 };\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("src/docs.rs"),
            "pub const DEFAULT_HEIGHT: u32 = 42;\n",
        )
        .unwrap();

        let mut ws = WorkspaceContext::default();
        ws.index_workspace(&tmp);
        let mut history = EditHistory::default();

        ws.open_document(
            "src/config.rs".into(),
            "rust".into(),
            "pub struct WidgetConfig {\n    pub width: u32,\n}\n",
            1,
        );
        ws.record_viewport("src/docs.rs", 0, 5);
        ws.update_document(
            "src/config.rs",
            "pub struct WidgetConfig {\n    pub width: u32,\n    pub height: u32,\n}\n",
            2,
            &mut history,
        );

        let ctx = ws
            .build_context("src/config.rs", Position::new(2, 18), TriggerKind::Automatic, &history, &ContextConfig::default())
            .unwrap();

        assert!(ctx.cross_file_snippets.iter().any(|s| s.uri == "src/docs.rs" && s.reason == "recently viewed viewport"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_error_stays_on_its_code_while_the_user_types_above_it() {
        let lines = |text: &str| split_lines(text);
        let error = |line| Diagnostic {
            range: Range::new(Position::new(line, 0), Position::new(line, 3)),
            severity: DiagnosticSeverity::Error,
            message: "wrong".into(),
            code: None,
        };
        let mut errors = [error(0), error(1), error(3)];
        move_diagnostics(&mut errors, &lines("a\nb\nc\nd"), &lines("a\nb1\nb2\nb3\nc\nd"));
        assert_eq!(errors.map(|e| e.range.start.line), [0, 1, 5]);
        let mut errors = [error(1), error(3)];
        move_diagnostics(&mut errors, &lines("a\nb\nc\nd"), &lines("a\nd"));
        assert_eq!(errors.map(|e| e.range.start.line), [1, 1]);
    }

    #[test]
    fn copied_code_is_remembered_while_the_user_looks_for_the_place_to_use_it() {
        let mut workspace = WorkspaceContext::default();
        let mut history = EditHistory::default();
        workspace.open_document("a.rs".into(), "rust".into(), "a", 1);
        workspace.record_yank("b.rs", "let rate = fetch();");
        workspace.record_yank("b.rs", "x");
        let yank = |workspace: &WorkspaceContext| {
            let config = ContextConfig::default();
            let at = Position::default();
            workspace.build_context("a.rs", at, TriggerKind::Automatic, &EditHistory::default(), &config).unwrap().recent_yank
        };
        for line in 0..200 {
            workspace.update_cursor("a.rs", Position::new(line, 0));
        }
        assert_eq!(yank(&workspace), Some(("b.rs".into(), "let rate = fetch();".into())));
        for version in 2..50 {
            workspace.update_document("a.rs", &"a".repeat(version as usize), version, &mut history);
        }
        assert_eq!(yank(&workspace), None);
    }

    #[test]
    fn the_git_diff_leaves_out_files_that_hold_secrets() {
        let root = std::env::temp_dir().join(format!("pointer-diff-{}", std::process::id()));
        std::fs::create_dir_all(root.join("app")).unwrap();
        let git = |args: &[&str]| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            assert!(std::process::Command::new("git").arg("-C").arg(&root).args(identity).args(args).output().unwrap().status.success());
        };
        let write = |text: &str| {
            for file in [".env", "app/.env.local", "app/main.py"] {
                std::fs::write(root.join(file), text).unwrap();
            }
        };
        write("old = 1\n");
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "first"]);
        write("secret = 2\n");
        let mut workspace = WorkspaceContext::default();
        workspace.index_workspace(&root);
        let diff = workspace.git.diff.unwrap();
        assert!(diff.contains("app/main.py") && !diff.contains(".env"), "{diff}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
