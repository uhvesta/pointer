//! `pointer_tune`: Trajectory export, LoRA/MLX fine-tuning recipes, and NEP backend evaluation.

pub mod bench;
pub mod commits;
pub mod dataset;
pub mod eval;
pub mod recipes;

pub use commits::{missing_names, run_commits};
pub use bench::{BenchReport, CaseResult, Outcome, baseline, format_bench, format_context, missing_context, run_bench, run_goals};
pub use dataset::{
    ExportFormat, ExportStats, append_trajectory, cursor_online_rl_reward, edit_similarity,
    export_dataset, load_trajectories, nes_dapo_reward,
};
pub use eval::{
    EvalCaseResult, EvalReport, ReplayReport, compare_backends, evaluate_backend,
    format_comparison_table, replay_trajectories,
};
pub use recipes::{RecipeTarget, generate_recipe};
