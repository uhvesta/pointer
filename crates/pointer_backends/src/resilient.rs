//! Resilient Composite Backends: `FallbackBackend` (with circuit breaker) and `RouterBackend`.
//!
//! - `FallbackBackend`: tries backends in priority order, tripping a per-backend circuit
//!   breaker after `failure_threshold` consecutive non-cancelled errors and skipping open
//!   circuits until `cooldown` elapses (probing all as a last resort if every circuit is open).
//! - `RouterBackend`: routes simple inline completions to a fast low-latency backend and
//!   escalates complex prompts (large context, active diagnostics, refactoring intent, or
//!   cross-file context) to a stronger deep backend, with automatic cross-fallback on error.

use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use pointer_core::{BackendCompletion, CompiledPrompt, PredictionBackend, PromptFormat};

/// Pass a request on to `backend`, in the format it wants, and note which format it answered in.
pub(crate) fn ask(
    backend: &Arc<dyn PredictionBackend>,
    prompt: &CompiledPrompt,
    cancel: &AtomicBool,
) -> Result<BackendCompletion> {
    if backend.formats().len() > 1 {
        return backend.complete_cancellable(prompt, cancel);
    }
    let format = backend.prompt_format();
    let mut completion = backend.complete_cancellable(prompt.in_format(format), cancel)?;
    completion.format.get_or_insert(format);
    Ok(completion)
}

fn all_formats<'a>(backends: impl IntoIterator<Item = &'a Arc<dyn PredictionBackend>>) -> Vec<PromptFormat> {
    backends.into_iter().flat_map(|backend| backend.formats()).collect()
}

#[derive(Clone, Debug, Default)]
struct CircuitState {
    consecutive_failures: u32,
    open_until: Option<Instant>,
}

/// Priority-ordered fallback chain with per-backend circuit breakers.
pub struct FallbackBackend {
    name: String,
    backends: Vec<Arc<dyn PredictionBackend>>,
    failure_threshold: u32,
    cooldown: Duration,
    circuits: Mutex<Vec<CircuitState>>,
}

impl FallbackBackend {
    pub fn new(
        name: impl Into<String>,
        backends: Vec<Arc<dyn PredictionBackend>>,
        failure_threshold: u32,
        cooldown: Duration,
    ) -> Self {
        let n = backends.len();
        Self {
            name: name.into(),
            backends,
            failure_threshold: failure_threshold.max(1),
            cooldown,
            circuits: Mutex::new(vec![CircuitState::default(); n]),
        }
    }

    fn execute(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
        if self.backends.is_empty() {
            return Err(anyhow!("FallbackBackend `{}` has no configured backends", self.name));
        }
        let now = Instant::now();
        let closed_indices: Vec<usize> = {
            let guard = self.circuits.lock().expect("circuit mutex");
            guard
                .iter()
                .enumerate()
                .filter(|(_, s)| s.open_until.is_none_or(|until| now >= until))
                .map(|(i, _)| i)
                .collect()
        };
        let candidates: Vec<usize> = if closed_indices.is_empty() {
            (0..self.backends.len()).collect()
        } else {
            closed_indices
        };

        let mut last_err = None;
        for idx in candidates {
            if cancel.load(Ordering::SeqCst) {
                return Err(anyhow!("prediction cancelled"));
            }
            let backend = &self.backends[idx];
            match ask(backend, prompt, cancel) {
                Ok(mut comp) => {
                    if let Ok(mut guard) = self.circuits.lock() {
                        guard[idx].consecutive_failures = 0;
                        guard[idx].open_until = None;
                    }
                    comp.backend_name = format!("{}[{}]", self.name, comp.backend_name);
                    return Ok(comp);
                }
                Err(err) => {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(err);
                    }
                    if let Ok(mut guard) = self.circuits.lock() {
                        guard[idx].consecutive_failures =
                            guard[idx].consecutive_failures.saturating_add(1);
                        if guard[idx].consecutive_failures >= self.failure_threshold {
                            guard[idx].open_until = Some(Instant::now() + self.cooldown);
                        }
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("all fallback backends failed")))
    }
}

impl PredictionBackend for FallbackBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.backends
            .first()
            .map_or(PromptFormat::StructuredJson, |b| b.prompt_format())
    }

    fn formats(&self) -> Vec<PromptFormat> {
        all_formats(&self.backends)
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        self.execute(prompt, &AtomicBool::new(false))
    }

    fn complete_cancellable(
        &self,
        prompt: &CompiledPrompt,
        cancel: &AtomicBool,
    ) -> Result<BackendCompletion> {
        self.execute(prompt, cancel)
    }
}

/// Complexity-aware router between a fast low-latency backend and a deep high-accuracy backend.
pub struct RouterBackend {
    name: String,
    fast: Arc<dyn PredictionBackend>,
    deep: Arc<dyn PredictionBackend>,
    complexity_chars: usize,
}

impl RouterBackend {
    pub fn new(
        name: impl Into<String>,
        fast: Arc<dyn PredictionBackend>,
        deep: Arc<dyn PredictionBackend>,
        complexity_chars: usize,
    ) -> Self {
        Self {
            name: name.into(),
            fast,
            deep,
            complexity_chars: complexity_chars.max(256),
        }
    }

    pub fn is_complex(&self, prompt: &CompiledPrompt) -> bool {
        // A raw prompt for a small model has none of these headings.
        let prompt = prompt.in_format(self.deep.prompt_format());
        prompt.prompt.len() >= self.complexity_chars
            || prompt.prompt.contains("### Active Diagnostics")
            || prompt.prompt.contains("### Inferred Refactoring Intent")
            || prompt.prompt.contains("### Related Cross-File Context")
    }

