//! SFT / DPO / DAPO / NEP-Tokens / Zeta Dataset Exporter & Reward Computation.
//!
//! Converts live developer `TrajectoryRecord`s captured by Pointer into training-ready
//! JSONL datasets for Unsloth, TRL, Axolotl, OpenAI fine-tuning, and MLX-LM.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use anyhow::Result;
use pointer_core::{FeedbackOutcome, PredictionAction, TrajectoryRecord};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportFormat {
    /// OpenAI / Unsloth / TRL ChatML messages JSONL (`{"messages": [...]}`).
    SftChatml,
    /// DPO / DAPO preference pairs (`{"prompt": ..., "chosen": ..., "rejected": ..., "reward": ...}`).
    Dpo,
    /// NEP special-token format from arXiv:2508.10074.
    NepTokens,
    /// Zed Zeta editable-region rewrite format.
    Zeta,
}

impl ExportFormat {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "sft-chatml" | "sft" | "chatml" => Ok(Self::SftChatml),
            "dpo" | "dapo" => Ok(Self::Dpo),
            "nep-tokens" | "nep" => Ok(Self::NepTokens),
            "zeta" => Ok(Self::Zeta),
            other => anyhow::bail!("unknown export format `{other}` (expected: sft-chatml, dpo, nep-tokens, zeta)"),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExportStats {
    pub total_records: usize,
    pub exported_examples: usize,
    pub positive_examples: usize,
    pub keep_examples: usize,
    pub dpo_pairs: usize,
}

/// Cursor Online RL reward (+0.75 accepted, -0.25 rejected, 0.0 ignored).
pub fn cursor_online_rl_reward(outcome: FeedbackOutcome) -> f32 {
    match outcome {
        FeedbackOutcome::Accepted => 0.75,
        FeedbackOutcome::PartialAccepted => 0.50,
        FeedbackOutcome::Rejected => -0.25,
        FeedbackOutcome::Ignored => 0.0,
    }
}

/// Normalized character-level Edit Similarity in `[0.0, 1.0]`.
pub fn edit_similarity(a: &str, b: &str) -> f32 {
    if a == b {
        return 1.0;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let max_len = a_chars.len().max(b_chars.len());
    if max_len == 0 {
        return 1.0;
    }
    // Bounded Levenshtein distance (fast DP with two rows).
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    1.0 - (prev[b_chars.len()] as f32 / max_len as f32)
}

/// Hierarchical DAPO reward from arXiv:2508.02473 Eq. (2):
/// - `+1.0` for exact match
/// - `0.5 * ES` when `ES > 0.5`
/// - `-1.0` otherwise
pub fn nes_dapo_reward(generated: &str, ground_truth: &str) -> f32 {
    if generated == ground_truth {
        return 1.0;
    }
    let es = edit_similarity(generated, ground_truth);
    if es > 0.5 {
        0.5 * es
    } else {
        -1.0
    }
}

/// Load `TrajectoryRecord`s from a JSONL file.
pub fn load_trajectories(path: &Path) -> Result<Vec<TrajectoryRecord>> {
    let file = std::fs::File::open(path)?;
    let reader = BufReader::new(file);
    let mut records = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        records.push(serde_json::from_str(trimmed)?);
    }
    Ok(records)
}

/// Append a single `TrajectoryRecord` to a JSONL file (creating parent directories if needed).
pub fn append_trajectory(path: &Path, record: &TrajectoryRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", serde_json::to_string(record)?)?;
    Ok(())
}

/// Export `records` to `output_path` in `format`, balancing unmodified `-keep` samples
/// to at most `keep_ratio` (default `0.20` per arXiv:2508.02473 Table 6).
pub fn export_dataset(
    records: &[TrajectoryRecord],
    output_path: &Path,
    format: ExportFormat,
    keep_ratio: f32,
) -> Result<ExportStats> {
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = std::fs::File::create(output_path)?;
    let mut stats = ExportStats {
        total_records: records.len(),
        ..ExportStats::default()
    };

    let positive_count = records
        .iter()
        .filter(|r| matches!(r.outcome, FeedbackOutcome::Accepted | FeedbackOutcome::PartialAccepted))
        .count();
    let max_keep = if keep_ratio <= 0.0 {
        0
    } else {
        ((positive_count as f32) * (keep_ratio / (1.0 - keep_ratio).max(0.05))).ceil() as usize
    }
    .max(1);

    for rec in records {
        match format {
            ExportFormat::SftChatml => {
                if matches!(rec.outcome, FeedbackOutcome::Accepted | FeedbackOutcome::PartialAccepted) {
                    let row = json!({
                        "messages": [
                            { "role": "system", "content": rec.system_prompt },
                            { "role": "user", "content": rec.user_prompt },
                            { "role": "assistant", "content": rec.raw_completion },
                        ],
                        "metadata": {
                            "uri": rec.uri,
                            "language": rec.language_id,
                            "backend": rec.backend,
                            "reward": cursor_online_rl_reward(rec.outcome),
                        }
                    });
                    writeln!(out, "{row}")?;
                    stats.positive_examples += 1;
                    stats.exported_examples += 1;
                } else if matches!(rec.outcome, FeedbackOutcome::Rejected) && stats.keep_examples < max_keep {
                    // Rejected suggestion -> preservation (-keep) negative sample!
                    let keep_target = match rec.action {
                        PredictionAction::Keep => rec.raw_completion.clone(),
                        _ => r#"{"action":"keep"}"#.to_owned(),
                    };
                    let row = json!({
                        "messages": [
                            { "role": "system", "content": rec.system_prompt },
                            { "role": "user", "content": rec.user_prompt },
                            { "role": "assistant", "content": keep_target },
                        ],
                        "metadata": {
                            "uri": rec.uri,
                            "language": rec.language_id,
                            "sample_type": "keep_preservation",
                        }
                    });
                    writeln!(out, "{row}")?;
                    stats.keep_examples += 1;
                    stats.exported_examples += 1;
                }
            }
            ExportFormat::Dpo => {
                // Convert Rejected suggestions into DPO/DAPO preference pairs:
                // chosen = `{"action":"keep"}` (abstain), rejected = noisy model completion.
                if matches!(rec.outcome, FeedbackOutcome::Rejected) {
                    let row = json!({
                        "prompt": format!("{}\n\n{}", rec.system_prompt, rec.user_prompt),
                        "chosen": r#"{"action":"keep"}"#,
                        "rejected": rec.raw_completion,
                        "reward_chosen": 0.0,
                        "reward_rejected": cursor_online_rl_reward(rec.outcome),
                    });
                    writeln!(out, "{row}")?;
                    stats.dpo_pairs += 1;
                    stats.exported_examples += 1;
                } else if matches!(rec.outcome, FeedbackOutcome::Accepted) {
                    // Accepted edit preferred over doing nothing (`keep`).
                    let row = json!({
                        "prompt": format!("{}\n\n{}", rec.system_prompt, rec.user_prompt),
                        "chosen": rec.raw_completion,
                        "rejected": r#"{"action":"keep"}"#,
                        "reward_chosen": cursor_online_rl_reward(rec.outcome),
                        "reward_rejected": 0.0,
                    });
                    writeln!(out, "{row}")?;
                    stats.dpo_pairs += 1;
                    stats.exported_examples += 1;
                }
            }
            ExportFormat::NepTokens => {
                if matches!(rec.outcome, FeedbackOutcome::Accepted | FeedbackOutcome::PartialAccepted) {
                    let text = format!(
                        "<|original_code|>\n{}\n<|current_version|>\n{}\n<|next_version|>\n{}",
                        rec.editable_before, rec.user_prompt, rec.raw_completion
                    );
                    writeln!(out, "{}", json!({ "text": text }))?;
                    stats.positive_examples += 1;
                    stats.exported_examples += 1;
                }
            }
            ExportFormat::Zeta => {
                if matches!(rec.outcome, FeedbackOutcome::Accepted | FeedbackOutcome::PartialAccepted) {
                    let row = json!({
                        "input": rec.user_prompt,
                        "output": format!("<|editable_region_start|>\n{}\n<|editable_region_end|>", rec.raw_completion),
                    });
                    writeln!(out, "{row}")?;
                    stats.positive_examples += 1;
                    stats.exported_examples += 1;
                }
            }
        }
    }

    Ok(stats)
}
