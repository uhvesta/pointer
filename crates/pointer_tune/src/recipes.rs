//! One-command Fine-Tuning Recipe Generator (Unsloth SFT/DPO, MLX-LM LoRA, Ollama Modelfile).

use std::path::Path;

use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipeTarget {
    UnslothSft,
    UnslothDpo,
    MlxLora,
    OllamaModelfile,
}

impl RecipeTarget {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "unsloth-sft" => Ok(Self::UnslothSft),
            "unsloth-dpo" => Ok(Self::UnslothDpo),
            "mlx-lora" => Ok(Self::MlxLora),
            "ollama-modelfile" => Ok(Self::OllamaModelfile),
            other => anyhow::bail!(
                "unknown recipe target `{other}` (expected: unsloth-sft, unsloth-dpo, mlx-lora, ollama-modelfile)"
            ),
        }
    }
}

/// Generate a ready-to-run fine-tuning script/config in `out_dir` and return the created file path.
pub fn generate_recipe(
    target: RecipeTarget,
    base_model: &str,
    dataset_path: &str,
    out_dir: &Path,
) -> Result<String> {
    std::fs::create_dir_all(out_dir)?;
    let (filename, content) = match target {
        RecipeTarget::UnslothSft => (
            "train_sft_unsloth.py",
            format!(
                r#"#!/usr/bin/env python3
"""Pointer Next Edit Prediction — SFT LoRA Training Script (Unsloth + TRL)."""
from datasets import load_dataset
from trl import SFTConfig, SFTTrainer
from unsloth import FastLanguageModel

BASE_MODEL = "{base_model}"
DATASET_PATH = "{dataset_path}"
OUTPUT_DIR = "./pointer-sft-lora"

model, tokenizer = FastLanguageModel.from_pretrained(
    model_name=BASE_MODEL,
    max_seq_length=4096,
    load_in_4bit=True,
)
model = FastLanguageModel.get_peft_model(
    model,
    r=16,
    lora_alpha=32,
    target_modules=["q_proj", "k_proj", "v_proj", "o_proj", "gate_proj", "up_proj", "down_proj"],
    lora_dropout=0.0,
)

dataset = load_dataset("json", data_files=DATASET_PATH, split="train")

def format_chat(example):
    return {{"text": tokenizer.apply_chat_template(example["messages"], tokenize=False)}}

dataset = dataset.map(format_chat)
trainer = SFTTrainer(
    model=model,
    tokenizer=tokenizer,
    train_dataset=dataset,
    args=SFTConfig(
        output_dir=OUTPUT_DIR,
        per_device_train_batch_size=4,
        gradient_accumulation_steps=4,
        learning_rate=1e-4,
        num_train_epochs=2,
        warmup_steps=10,
        logging_steps=10,
        save_strategy="epoch",
        bf16=True,
    ),
)
trainer.train()
model.save_pretrained_gguf(OUTPUT_DIR + "-gguf", tokenizer, quantization_method="q4_k_m")
print("Done! Package into Ollama with `pointer-tune recipe --target ollama-modelfile`.")
"#
            ),
        ),
        RecipeTarget::UnslothDpo => (
            "train_dpo_unsloth.py",
            format!(
                r#"#!/usr/bin/env python3
"""Pointer Next Edit Prediction — DPO/DAPO Preference Alignment Script (Unsloth + TRL)."""
from datasets import load_dataset
from trl import DPOConfig, DPOTrainer
from unsloth import FastLanguageModel

BASE_MODEL = "{base_model}"
DATASET_PATH = "{dataset_path}"
OUTPUT_DIR = "./pointer-dpo-lora"

model, tokenizer = FastLanguageModel.from_pretrained(
    model_name=BASE_MODEL,
    max_seq_length=4096,
    load_in_4bit=True,
)
model = FastLanguageModel.get_peft_model(model, r=16, lora_alpha=32)
dataset = load_dataset("json", data_files=DATASET_PATH, split="train")

trainer = DPOTrainer(
    model=model,
    ref_model=None,
    tokenizer=tokenizer,
    train_dataset=dataset,
    args=DPOConfig(
        output_dir=OUTPUT_DIR,
        beta=0.1,
        learning_rate=5e-6,
        per_device_train_batch_size=2,
        gradient_accumulation_steps=4,
        num_train_epochs=1,
        bf16=True,
    ),
)
trainer.train()
model.save_pretrained(OUTPUT_DIR)
"#
            ),
        ),
        RecipeTarget::MlxLora => (
            "mlx_lora_config.yaml",
            format!(
                r#"# Pointer Apple Silicon Local LoRA Tuning (mlx-lm)
# Run with: mlx_lm.lora --config mlx_lora_config.yaml
model: "{base_model}"
train: true
data: "{dataset_path}"
fine_tune_type: lora
batch_size: 2
iters: 400
learning_rate: 1e-4
lora_layers: 16
adapter_path: "./pointer-mlx-adapters"
max_seq_length: 4096
"#
            ),
        ),
        RecipeTarget::OllamaModelfile => (
            "Modelfile.pointer",
            format!(
                r#"# Build with: ollama create pointer-custom -f Modelfile.pointer
# Then switch in Pointer: :PointerBackend pointer-custom
FROM {base_model}
PARAMETER temperature 0.0
PARAMETER num_ctx 8192
PARAMETER stop "<|editable_region_end|>"
SYSTEM "You are Pointer, a low-latency Next Edit Prediction engine."
"#
            ),
        ),
    };

    let full_path = out_dir.join(filename);
    std::fs::write(&full_path, content)?;
    Ok(full_path.to_string_lossy().into_owned())
}