    fn execute(&self, prompt: &CompiledPrompt, cancel: &AtomicBool) -> Result<BackendCompletion> {
        let (primary, secondary) = if self.is_complex(prompt) {
            (&self.deep, &self.fast)
        } else {
            (&self.fast, &self.deep)
        };
        match ask(primary, prompt, cancel) {
            Ok(mut comp) => {
                comp.backend_name = format!("{}[{}]", self.name, comp.backend_name);
                Ok(comp)
            }
            Err(err) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(err);
                }
                let mut comp = ask(secondary, prompt, cancel)?;
                comp.backend_name = format!("{}[{}]", self.name, comp.backend_name);
                Ok(comp)
            }
        }
    }
}

impl PredictionBackend for RouterBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn prompt_format(&self) -> PromptFormat {
        self.fast.prompt_format()
    }

    fn formats(&self) -> Vec<PromptFormat> {
        all_formats([&self.fast, &self.deep])
    }

    fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
        self.execute(prompt, &AtomicBool::new(false))
    }

    fn complete_cancellable(
        &self,
        prompt: &CompiledPrompt,
        cancel: &AtomicBool,
    ) -> Result<BackendCompletion> {
        self.execute(prompt, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockBackend;

    struct FailingBackend {
        name: String,
        calls: Mutex<u32>,
    }

    impl PredictionBackend for FailingBackend {
        fn name(&self) -> &str {
            &self.name
        }

        fn prompt_format(&self) -> PromptFormat {
            PromptFormat::StructuredJson
        }

        fn complete(&self, _prompt: &CompiledPrompt) -> Result<BackendCompletion> {
            *self.calls.lock().unwrap() += 1;
            Err(anyhow!("simulated outage"))
        }
    }

    fn sample_prompt(text: &str) -> CompiledPrompt {
        CompiledPrompt::new(PromptFormat::StructuredJson, text, 128)
    }

    #[test]
    fn fallback_trips_circuit_breaker_and_recovers_after_cooldown() {
        let primary = Arc::new(FailingBackend {
            name: "primary".to_owned(),
            calls: Mutex::new(0),
        });
        let backup = Arc::new(MockBackend::new(
            "backup",
            PromptFormat::StructuredJson,
            r#"{"action":"keep"}"#,
        ));

        let fb = FallbackBackend::new(
            "resilient",
            vec![primary.clone(), backup],
            2,
            Duration::from_millis(60),
        );
        let p = sample_prompt("let x = 1;");

        let r1 = fb.complete(&p).unwrap();
        assert_eq!(r1.backend_name, "resilient[backup]");
        let r2 = fb.complete(&p).unwrap();
        assert_eq!(r2.backend_name, "resilient[backup]");
        assert_eq!(*primary.calls.lock().unwrap(), 2);

        // Circuit is now open -> primary must be skipped completely!
        let r3 = fb.complete(&p).unwrap();
        assert_eq!(r3.backend_name, "resilient[backup]");
        assert_eq!(*primary.calls.lock().unwrap(), 2);

        // After cooldown elapses, primary is probed again.
        std::thread::sleep(Duration::from_millis(75));
        let _ = fb.complete(&p).unwrap();
        assert_eq!(*primary.calls.lock().unwrap(), 3);
    }

    #[test]
    fn router_dispatches_simple_to_fast_and_complex_to_deep() {
        let fast = Arc::new(MockBackend::new("fast", PromptFormat::StructuredJson, r#"{"action":"keep"}"#));
        let deep = Arc::new(MockBackend::new("deep", PromptFormat::StructuredJson, r#"{"action":"keep"}"#));
        let router = RouterBackend::new("smart", fast, deep, 4000);

        let simple = sample_prompt("let a = 1;");
        assert_eq!(router.complete(&simple).unwrap().backend_name, "smart[fast]");

        let complex = sample_prompt("### Active Diagnostics\n- src/a.rs:1:1 [Error] missing field");
        assert_eq!(router.complete(&complex).unwrap().backend_name, "smart[deep]");
    }

    /// Repeats the prompt it was given.
    struct Echo(PromptFormat);

    impl PredictionBackend for Echo {
        fn name(&self) -> &str {
            "echo"
        }

        fn prompt_format(&self) -> PromptFormat {
            self.0
        }

        fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
            Ok(BackendCompletion::new(prompt.prompt.as_str(), "echo", 1))
        }
    }

    #[test]
    fn a_local_model_can_fall_back_to_a_hosted_one_that_wants_another_format() {
        let local = Arc::new(FailingBackend { name: "zeta".into(), calls: Mutex::new(0) });
        let chain: Vec<Arc<dyn PredictionBackend>> = vec![local, Arc::new(Echo(PromptFormat::EditSpan))];
        let fallback = FallbackBackend::new("auto", chain, 2, Duration::from_secs(1));
        let mut prompt = CompiledPrompt::new(PromptFormat::StructuredJson, "for the local model", 9);
        for format in fallback.formats() {
            if format != prompt.format {
                prompt.alternates.push(CompiledPrompt::new(format, "for the hosted model", 9));
            }
        }
        let done = fallback.complete(&prompt).unwrap();
        assert_eq!((done.text.as_str(), done.format), ("for the hosted model", Some(PromptFormat::EditSpan)));
    }
}
