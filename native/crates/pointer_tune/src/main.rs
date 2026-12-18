//! `pointer-tune` CLI: Export SFT/DPO/DAPO datasets, generate LoRA/MLX/Ollama recipes,
//! and benchmark any Pointer backend on Next Edit Prediction.

use std::path::PathBuf;

use anyhow::Result;
use pointer_backends::{BackendRegistry, PointerConfig};
use pointer_tune::{
    ExportFormat, RecipeTarget, evaluate_backend, export_dataset, generate_recipe,
    load_trajectories,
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
        "--help" | "-h" | "help" => print_help(),
        other => anyhow::bail!("unknown subcommand `{other}` (expected: export, recipe, eval)"),
    }
    Ok(())
}

fn print_help() {
    println!(
        "pointer-tune {}\n\
         Subcommands:\n\
         \x20 export --input <trajectories.jsonl> --output <out.jsonl> [--format sft-chatml|dpo|nep-tokens|zeta] [--keep-ratio 0.2]\n\
         \x20 recipe --target unsloth-sft|unsloth-dpo|mlx-lora|ollama-modelfile [--base-model MODEL] [--dataset PATH] [--out-dir DIR]\n\
         \x20 eval   [--config PATH] [--backend NAME]",
        env!("CARGO_PKG_VERSION")
    );
}
