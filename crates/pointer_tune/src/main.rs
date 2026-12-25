//! `pointer-tune` CLI: Export SFT/DPO/DAPO datasets, generate LoRA/MLX/Ollama recipes,
//! and benchmark any Pointer backend on Next Edit Prediction.

use std::path::PathBuf;

use anyhow::Result;
use pointer_backends::{BackendRegistry, PointerConfig};
use pointer_core::PromptFormat;
use pointer_tune::{
    ExportFormat, RecipeTarget, baseline, compare_backends, evaluate_backend, missing_names, run_commits, export_dataset, format_bench, format_context, missing_context,
    format_comparison_table, generate_recipe, load_trajectories, replay_trajectories, run_bench, run_goals,
};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        print_help();
        return Ok(());
    };

    match cmd.as_str() {
        "export" => {
            let mut input: Option<PathBuf> = None;
            let mut output: Option<PathBuf> = None;
            let mut format = ExportFormat::SftChatml;
            let mut keep_ratio = 0.20_f32;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--input" => input = args.next().map(PathBuf::from),
                    "--output" => output = args.next().map(PathBuf::from),
                    "--format" => {
                        let v = args.next().ok_or_else(|| anyhow::anyhow!("missing --format value"))?;
                        format = ExportFormat::parse(&v)?;
                    }
                    "--keep-ratio" => {
                        let v = args.next().ok_or_else(|| anyhow::anyhow!("missing --keep-ratio value"))?;
                        keep_ratio = v.parse()?;
                    }
                    other => anyhow::bail!("unknown export flag: {other}"),
                }
            }
            let input = input.ok_or_else(|| anyhow::anyhow!("--input <trajectories.jsonl> is required"))?;
            let output = output.ok_or_else(|| anyhow::anyhow!("--output <train.jsonl> is required"))?;
            let records = load_trajectories(&input)?;
            let stats = export_dataset(&records, &output, format, keep_ratio)?;
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
        "recipe" => {
            let mut target = RecipeTarget::UnslothSft;
            let mut base_model = "Qwen/Qwen2.5-Coder-7B-Instruct".to_owned();
            let mut dataset = "train.jsonl".to_owned();
            let mut out_dir = PathBuf::from("./pointer-tune-out");
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--target" => {
                        let v = args.next().ok_or_else(|| anyhow::anyhow!("missing --target value"))?;
                        target = RecipeTarget::parse(&v)?;
                    }
                    "--base-model" => base_model = args.next().ok_or_else(|| anyhow::anyhow!("missing --base-model"))?,
                    "--dataset" => dataset = args.next().ok_or_else(|| anyhow::anyhow!("missing --dataset"))?,
                    "--out-dir" => out_dir = PathBuf::from(args.next().ok_or_else(|| anyhow::anyhow!("missing --out-dir"))?),
                    other => anyhow::bail!("unknown recipe flag: {other}"),
                }
            }
            let path = generate_recipe(target, &base_model, &dataset, &out_dir)?;
            println!("Generated tuning recipe: {path}");
        }
        "eval" => {
            let mut config_path: Option<PathBuf> = None;
            let mut backend_name: Option<String> = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--config" => config_path = args.next().map(PathBuf::from),
                    "--backend" => backend_name = args.next(),
                    other => anyhow::bail!("unknown eval flag: {other}"),
                }
            }
            let mut cfg = match config_path {
                Some(p) => PointerConfig::load_from_path(&p)?,
                None => PointerConfig::load_default(std::env::current_dir().ok().as_deref()),
            };
            if let Some(name) = backend_name {
                cfg.active_backend = name;
            }
            let reg = BackendRegistry::from_config(&cfg)?;
            let report = evaluate_backend(reg.active())?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        "bench" => {
            let mut config_path: Option<PathBuf> = None;
            let mut names: Vec<String> = Vec::new();
            let (mut repeat, mut as_json, mut show, mut only_context, mut only_goals) = (1, false, false, false, false);
            let (mut commits, mut cases): (Option<PathBuf>, usize) = (None, 100);
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--config" => config_path = args.next().map(PathBuf::from),
                    "--backend" | "--backends" => {
                        names.extend(args.next().unwrap_or_default().split(',').map(|n| n.trim().to_owned()));
                    }
                    "--repeat" => repeat = args.next().unwrap_or_default().parse()?,
                    "--json" => as_json = true,
                    "--show" => show = true,
                    "--commits" => commits = args.next().map(PathBuf::from),
                    "--cases" => cases = args.next().unwrap_or_default().parse()?,
                    "--goals" => only_goals = true,
                    "--context" => only_context = true,
                    other => anyhow::bail!("unknown bench flag: {other}"),
                }
            }
            if only_context && let Some(repo) = &commits {
                print!("{}", missing_names(repo, cases, show)?);
                return Ok(());
            }
            if only_context {
                for format in [PromptFormat::EditSpan, PromptFormat::Zeta2_1, PromptFormat::Fim] {
                    print!("{}", format_context(format, &missing_context(format)?));
                }
                return Ok(());
            }
            let cfg = match config_path {
                Some(p) => PointerConfig::load_from_path(&p)?,
                None => PointerConfig::load_default(std::env::current_dir().ok().as_deref()),
            };
            let mut registry = BackendRegistry::from_config(&cfg)?;
            if names.is_empty() {
                names.push(registry.active_name().to_owned());
            }
            if let Some(repo) = &commits {
                for name in names {
                    println!("{name}: {}", run_commits(&registry.switch(&name)?, repo, cases, show, only_goals)?);
                }
                return Ok(());
            }
            let mut reports = if only_goals { Vec::new() } else { vec![baseline()?] };
            for name in names {
                eprintln!("running {name} ...");
                let backend = registry.switch(&name)?;
                if only_goals {
                    reports.extend(run_goals(&backend, repeat)?);
                } else {
                    reports.push(run_bench(&backend, repeat)?);
                }
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reports)?);
            } else {
                print!("{}", format_bench(&reports, show));
            }
        }
        "compare" => {
            let mut config_path: Option<PathBuf> = None;
            let mut backends_arg: Option<String> = None;
            let mut as_json = false;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--config" => config_path = args.next().map(PathBuf::from),
                    "--backends" => backends_arg = args.next(),
                    "--json" => as_json = true,
                    other => anyhow::bail!("unknown compare flag: {other}"),
                }
            }
            let cfg = match config_path {
                Some(p) => PointerConfig::load_from_path(&p)?,
                None => PointerConfig::load_default(std::env::current_dir().ok().as_deref()),
            };
            let mut reg = BackendRegistry::from_config(&cfg)?;
            let names: Vec<String> = match backends_arg {
                Some(list) => list.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect(),
                None => reg.list(),
            };
            let mut selected = Vec::with_capacity(names.len());
            for name in names {
                selected.push(reg.switch(&name)?);
            }
            let reports = compare_backends(selected)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reports)?);
            } else {
                print!("{}", format_comparison_table(&reports));
            }
        }
        "replay" => {
            let mut config_path: Option<PathBuf> = None;
            let mut backend_name: Option<String> = None;
            let mut trajectories_path: Option<PathBuf> = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--config" => config_path = args.next().map(PathBuf::from),
                    "--backend" => backend_name = args.next(),
                    "--trajectories" => trajectories_path = args.next().map(PathBuf::from),
                    other => anyhow::bail!("unknown replay flag: {other}"),
                }
            }
            let traj_path = trajectories_path
                .ok_or_else(|| anyhow::anyhow!("--trajectories <path.jsonl> is required"))?;
            let records = load_trajectories(&traj_path)?;
            let mut cfg = match config_path {
                Some(p) => PointerConfig::load_from_path(&p)?,
                None => PointerConfig::load_default(std::env::current_dir().ok().as_deref()),
            };
            if let Some(name) = backend_name {
                cfg.active_backend = name;
            }
            let reg = BackendRegistry::from_config(&cfg)?;
            let report = replay_trajectories(&records, reg.active())?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        "--help" | "-h" | "help" => print_help(),
        other => anyhow::bail!("unknown subcommand `{other}` (expected: export, recipe, eval, compare, replay)"),
    }
    Ok(())
}

fn print_help() {
    println!(
        "pointer-tune {}\n\
         Subcommands:\n\
         \x20 export  --input <trajectories.jsonl> --output <out.jsonl> [--format sft-chatml|dpo|nep-tokens|zeta] [--keep-ratio 0.2]\n\
         \x20 recipe  --target unsloth-sft|unsloth-dpo|mlx-lora|ollama-modelfile [--base-model MODEL] [--dataset PATH] [--out-dir DIR]\n\
         \x20 bench   [--config PATH] [--backends a,b] [--repeat N] [--show] [--json]   accuracy and speed on realistic edits\n\
         \x20 bench   --goals [--backends a,b] [--repeat N]   edits that depend on the user's goal, without it and with it\n\
         \x20         With --commits REPO, each real edit runs twice too, the second time with the commit's message as the goal\n\
         \x20 eval    [--config PATH] [--backend NAME]   the 12 cases that the simulators also know\n\
         \x20 compare [--config PATH] [--backends a,b] [--json]\n\
         \x20 replay  --trajectories <path.jsonl> [--config PATH] [--backend NAME]",
        env!("CARGO_PKG_VERSION")
    );
}
