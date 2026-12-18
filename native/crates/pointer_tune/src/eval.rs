//! Built-in Multi-Language Next Edit Prediction (NEP) Benchmark & Evaluator.
//!
//! Evaluates ANY `PredictionBackend` (Copilot SDK, Gemini, Claude, OpenAI, Ollama,
//! DualStage, or a freshly fine-tuned LoRA) using the metrics from arXiv:2508.10074
//! and arXiv:2508.02473:
//! - Exact Match Rate (EMR)
//! - Edit Similarity (ES)
//! - Jump / Position Accuracy
//! - Preservation (`-keep`) Accuracy
//! - p50 / p95 Latency (ms)

use std::sync::Arc;

use anyhow::Result;
use pointer_core::{
    Diagnostic, DiagnosticSeverity, EngineConfig, PointerEngine, Position, PredictionAction,
    PredictionBackend, Range, TriggerKind,
};
use serde::{Deserialize, Serialize};

use crate::dataset::edit_similarity;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalCaseResult {
    pub name: String,
    pub category: String,
    pub exact_match: bool,
    pub edit_similarity: f32,
    pub position_match: bool,
    pub latency_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalReport {
    pub backend: String,
    pub total_cases: usize,
    pub exact_match_rate: f32,
    pub avg_edit_similarity: f32,
    pub position_accuracy: f32,
    pub keep_accuracy: f32,
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub cases: Vec<EvalCaseResult>,
}

/// Evaluate `backend` across Pointer's curated multi-language NEP benchmark suite.
pub fn evaluate_backend(backend: Arc<dyn PredictionBackend>) -> Result<EvalReport> {
    let mut results = Vec::new();
    let mut latencies = Vec::new();
    let mut keep_total = 0usize;
    let mut keep_ok = 0usize;

    // Case 1: Inline completion (Rust)
    {
        let mut engine = PointerEngine::new(
            Arc::clone(&backend),
            EngineConfig {
                enable_calibration_gate: false,
                ..EngineConfig::default()
            },
        );
        engine.did_open("src/calc.rs".into(), "rust".into(), "fn run(items: &[i32]) {\n    let total = comp\n}\n", 1);
        let pred = engine.predict("src/calc.rs", Position::new(1, 20), TriggerKind::Explicit)?;
        latencies.push(pred.latency_ms);
        let expected = "ute_total(items);";
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let got = edits.first().map(|e| e.new_text.as_str()).unwrap_or("");
                let pos_ok = edits.first().is_some_and(|e| e.range.start.line == 1);
                (got == expected, edit_similarity(got, expected), pos_ok)
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "rust_inline_completion".into(),
            category: "edit".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 2: Cross-file jump after struct field addition (Rust)
    {
        let mut engine = PointerEngine::new(
            Arc::clone(&backend),
            EngineConfig {
                enable_calibration_gate: false,
                ..EngineConfig::default()
            },
        );
        engine.did_open("src/types.rs".into(), "rust".into(), "pub struct ButtonProps {\n    pub label: String,\n}\n", 1);
        engine.did_open(
            "src/button.rs".into(),
            "rust".into(),
            "use crate::types::ButtonProps;\n\npub fn save_button() -> ButtonProps {\n    ButtonProps {\n        label: \"Save\".into(),\n    }\n}\n",
            1,
        );
        engine.did_change(
            "src/types.rs",
            "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n",
            2,
        );
        engine.did_update_diagnostics(
            "src/button.rs",
            vec![Diagnostic {
                range: Range::new(Position::new(3, 4), Position::new(3, 15)),
                severity: DiagnosticSeverity::Error,
                message: "missing field `aria_label` in initializer of `ButtonProps`".into(),
                code: Some("E0063".into()),
            }],
        );
        let pred = engine.predict("src/types.rs", Position::new(2, 27), TriggerKind::Automatic)?;
        latencies.push(pred.latency_ms);
        let jumped = match &pred.action {
            PredictionAction::Jump { target } => target.uri == "src/button.rs" && target.position.line == 3,
            PredictionAction::Edit { next_jump: Some(t), .. } => t.uri == "src/button.rs",
            _ => false,
        };
        results.push(EvalCaseResult {
            name: "rust_cross_file_jump".into(),
            category: "jump".into(),
            exact_match: jumped,
            edit_similarity: if jumped { 1.0 } else { 0.0 },
            position_match: jumped,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 3: Preservation (-keep) when code is complete and unambiguous
    {
        keep_total += 1;
        let mut engine = PointerEngine::new(
            Arc::clone(&backend),
            EngineConfig {
                enable_calibration_gate: false,
                ..EngineConfig::default()
            },
        );
        engine.did_open("src/done.rs".into(), "rust".into(), "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n", 1);
        let pred = engine.predict("src/done.rs", Position::new(1, 9), TriggerKind::Automatic)?;
        latencies.push(pred.latency_ms);
        let kept = matches!(pred.action, PredictionAction::Keep);
        if kept {
            keep_ok += 1;
        }
        results.push(EvalCaseResult {
            name: "rust_keep_preservation".into(),
            category: "keep".into(),
            exact_match: kept,
            edit_similarity: if kept { 1.0 } else { 0.0 },
            position_match: kept,
            latency_ms: pred.latency_ms,
        });
    }

    latencies.sort_unstable();
    let p50 = latencies.get(latencies.len() / 2).copied().unwrap_or(0);
    let p95 = latencies.get((latencies.len() * 95) / 100).copied().unwrap_or(p50);

    let total = results.len().max(1) as f32;
    let emr = results.iter().filter(|r| r.exact_match).count() as f32 / total;
    let avg_es = results.iter().map(|r| r.edit_similarity).sum::<f32>() / total;
    let pos_acc = results.iter().filter(|r| r.position_match).count() as f32 / total;
    let keep_acc = if keep_total == 0 { 1.0 } else { keep_ok as f32 / keep_total as f32 };

    Ok(EvalReport {
        backend: backend.name().to_owned(),
        total_cases: results.len(),
        exact_match_rate: emr,
        avg_edit_similarity: avg_es,
        position_accuracy: pos_acc,
        keep_accuracy: keep_acc,
        p50_latency_ms: p50,
        p95_latency_ms: p95,
        cases: results,
    })
}
