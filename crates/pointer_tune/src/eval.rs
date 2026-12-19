//! Built-in 8-Scenario Multi-Language Next Edit Prediction (NEP) Benchmark & Evaluator.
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

fn new_eval_engine(backend: &Arc<dyn PredictionBackend>) -> PointerEngine {
    PointerEngine::new(
        Arc::clone(backend),
        EngineConfig {
            enable_calibration_gate: false,
            ..EngineConfig::default()
        },
    )
}

fn apply_text_edits(content: &str, edits: &[pointer_core::TextEdit]) -> String {
    let mut lines: Vec<String> = content.split('\n').map(str::to_owned).collect();
    let mut sorted = edits.to_vec();
    sorted.sort_by(|a, b| {
        b.range
            .start
            .line
            .cmp(&a.range.start.line)
            .then_with(|| b.range.start.column.cmp(&a.range.start.column))
    });
    for edit in sorted {
        let s_line = edit.range.start.line.min(lines.len().saturating_sub(1));
        let e_line = edit.range.end.line.min(lines.len().saturating_sub(1));
        let s_byte = char_col_to_byte(&lines[s_line], edit.range.start.column);
        let e_byte = char_col_to_byte(&lines[e_line], edit.range.end.column);
        let replacement = format!(
            "{}{}{}",
            &lines[s_line][..s_byte],
            edit.new_text,
            &lines[e_line][e_byte..]
        );
        let new_slice: Vec<String> = replacement.split('\n').map(str::to_owned).collect();
        lines.splice(s_line..=e_line, new_slice);
    }
    lines.join("\n")
}

fn char_col_to_byte(line: &str, col: usize) -> usize {
    line.char_indices()
        .nth(col)
        .map_or(line.len(), |(idx, _)| idx)
}

