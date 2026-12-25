use serde::{Deserialize, Serialize};

/// Canonical document identifier (file path or URI, e.g. `file:///path/to/foo.rs` or `src/foo.rs`).
pub type DocumentUri = String;

/// Zero-indexed line and character-column position inside a document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Position {
    pub line: usize,
    pub column: usize,
}

impl Position {
    pub const fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }
}

/// Half-open range `[start, end)` in a document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

impl Range {
    pub const fn new(start: Position, end: Position) -> Self {
        Self { start, end }
    }

    pub const fn empty_at(pos: Position) -> Self {
        Self { start: pos, end: pos }
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// A single text replacement against a document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub range: Range,
    pub new_text: String,
}

impl TextEdit {
    pub fn new(range: Range, new_text: impl Into<String>) -> Self {
        Self { range, new_text: new_text.into() }
    }

    /// True if this edit only inserts text at a single position (classic ghost text).
    pub fn is_pure_insertion(&self) -> bool {
        self.range.is_empty() && !self.new_text.is_empty()
    }

    pub fn is_noop(&self) -> bool {
        self.range.is_empty() && self.new_text.is_empty()
    }
}

/// Diagnostic severity aligned with LSP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

/// A compiler/LSP diagnostic attached to a document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub range: Range,
    pub severity: DiagnosticSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// How a prediction request was triggered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    #[default]
    Automatic,
    Explicit,
    AfterAccept,
    CursorMove,
    /// The language server has just reported errors, with nothing on screen and nothing asked.
    /// Answered without the model.
    Diagnostics,
    /// Go to the next thing that the code uses and that nobody has written yet. Answered without
    /// the model.
    Missing,
}

/// A predicted cursor jump target (either in the current file or another file).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpTarget {
    pub uri: DocumentUri,
    pub position: Position,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Preview snippet of the target line(s) for UI hints (e.g. Neovim virtual text / RSCode status).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// There is no such file yet. Going there creates it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_new: bool,
    /// What makes it a place to go to, where that can end before the user gets there.
    #[serde(skip)]
    pub cause: Cause,
}

/// Why a jump leads where it does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cause {
    /// The editor shows an error there.
    Error,
    /// Something that the user's code uses belongs there, and nobody has written it.
    Missing,
    /// They left code out there on purpose.
    Blank,
    /// Only the model says so, and it has not seen the code around there.
    Guess,
    #[default]
    Other,
}

/// The kind of prediction returned to an editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PredictionAction {
    /// Insert or replace text in the active document (single-line ghost text or multi-line inline edit).
    Edit {
        uri: DocumentUri,
        edits: Vec<TextEdit>,
        /// Optional follow-up jump target after accepting this edit (enables Tab -> Tab -> Tab chains).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_jump: Option<JumpTarget>,
    },
    /// Jump the cursor to another location in the same file or a different file before editing.
    Jump {
        target: JumpTarget,
    },
    /// Explicit abstention (the `-keep` outcome from NES / online RL calibration).
    Keep,
}

/// A complete prediction returned by `PointerEngine`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prediction {
    pub id: String,
    pub action: PredictionAction,
    /// Estimated probability of acceptance in `[0.0, 1.0]` from the online calibrator.
    pub confidence: f32,
    /// Name of the backend that produced this prediction.
    pub backend: String,
    /// Document version at which the prediction was computed.
    pub document_version: u64,
    /// End-to-end latency in milliseconds (0 for speculative cache hits).
    pub latency_ms: u64,
    /// Whether this prediction came from the zero-latency speculative prefix cache.
    pub from_cache: bool,
    /// Once this is accepted there is more to write right after it.
    #[serde(default)]
    pub has_more: bool,
}

/// Feedback reported by the editor when the user acts on a prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackOutcome {
    Accepted,
    PartialAccepted,
    Rejected,
    Ignored,
}

/// Prompt encoding strategy supported by backends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptFormat {
    /// Cursor Tab / Zed Zeta editable-region rewrite format (best for fine-tuned edit models and Predicted Outputs).
    #[default]
    EditRegion,
    /// Structured JSON prompt for general-purpose chat/instruct models (GPT, Claude, Gemini, Qwen-Instruct, Copilot SDK).
    StructuredJson,
    /// Classic Fill-in-the-Middle (FIM) for completion models (Codestral, Qwen-Coder-Base, StarCoder).
    Fim,
    /// Reply with only the changed lines between numbered markers. Best for general chat models:
    /// a few dozen output tokens instead of the whole region.
    EditSpan,
    /// The raw prompt that Zed's Zeta 2.1 was trained on. Needs a text-completion endpoint.
    #[serde(rename = "zeta2_1")]
    Zeta2_1,
}

/// A compiled prompt ready to be sent to any `PredictionBackend`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompiledPrompt {
    pub format: PromptFormat,
    /// System instructions (stable prefix for KV-cache reuse).
    pub system: String,
    /// Main user/completion prompt (ordered stable-to-volatile for KV-cache reuse).
    pub prompt: String,
    /// Optional FIM suffix when `format == PromptFormat::Fim`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    /// Original text of the editable region, passed to backends that support Speculative Edits / Predicted Outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculative_draft: Option<String>,
    /// Stop sequences for completion endpoints.
    #[serde(default)]
    pub stop: Vec<String>,
    /// Maximum output tokens to request.
    pub max_tokens: u32,
    /// The same request in the other formats that the backend asked for (`PredictionBackend::formats`).
    #[serde(skip)]
    pub alternates: Vec<CompiledPrompt>,
}

impl CompiledPrompt {
    pub fn new(format: PromptFormat, prompt: impl Into<String>, max_tokens: u32) -> Self {
        Self {
            format,
            system: String::new(),
            prompt: prompt.into(),
            suffix: None,
            speculative_draft: None,
            stop: Vec::new(),
            max_tokens,
            alternates: Vec::new(),
        }
    }

    /// This request written in `format`, or as it is when it wasn't compiled for that format.
    pub fn in_format(&self, format: PromptFormat) -> &Self {
        self.alternates.iter().find(|p| p.format == format).filter(|_| self.format != format).unwrap_or(self)
    }
}

/// Raw text completion returned by a backend before diff extraction & calibration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackendCompletion {
    pub text: String,
    pub backend_name: String,
    pub latency_ms: u64,
    /// The model hit its output limit, so `text` may stop mid-edit.
    #[serde(default)]
    pub truncated: bool,
    /// The format of `text`, when it isn't the one that the backend names in `prompt_format`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<PromptFormat>,
}

impl BackendCompletion {
    pub fn new(text: impl Into<String>, backend_name: impl Into<String>, latency_ms: u64) -> Self {
        Self { text: text.into(), backend_name: backend_name.into(), latency_ms, truncated: false, format: None }
    }
}
