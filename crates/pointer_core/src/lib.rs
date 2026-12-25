//! `pointer_core`: Editor-agnostic Next Edit Prediction (NEP) and cross-file intent inference engine.

pub mod blanks;
pub mod breakage;
pub mod calibration;
pub mod context;
pub mod engine;
pub mod history;
mod known;
pub mod manifest;
pub mod missing;
pub mod noise;
mod outline;
pub mod project;
pub mod prompt;
pub mod prose;
pub mod rebase;
pub mod repeats;
pub mod spans;
pub mod speculative;
pub mod types;
pub mod words;
pub mod workspace_index;

pub use calibration::OnlineCalibrator;
pub use context::{ContextConfig, ContextSnippet, DocumentState, JumpCandidate, PredictionContext, Unresolved, WorkspaceContext};
pub use engine::{
    BackendTelemetry, EngineConfig, EngineStatus, EngineTelemetry, PointerEngine,
    PredictionBackend, PreparedPrediction, TrajectoryRecord, TuningPatch,
};
pub use history::{EditHistory, EditHistoryConfig, EditHunk};
pub use project::{FileChange, GitState, Head, ProjectFiles, SECRET_FILES, read_declaring_file, read_notes};
pub use prompt::{compile_prompt, parse_completion, parse_reply, strip_overlapping_suffix};
pub use speculative::{
    PartialAcceptGranularity, SpeculativeCache, compute_region_edits, split_partial_accept,
};
pub use types::{
    BackendCompletion, CompiledPrompt, Diagnostic, DiagnosticSeverity, DocumentUri,
    FeedbackOutcome, JumpTarget, Position, Prediction, PredictionAction, PromptFormat, Range,
    TextEdit, TriggerKind,
};
pub use workspace_index::{IndexedFile, SymbolHit, WorkspaceIndex};
