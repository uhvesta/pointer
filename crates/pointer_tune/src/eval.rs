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

    // Case 9: Duplicate closing delimiter deduplication (TypeScript)
    {
        let mut engine = new_eval_engine(&backend);
        engine.did_open("src/view.ts".into(), "typescript".into(), "render(title);\n", 1);
        let pred = engine.predict("src/view.ts", Position::new(0, 12), TriggerKind::Explicit)?;
        latencies.push(pred.latency_ms);
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let applied = apply_text_edits("render(title);\n", edits);
                let ok = applied == "render(title, count);\n";
                (ok, edit_similarity(&applied, "render(title, count);\n"), edits.first().is_some_and(|e| e.range.start.line == 0))
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "ts_duplicate_suffix_dedup".into(),
            category: "guardrail".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 10: Go idiomatic error propagation
    {
        let mut engine = new_eval_engine(&backend);
        let src = "func load(ctx context.Context, id string) (*User, error) {\n\tuser, err := repo.Find(ctx, id)\n\treturn user, nil\n}\n";
        engine.did_open("src/repo.go".into(), "go".into(), src, 1);
        let pred = engine.predict("src/repo.go", Position::new(1, 32), TriggerKind::Explicit)?;
        latencies.push(pred.latency_ms);
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let applied = apply_text_edits(src, edits);
                let ok = applied.contains("if err != nil") && applied.contains("return nil, err");
                (ok, if ok { 1.0 } else { 0.0 }, edits.first().is_some_and(|e| e.range.start.line >= 1))
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "go_error_propagation".into(),
            category: "edit".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 11: Multi-line Rust builder chain + post-hoc in-flight rebasing check
    {
        let mut engine = new_eval_engine(&backend);
        let src = "fn build() -> Request {\n    let req = Request::new()\n}\n";
        engine.did_open("src/builder.rs".into(), "rust".into(), src, 1);
        let pred = engine.predict("src/builder.rs", Position::new(1, 28), TriggerKind::Explicit)?;
        latencies.push(pred.latency_ms);
        let (em, es, pm) = match &pred.action {
            PredictionAction::Edit { edits, .. } => {
                let applied = apply_text_edits(src, edits);
                let ok = applied.contains(".header(\"accept\", \"application/json\")")
                    && applied.contains(".timeout(Duration::from_secs(5));");
                (ok, if ok { 1.0 } else { 0.0 }, edits.first().is_some_and(|e| e.range.start.line >= 1))
            }
            _ => (false, 0.0, false),
        };
        results.push(EvalCaseResult {
            name: "rust_multiline_builder_chain".into(),
            category: "multiline".into(),
            exact_match: em,
            edit_similarity: es,
            position_match: pm,
            latency_ms: pred.latency_ms,
        });
    }

    // Case 12: Same-file distant jump outside editable window
    {
        let mut engine = new_eval_engine(&backend);
        let mut lines = vec!["pub fn compute_score(x: f64) -> f64 { x * 2.0 }".to_owned()];
        for i in 1..52 {
            lines.push(format!("fn spacer_{i}() -> i32 {{ {i} }}"));
        }
        lines.push("pub fn run() -> f64 { compute_score(10.0) }".to_owned());
        let v1 = lines.join("\n");
        lines[0] = "pub fn compute_score(x: f64, weight: f64) -> f64 { x * weight }".to_owned();
        let v2 = lines.join("\n");

        engine.did_open("src/pipeline.rs".into(), "rust".into(), &v1, 1);
        engine.did_change("src/pipeline.rs", &v2, 2);
        let pred = engine.predict("src/pipeline.rs", Position::new(0, 41), TriggerKind::Automatic)?;
        latencies.push(pred.latency_ms);
        let jumped = match &pred.action {
            PredictionAction::Jump { target } => target.uri == "src/pipeline.rs" && target.position.line == 52,
            _ => false,
        };
        results.push(EvalCaseResult {
            name: "rust_same_file_distant_jump".into(),
            category: "jump".into(),
            exact_match: jumped,
            edit_similarity: if jumped { 1.0 } else { 0.0 },
            position_match: jumped,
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

/// Evaluate multiple backends head-to-head on the 12-scenario NEP benchmark suite.
pub fn compare_backends(backends: Vec<Arc<dyn PredictionBackend>>) -> Result<Vec<EvalReport>> {
    let mut reports = Vec::with_capacity(backends.len());
    for backend in backends {
        reports.push(evaluate_backend(backend)?);
    }
    Ok(reports)
}

/// Format head-to-head `EvalReport` results as a clean terminal table.
pub fn format_comparison_table(reports: &[EvalReport]) -> String {
    let mut out = String::from("Backend                 | Cases |   EMR |    ES |  Keep |   p50 |   p95\n");
    out.push_str("------------------------+-------+-------+-------+-------+-------+------\n");
    for r in reports {
        out.push_str(&format!(
            "{:<23} | {:>5} | {:>4.0}% | {:>5.2} | {:>4.0}% | {:>3}ms | {:>3}ms\n",
            r.backend,
            r.total_cases,
            r.exact_match_rate * 100.0,
            r.avg_edit_similarity,
            r.keep_accuracy * 100.0,
            r.p50_latency_ms,
            r.p95_latency_ms,
        ));
    }
    out
}

/// Summary of replaying recorded real-world trajectories against a candidate backend.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayReport {
    pub backend: String,
    pub total_replayed: usize,
    pub accepted_avg_similarity: f32,
    pub rejected_avoidance_rate: f32,
    pub avg_latency_ms: u64,
}

/// Replay captured user trajectories against `backend` to verify a prompt change or fine-tuned LoRA.
pub fn replay_trajectories(
    records: &[pointer_core::TrajectoryRecord],
    backend: Arc<dyn PredictionBackend>,
) -> Result<ReplayReport> {
    let mut acc_sims = Vec::new();
    let mut rej_total = 0usize;
    let mut rej_avoided = 0usize;
    let mut total_ms = 0u64;

    for rec in records {
        let prompt = pointer_core::CompiledPrompt {
            format: backend.prompt_format(),
            system: rec.system_prompt.clone(),
            prompt: rec.user_prompt.clone(),
            suffix: None,
            speculative_draft: None,
            stop: Vec::new(),
            max_tokens: 512,
        };
        let comp = backend.complete(&prompt)?;
        total_ms += comp.latency_ms;
        match rec.outcome {
            pointer_core::FeedbackOutcome::Accepted | pointer_core::FeedbackOutcome::PartialAccepted => {
                acc_sims.push(edit_similarity(&comp.text, &rec.raw_completion));
            }
            pointer_core::FeedbackOutcome::Rejected => {
                rej_total += 1;
                let trimmed = comp.text.trim();
                let is_keep = trimmed == "<|keep|>"
                    || trimmed.is_empty()
                    || trimmed.contains("\"action\":\"keep\"")
                    || trimmed.contains("\"action\": \"keep\"");
                if is_keep || comp.text != rec.raw_completion {
                    rej_avoided += 1;
                }
            }
            pointer_core::FeedbackOutcome::Ignored => {}
        }
    }

    let accepted_avg_similarity = if acc_sims.is_empty() {
        1.0
    } else {
        acc_sims.iter().sum::<f32>() / acc_sims.len() as f32
    };
    let rejected_avoidance_rate = if rej_total == 0 {
        1.0
    } else {
        rej_avoided as f32 / rej_total as f32
    };
    let avg_latency_ms = if records.is_empty() {
        0
    } else {
        total_ms / records.len() as u64
    };

    Ok(ReplayReport {
        backend: backend.name().to_owned(),
        total_replayed: records.len(),
        accepted_avg_similarity,
        rejected_avoidance_rate,
        avg_latency_ms,
    })
}
