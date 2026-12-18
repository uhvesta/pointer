//! `pointer_tune`: Trajectory export, LoRA/MLX fine-tuning recipes, and NEP backend evaluation.

pub mod dataset;
pub mod eval;
pub mod recipes;

pub use dataset::{
    ExportFormat, ExportStats, append_trajectory, cursor_online_rl_reward, edit_similarity,
    export_dataset, load_trajectories, nes_dapo_reward,
};
pub use eval::{EvalCaseResult, EvalReport, evaluate_backend};
pub use recipes::{RecipeTarget, generate_recipe};
