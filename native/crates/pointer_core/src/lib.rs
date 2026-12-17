//! `pointer_core`: Editor-agnostic Next Edit Prediction (NEP) and cross-file intent inference engine.

pub mod calibration;
pub mod context;
pub mod engine;
pub mod history;
pub mod prompt;
pub mod speculative;
pub mod types;

pub use calibration::OnlineCalibrator;
pub use context::{ContextConfig, ContextSnippet, DocumentState, JumpCandidate, PredictionContext, WorkspaceContext};
pub use engine::{EngineConfig, EngineStatus, PointerEngine, PredictionBackend};
pub use history::{EditHistory, EditHistoryConfig, EditHunk};
pub use prompt::{compile_prompt, parse_completion};
pub use speculative::{SpeculativeCache, compute_region_edits};
pub use types::{
    BackendCompletion, CompiledPrompt, Diagnostic, DiagnosticSeverity, DocumentUri,
    FeedbackOutcome, JumpTarget, Position, Prediction, PredictionAction, PromptFormat, Range,
    TextEdit, TriggerKind,
};
