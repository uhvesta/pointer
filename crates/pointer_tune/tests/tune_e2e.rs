//! End-to-End tests for `pointer_tune`:
//! - Live trajectory capture -> SFT / DPO / NEP-Tokens / Zeta dataset export
//! - Unsloth SFT/DPO, MLX-LM LoRA, and Ollama Modelfile recipe generation
//! - Full NEP Benchmark evaluation against the real Copilot SDK bridge simulator

use std::path::PathBuf;
use std::sync::Arc;

use pointer_backends::{CopilotSdkBackend, CopilotSdkConfig};
use pointer_core::{
    EngineConfig, FeedbackOutcome, PointerEngine, Position, PromptFormat, TriggerKind,
};
use pointer_tune::{
    ExportFormat, RecipeTarget, append_trajectory, edit_similarity, evaluate_backend,
    export_dataset, generate_recipe, load_trajectories, nes_dapo_reward,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn copilot_sim_backend() -> Arc<CopilotSdkBackend> {
    let script = repo_root()
        .join("tests/e2e/backends/copilot_sdk_sim.mjs")
        .to_string_lossy()
        .into_owned();
    Arc::new(CopilotSdkBackend::new(CopilotSdkConfig {
        name: "copilot-sdk-sim".to_owned(),
        runtime: "node".to_owned(),
        bridge_script: script,
        model: "gpt-4.1".to_owned(),
        prompt_format: PromptFormat::StructuredJson,
        timeout_ms: 30_000,
        reasoning_effort: None,
    }))
}

#[test]
fn tune_e2e_trajectory_export_and_recipe_generation() {
    let tmp = std::env::temp_dir().join(format!("pointer-tune-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let backend = copilot_sim_backend();
    let mut engine = PointerEngine::new(
        backend,
        EngineConfig {
            enable_calibration_gate: false,
            ..EngineConfig::default()
        },
    );

    // 1. Capture an accepted edit trajectory
    engine.did_open("src/calc.rs".into(), "rust".into(), "fn run(items: &[i32]) {\n    let total = comp\n}\n", 1);
    let p1 = engine.predict("src/calc.rs", Position::new(1, 20), TriggerKind::Explicit).unwrap();
    engine.record_feedback(&p1.id, FeedbackOutcome::Accepted);

    // 2. Capture a rejected noisy trajectory
    engine.did_open("src/noisy.rs".into(), "rust".into(), "// TODO: noisy_probe\n", 1);
    let p2 = engine.predict("src/noisy.rs", Position::new(0, 20), TriggerKind::Automatic).unwrap();
    engine.record_feedback(&p2.id, FeedbackOutcome::Rejected);

    assert_eq!(engine.trajectories().len(), 2);

    // Save trajectories to JSONL and reload
    let traj_path = tmp.join("trajectories.jsonl");
    for rec in engine.trajectories() {
        append_trajectory(&traj_path, rec).unwrap();
    }
    let loaded = load_trajectories(&traj_path).unwrap();
    assert_eq!(loaded.len(), 2);

    // Export all 4 training formats!
    let sft_stats = export_dataset(&loaded, &tmp.join("sft.jsonl"), ExportFormat::SftChatml, 0.2).unwrap();
    assert_eq!(sft_stats.positive_examples, 1);
    assert_eq!(sft_stats.keep_examples, 1);

    let dpo_stats = export_dataset(&loaded, &tmp.join("dpo.jsonl"), ExportFormat::Dpo, 0.2).unwrap();
    assert_eq!(dpo_stats.dpo_pairs, 2);

    let nep_stats = export_dataset(&loaded, &tmp.join("nep.jsonl"), ExportFormat::NepTokens, 0.2).unwrap();
    assert_eq!(nep_stats.exported_examples, 1);

    let zeta_stats = export_dataset(&loaded, &tmp.join("zeta.jsonl"), ExportFormat::Zeta, 0.2).unwrap();
    assert_eq!(zeta_stats.exported_examples, 1);

    // Generate all 4 fine-tuning recipes!
    let recipe_dir = tmp.join("recipes");
    for target in [
        RecipeTarget::UnslothSft,
        RecipeTarget::UnslothDpo,
        RecipeTarget::MlxLora,
        RecipeTarget::OllamaModelfile,
    ] {
        let path = generate_recipe(target, "Qwen/Qwen2.5-Coder-7B-Instruct", "sft.jsonl", &recipe_dir).unwrap();
        assert!(std::path::Path::new(&path).exists(), "missing generated recipe: {path}");
    }

    // Verify reward & similarity math
    assert_eq!(nes_dapo_reward("let x = 1;", "let x = 1;"), 1.0);
    assert!(edit_similarity("compute_total(items)", "compute_total(item)") > 0.9);
    assert_eq!(nes_dapo_reward("completely_wrong", "let x = 1;"), -1.0);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn tune_e2e_nep_benchmark_evaluates_copilot_sdk_backend() {
    let backend = copilot_sim_backend();
    let report = evaluate_backend(backend.clone()).unwrap();
    assert_eq!(report.total_cases, 12);
    assert_eq!(report.exact_match_rate, 1.0, "expected 100% EMR on Copilot SDK sim: {report:?}");
    assert_eq!(report.position_accuracy, 1.0);
    assert_eq!(report.keep_accuracy, 1.0);
    assert!(report.avg_edit_similarity >= 0.99);

    let reports = pointer_tune::compare_backends(vec![backend.clone()]).unwrap();
    let table = pointer_tune::format_comparison_table(&reports);
    assert!(table.contains("copilot-sdk-sim") && table.contains("100%"));

    let mut engine = PointerEngine::new(
        backend.clone(),
        EngineConfig {
            enable_calibration_gate: false,
            ..EngineConfig::default()
        },
    );
    engine.did_open("src/calc.rs".into(), "rust".into(), "fn run(items: &[i32]) {\n    let total = comp\n}\n", 1);
    let p = engine.predict("src/calc.rs", Position::new(1, 20), TriggerKind::Explicit).unwrap();
    engine.record_feedback(&p.id, FeedbackOutcome::Accepted);
    let replay = pointer_tune::replay_trajectories(engine.trajectories(), backend).unwrap();
    assert_eq!(replay.total_replayed, 1);
    assert!(replay.accepted_avg_similarity >= 0.99);
}