/// Evaluate `backend` across Pointer's 8-scenario multi-language NEP benchmark suite.
pub fn evaluate_backend(backend: Arc<dyn PredictionBackend>) -> Result<EvalReport> {
    let mut results = Vec::new();
    let mut latencies = Vec::new();
    let mut keep_total = 0usize;
    let mut keep_ok = 0usize;

    // Case 1: Inline completion (Rust)
    {
        let mut engine = new_eval_engine(&backend);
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

    // Case 2: Multi-hunk surgical rename (TypeScript)
    {
        let mut engine = new_eval_engine(&backend);
        let before = "function getUser(userId: string) {\n  const cached = cache.get(userId);\n  const url = \"/users/\";\n  return cached ?? fetch(userId);\n}\n";
        let after = "function getUser(accountId: string) {\n  const cached = cache.get(userId);\n  const url = \"/users/\";\n  return cached ?? fetch(userId);\n}\n";
        engine.did_open("src/user.ts".into(), "typescript".into(), before, 1);
        engine.did_change("src/user.ts", after, 2);
        let pred = engine.predict("src/user.ts", Position::new(0, 26), TriggerKind::Automatic)?;
        latencies.push(pred.latency_ms);
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let pos_ok = edits.len() == 2
                    && edits[0].range.start.line == 1
                    && edits[1].range.start.line == 3;
                let expected_result = "function getUser(accountId: string) {\n  const cached = cache.get(accountId);\n  const url = \"/users/\";\n  return cached ?? fetch(accountId);\n}\n";
                let applied = apply_text_edits(after, edits);
                let ok = pos_ok && applied == expected_result;
                let sim = edit_similarity(&applied, expected_result);
                (ok, if ok { 1.0 } else { sim }, pos_ok)
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "ts_multi_hunk_rename".into(),
            category: "multi_hunk".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 3: Cross-file jump after struct field addition (Rust)
    {
        let mut engine = new_eval_engine(&backend);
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

    // Case 4: Cross-file signature caller update (Python)
    {
        let mut engine = new_eval_engine(&backend);
        engine.did_open("client.py".into(), "python".into(), "def fetch_data(url):\n    return http_get(url)\n", 1);
        engine.did_open("worker.py".into(), "python".into(), "from client import fetch_data\n\ndef run():\n    return fetch_data(\"https://example.com\")\n", 1);
        engine.did_change("client.py", "def fetch_data(url, timeout=5.0):\n    return http_get(url, timeout=timeout)\n", 2);
        let pred = engine.predict("worker.py", Position::new(3, 42), TriggerKind::Automatic)?;
        latencies.push(pred.latency_ms);
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let matched = edits.iter().any(|e| e.new_text.contains("timeout=5.0"));
                let pos_ok = edits.first().is_some_and(|e| e.range.start.line == 3);
                (matched, if matched { 1.0 } else { 0.0 }, pos_ok)
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "python_signature_caller_update".into(),
            category: "cross_file_edit".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 5: Yank / clipboard intent inference (Rust)
    {
        let mut engine = new_eval_engine(&backend);
        engine.did_yank("src/api.rs", "pub struct ApiUser {\n    pub id: u64,\n    pub email: String,\n}");
        engine.did_open(
            "src/dto.rs".into(),
            "rust".into(),
            "pub fn to_dto(u: ApiUser) -> UserDto {\n    UserDto { }\n}\n",
            1,
        );
        let pred = engine.predict("src/dto.rs", Position::new(1, 14), TriggerKind::Explicit)?;
        latencies.push(pred.latency_ms);
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let got = edits.first().map(|e| e.new_text.as_str()).unwrap_or("");
                let ok = got.contains("id: u.id") && got.contains("email: u.email");
                (ok, edit_similarity(got, "id: u.id, email: u.email"), edits.first().is_some_and(|e| e.range.start.line == 1))
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "rust_yank_clipboard_intent".into(),
            category: "yank_intent".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 6: Diagnostic-driven type fix (TypeScript)
    {
        let mut engine = new_eval_engine(&backend);
        engine.did_open("src/config.ts".into(), "typescript".into(), "const port: number = \"8080\";\n", 1);
        engine.did_update_diagnostics(
            "src/config.ts",
            vec![Diagnostic {
                range: Range::new(Position::new(0, 21), Position::new(0, 27)),
                severity: DiagnosticSeverity::Error,
                message: "Type 'string' is not assignable to type 'number'".into(),
                code: Some("TS2322".into()),
            }],
        );
        let pred = engine.predict("src/config.ts", Position::new(0, 27), TriggerKind::Explicit)?;
        latencies.push(pred.latency_ms);
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let ok = edits.iter().any(|e| e.new_text.contains("8080") && !e.new_text.contains('"'));
                (ok, if ok { 1.0 } else { 0.0 }, edits.first().is_some_and(|e| e.range.start.line == 0))
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "ts_diagnostic_type_fix".into(),
            category: "diagnostic_fix".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 7: Unopened workspace file discovery jump (Rust)
    {
        let tmp = std::env::temp_dir().join(format!("pointer-eval-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(
            tmp.join("src/modal.rs"),
            "use crate::types::ButtonProps;\n\npub fn close_modal() -> ButtonProps {\n    ButtonProps {\n        label: \"Close\".into(),\n    }\n}\n",
        )
        .unwrap();

        let mut engine = new_eval_engine(&backend);
        engine.index_workspace(&tmp);
        engine.did_open("src/types.rs".into(), "rust".into(), "pub struct ButtonProps {\n    pub label: String,\n}\n", 1);
        engine.did_change("src/types.rs", "pub struct ButtonProps {\n    pub label: String,\n    pub aria_label: String,\n}\n", 2);

        let pred = engine.predict("src/types.rs", Position::new(2, 27), TriggerKind::Automatic)?;
        latencies.push(pred.latency_ms);
        let jumped = match &pred.action {
            PredictionAction::Jump { target } => target.uri == "src/modal.rs",
            _ => false,
        };
        let _ = std::fs::remove_dir_all(&tmp);
        results.push(EvalCaseResult {
            name: "unopened_workspace_file_jump".into(),
            category: "workspace_jump".into(),
            exact_match: jumped,
            edit_similarity: if jumped { 1.0 } else { 0.0 },
            position_match: jumped,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 8: Preservation (-keep) when code is complete and unambiguous
    {
        keep_total += 1;
        let mut engine = new_eval_engine(&backend);
        engine.did_open("src/done.rs".into(), "rust".into(), "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n", 1);
        let pred = engine.predict("src/done.rs", Position::new(1, 9), TriggerKind::Automatic)?;
        latencies.push(pred.latency_ms);
        let kept = matches!(pred.action, PredictionAction::Keep);
        if kept {
            keep_ok += 1;
        }
        results.push(EvalCaseResult {
            name: "clean_code_keep_preservation".into(),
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
