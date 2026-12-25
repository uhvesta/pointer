//! `pointer-tune bench`: how often a model's suggestions are right, on edits people really make.
//!
//! The cases are in `bench/cases.txt`. Nothing here knows the answers to any model or simulator,
//! so the numbers mean something only for a real model.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use pointer_backends::MockBackend;
use pointer_core::{
    EngineConfig, PointerEngine, Position, PredictionAction, PredictionBackend, PromptFormat, TriggerKind,
};
use serde::{Deserialize, Serialize};

use crate::dataset::edit_similarity;
use crate::eval::apply_text_edits;

const CASES: &str = include_str!("../bench/cases.txt");
const CONTEXT_CASES: &str = include_str!("../bench/context.txt");
const GOAL_CASES: &str = include_str!("../bench/goals.txt");
const CURSOR: char = '‸';

#[derive(Clone, Debug, PartialEq)]
enum Want {
    /// Any of these texts.
    Text(Vec<String>),
    /// A place, with the line counted from 0.
    Jump(String, usize),
    Quiet,
}

#[derive(Clone, Debug)]
struct Case {
    name: String,
    path: String,
    others: Vec<(String, String)>,
    /// Files of the project that are not open.
    on_disk: Vec<(String, String)>,
    /// What a language server would say: a name, and where it or its type is declared.
    declared: Vec<(String, String, usize)>,
    /// What the prompt has to hold.
    needs: Vec<String>,
    /// What the user said they are working on.
    goal: Option<String>,
    before: Option<String>,
    now: String,
    cursor: Position,
    want: Want,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Exactly what was wanted, or silence where nothing was.
    Right,
    /// Not all of what was wanted, but at least half of the way there.
    Close,
    Wrong,
    /// Nothing, where something was wanted.
    Silent,
    /// The request failed.
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaseResult {
    pub name: String,
    pub outcome: Outcome,
    pub latency_ms: u64,
    /// What came back, for everything that wasn't right.
    pub got: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchReport {
    pub backend: String,
    pub cases: Vec<CaseResult>,
    /// Of the cases that want an edit, how many got exactly that.
    pub right: f32,
    /// Of the cases that want a jump, how many got it. Pointer finds these without the model, so
    /// they say only that the model doesn't get in the way.
    pub jumps: f32,
    /// Of the edits and other suggestions shown, those jumps aside, how many were exactly right.
    pub precision: f32,
    /// Of the cases that want nothing, how many got nothing.
    pub quiet: f32,
    pub p50_latency_ms: u64,
    pub p90_latency_ms: u64,
}

fn parse_cases(text: &str) -> Result<Vec<Case>> {
    let mut cases = Vec::new();
    for chunk in text.split("\n=== ").skip(1) {
        let (title, body) = chunk.split_once('\n').context("a case without a body")?;
        let (name, path) = title.split_once(" | ").with_context(|| format!("no path in `{title}`"))?;
        let case = parse_case(name, path.trim(), body).with_context(|| format!("in case `{name}`"))?;
        cases.push(case);
    }
    Ok(cases)
}

fn parse_case(name: &str, path: &str, body: &str) -> Result<Case> {
    let (mut before, mut now, mut others, mut wanted, mut want) = (None, None, Vec::new(), Vec::new(), None);
    let (mut on_disk, mut declared, mut needs, mut goal) = (Vec::new(), Vec::new(), Vec::new(), None);
    for section in format!("\n{body}").split("\n--- ").skip(1) {
        let (heading, content) = section.split_once('\n').unwrap_or((section, ""));
        let content = format!("{}\n", content.trim_end_matches('\n'));
        match heading.trim().split_once(' ').unwrap_or((heading.trim(), "")) {
            ("goal", _) => goal = Some(content),
            ("before", _) => before = Some(content),
            ("now", _) => now = Some(content),
            ("file", other) => others.push((other.to_owned(), content)),
            ("disk", path) => on_disk.push((path.to_owned(), content)),
            ("declared", place) => {
                let (name, place) = place.split_once(' ').context("declared needs a name and path:line")?;
                let (path, line) = place.rsplit_once(':').context("declared needs path:line")?;
                declared.push((name.to_owned(), path.to_owned(), line.parse::<usize>()? - 1));
            }
            ("needs", _) => needs = content.lines().map(|line| line.trim().to_owned()).collect(),
            ("want", _) => wanted.push(content),
            ("quiet", _) => want = Some(Want::Quiet),
            ("jump", place) => {
                let (uri, line) = place.rsplit_once(':').context("jump needs path:line")?;
                want = Some(Want::Jump(uri.to_owned(), line.parse::<usize>()? - 1));
            }
            (other, _) => bail!("unknown section `{other}`"),
        }
    }
    let marked = now.context("no `now` section")?;
    let (head, tail) = marked.split_once(CURSOR).context("no cursor in `now`")?;
    let last_line = head.rsplit('\n').next().unwrap_or(head);
    let cursor = Position::new(head.matches('\n').count(), last_line.chars().count());
    let want = match want {
        Some(want) => want,
        None if !needs.is_empty() => Want::Quiet,
        None if wanted.is_empty() => bail!("nothing wanted"),
        None => Want::Text(wanted),
    };
    Ok(Case {
        name: name.to_owned(),
        path: path.to_owned(),
        others,
        on_disk,
        declared,
        needs,
        goal,
        before,
        now: format!("{head}{tail}"),
        cursor,
        want,
    })
}

pub(crate) fn language_of(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default() {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "py" => "python",
        "go" => "go",
        "css" => "css",
        "java" => "java",
        "json" => "json",
        "md" => "markdown",
        _ => "plaintext",
    }
}

fn without_trailing_space(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    lines.join("\n").trim_end().to_owned()
}

fn judge(case: &Case, action: &PredictionAction) -> (Outcome, String) {
    let got = match action {
        PredictionAction::Keep => {
            let outcome = if case.want == Want::Quiet { Outcome::Right } else { Outcome::Silent };
            return (outcome, String::new());
        }
        PredictionAction::Jump { target } => {
            let there = Want::Jump(target.uri.clone(), target.position.line);
            let outcome = if there == case.want { Outcome::Right } else { Outcome::Wrong };
            return (outcome, format!("jump to {}:{}", target.uri, target.position.line + 1));
        }
        PredictionAction::Edit { edits, .. } => without_trailing_space(&apply_text_edits(&case.now, edits)),
    };
    let Want::Text(wanted) = &case.want else { return (Outcome::Wrong, got) };
    let now = without_trailing_space(&case.now);
    let mut outcome = Outcome::Wrong;
    for want in wanted.iter().map(|want| without_trailing_space(want)) {
        if got == want {
            return (Outcome::Right, got);
        }
        let (still_to_go, at_first) = (1.0 - edit_similarity(&got, &want), 1.0 - edit_similarity(&now, &want));
        if still_to_go <= at_first / 2.0 {
            outcome = Outcome::Close;
        }
    }
    (outcome, got)
}

/// An engine in the state that `case` describes.
fn set_up(backend: &Arc<dyn PredictionBackend>, case: &Case) -> PointerEngine {
    // The confidence gate learns from one person's habits, so it says nothing about the model.
    let config = EngineConfig { enable_calibration_gate: false, ..EngineConfig::default() };
    let mut engine = PointerEngine::new(Arc::clone(backend), config);
    engine.set_goal(case.goal.as_deref());
    for (path, text) in &case.others {
        engine.did_open(path.clone(), language_of(path).into(), text, 1);
    }
    let language = language_of(&case.path).to_owned();
    engine.did_open(case.path.clone(), language, case.before.as_ref().unwrap_or(&case.now), 1);
    if case.before.is_some() {
        engine.did_change(&case.path, &case.now, 2);
    }
    engine.did_move_cursor(&case.path, case.cursor);
    engine
}

/// The cases of `context.txt`, with what each prompt lacks.
pub fn missing_context(format: PromptFormat) -> Result<Vec<(String, Vec<String>)>> {
    // `{140}` stands for that many lines of other code.
    let filler: Vec<String> = (0..140).map(|i| format!("const FILLER_{i}: u32 = {i};")).collect();
    let cases = parse_cases(&CONTEXT_CASES.replace("{140}", &filler.join("\n")))?;
    let backend: Arc<dyn PredictionBackend> = Arc::new(MockBackend::new("none", format, ""));
    let root = std::env::temp_dir().join(format!("pointer-context-{}-{format:?}", std::process::id()));
    let mut results = Vec::new();
    for case in cases {
        let project = root.join(&case.name);
        for (path, text) in &case.on_disk {
            let path = project.join(path);
            std::fs::create_dir_all(path.parent().context("a file needs a folder")?)?;
            std::fs::write(path, text)?;
        }
        let mut engine = set_up(&backend, &case);
        engine.index_workspace(&project);
        let asked = engine.workspace_mut().unresolved(&case.path, case.cursor);
        for (name, path, line) in case.declared.iter().filter(|(name, ..)| asked.iter().any(|a| a.name == *name)) {
            let lines = engine.workspace().lines_of(path).context("declared in an unknown file")?.to_vec();
            engine.workspace_mut().resolve(&case.path, name, path, &lines, *line);
        }
        let prepared = engine.prepare_prediction(&case.path, case.cursor, TriggerKind::Automatic);
        let prompt = prepared.context("no prompt")?.prompt;
        let held = prompt.prompt.replace("<|user_cursor|>", "") + prompt.suffix.as_deref().unwrap_or_default();
        let missing = case.needs.iter().filter(|need| !held.contains(need.as_str())).cloned().collect();
        results.push((case.name, missing));
    }
    let _ = std::fs::remove_dir_all(root);
    Ok(results)
}

pub fn format_context(format: PromptFormat, results: &[(String, Vec<String>)]) -> String {
    let complete = results.iter().filter(|(_, missing)| missing.is_empty()).count();
    let mut out = format!("{format:?}: {complete} of {} prompts hold what the edit depends on\n", results.len());
    for (name, missing) in results.iter().filter(|(_, missing)| !missing.is_empty()) {
        out.push_str(&format!("  {name} lacks: {}\n", missing.join(" / ")));
    }
    out
}

fn run_case(backend: &Arc<dyn PredictionBackend>, case: &Case) -> CaseResult {
    let mut engine = set_up(backend, case);
    let (outcome, got, latency_ms) = match engine.predict(&case.path, case.cursor, TriggerKind::Automatic) {
        Ok(prediction) => {
            let (outcome, got) = judge(case, &prediction.action);
            (outcome, got, prediction.latency_ms)
        }
        Err(error) => (Outcome::Failed, format!("{error:#}"), 0),
    };
    let got = if outcome == Outcome::Right { String::new() } else { got };
    CaseResult { name: case.name.clone(), outcome, latency_ms, got }
}

/// Run every case `repeat` times against `backend`.
pub fn run_bench(backend: &Arc<dyn PredictionBackend>, repeat: usize) -> Result<BenchReport> {
    run_cases(backend, &parse_cases(CASES)?, repeat)
}

/// Run the cases that depend on what the user said they are working on, without that and with it.
pub fn run_goals(backend: &Arc<dyn PredictionBackend>, repeat: usize) -> Result<[BenchReport; 2]> {
    let cases = parse_cases(GOAL_CASES)?;
    let untold: Vec<Case> = cases.iter().map(|case| Case { goal: None, ..case.clone() }).collect();
    let named = |mut report: BenchReport, what: &str| {
        report.backend = format!("{} {what}", report.backend);
        report
    };
    Ok([
        named(run_cases(backend, &untold, repeat)?, "without goal"),
        named(run_cases(backend, &cases, repeat)?, "with goal"),
    ])
}

fn run_cases(backend: &Arc<dyn PredictionBackend>, cases: &[Case], repeat: usize) -> Result<BenchReport> {
    let mut results = Vec::new();
    // Out of how many, and how many of them were right.
    let (mut edits, mut jumps, mut quiet) = ((0, 0), (0, 0), (0, 0));
    for case in cases.iter().cycle().take(cases.len() * repeat.max(1)) {
        let result = run_case(backend, case);
        let is_right = usize::from(result.outcome == Outcome::Right);
        let (total, right) = match case.want {
            Want::Text(_) => &mut edits,
            Want::Jump(..) => &mut jumps,
            Want::Quiet => &mut quiet,
        };
        *total += 1;
        *right += is_right;
        results.push(result);
    }
    let missed = |r: &&CaseResult| matches!(r.outcome, Outcome::Close | Outcome::Wrong);
    let shown = edits.1 + results.iter().filter(missed).count();
    let mut latencies: Vec<u64> =
        results.iter().filter(|r| r.outcome != Outcome::Failed).map(|r| r.latency_ms).collect();
    latencies.sort_unstable();
    let percentile = |p: usize| latencies.get(latencies.len() * p / 100).copied().unwrap_or(0);
    let share = |(whole, part): (usize, usize)| if whole == 0 { 0.0 } else { part as f32 / whole as f32 };
    Ok(BenchReport {
        backend: backend.name().to_owned(),
        right: share(edits),
        jumps: share(jumps),
        precision: share((shown, edits.1)),
        quiet: share(quiet),
        p50_latency_ms: percentile(50),
        p90_latency_ms: percentile(90),
        cases: results,
    })
}

/// What a model scores that never suggests anything. Any real score has to be read against this.
pub fn baseline() -> Result<BenchReport> {
    let silent: Arc<dyn PredictionBackend> =
        Arc::new(MockBackend::new("(says nothing)", PromptFormat::EditSpan, "<|marker_1|><|marker_1|>"));
    run_bench(&silent, 1)
}

pub fn format_bench(reports: &[BenchReport], show: bool) -> String {
    let mut out = format!(
        "{:<32} {:>7} {:>10} {:>7} {:>7} {:>8} {:>8} {:>7}\n",
        "backend", "right", "precision", "quiet", "jumps", "p50", "p90", "failed"
    );
    for report in reports {
        let failed = report.cases.iter().filter(|c| c.outcome == Outcome::Failed).count();
        out.push_str(&format!(
            "{:<32} {:>6.0}% {:>9.0}% {:>6.0}% {:>6.0}% {:>5} ms {:>5} ms {:>7}\n",
            report.backend,
            report.right * 100.0,
            report.precision * 100.0,
            report.quiet * 100.0,
            report.jumps * 100.0,
            report.p50_latency_ms,
            report.p90_latency_ms,
            failed
        ));
    }
    out.push_str(
        "\nright: exactly the wanted edit. precision: right among the edits shown.\n\
         quiet: nothing shown where nothing was wanted.\n\
         jumps: pointer finds these by itself, so they say little about the model.\n",
    );
    for report in reports {
        let mut by_outcome: BTreeMap<&str, Vec<&CaseResult>> = BTreeMap::new();
        for case in &report.cases {
            let heading = match case.outcome {
                Outcome::Right => continue,
                Outcome::Close => "close",
                Outcome::Wrong => "wrong",
                Outcome::Silent => "silent",
                Outcome::Failed => "failed",
            };
            by_outcome.entry(heading).or_default().push(case);
        }
        for (heading, cases) in by_outcome {
            let names: Vec<&str> = cases.iter().map(|c| c.name.as_str()).collect();
            out.push_str(&format!("\n{} {heading}: {}\n", report.backend, names.join(", ")));
            for case in cases.iter().filter(|c| (show || heading == "failed") && !c.got.is_empty()) {
                out.push_str(&format!("\n--- {}\n{}\n", case.name, case.got));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pointer_core::{BackendCompletion, CompiledPrompt};

    /// Knows what every case wants, and writes it the way a model is asked to.
    struct Oracle {
        cases: Vec<Case>,
        format: PromptFormat,
    }

    impl PredictionBackend for Oracle {
        fn name(&self) -> &str {
            "oracle"
        }

        fn prompt_format(&self) -> PromptFormat {
            self.format
        }

        fn complete(&self, prompt: &CompiledPrompt) -> Result<BackendCompletion> {
            let region = &prompt.prompt[prompt.prompt.rfind("<|marker_1|>").unwrap()..];
            let last_tag = &region[region.rfind("<|marker_").unwrap()..][..region.len() - region.rfind("<|marker_").unwrap()];
            let last_tag = &last_tag[..last_tag.find("|>").unwrap() + 2];
            // On a line of its own, or right in front of the code.
            let own_line = if self.format == PromptFormat::Zeta2_1 { "" } else { "\n" };
            let mut code = region.split("<[fim").next().unwrap().to_owned();
            for number in 1..100 {
                code = code.replace(&format!("<|marker_{number}|>{own_line}"), "").replace(&format!("<|marker_{number}|>"), "");
            }
            let case = self
                .cases
                .iter()
                .find(|case| {
                    let at: usize = case.now.split('\n').take(case.cursor.line).map(|l| l.chars().count() + 1).sum();
                    let mut marked: Vec<char> = case.now.chars().collect();
                    marked.splice(at + case.cursor.column..at + case.cursor.column, "<|user_cursor|>".chars());
                    marked.into_iter().collect::<String>().trim_end().starts_with(code.trim_end())
                })
                .expect("a case with this region");
            let reply = match &case.want {
                Want::Quiet => "<|marker_1|><|marker_1|>".to_owned(),
                Want::Jump(uri, line) => {
                    let place = format!("{uri}:{} ", line + 1);
                    match prompt.prompt.lines().find(|l| l.starts_with("<|jump_") && l.contains(&place)) {
                        Some(listed) => listed[..listed.find("|>").unwrap() + 2].to_owned(),
                        None => "<|marker_1|><|marker_1|>".to_owned(),
                    }
                }
                Want::Text(wanted) => format!("<|marker_1|>{own_line}{}\n{last_tag}", wanted[0].trim_end()),
            };
            Ok(BackendCompletion::new(reply, "oracle", 1))
        }
    }

    #[test]
    fn a_perfect_model_scores_full_marks() {
        for format in [PromptFormat::EditSpan, PromptFormat::Zeta2_1] {
            let mut cases = parse_cases(CASES).unwrap();
            assert!(cases.len() >= 30);
            cases.extend(parse_cases(GOAL_CASES).unwrap());
            let oracle: Arc<dyn PredictionBackend> = Arc::new(Oracle { cases, format });
            let mut reports = vec![run_bench(&oracle, 1).unwrap()];
            reports.extend(run_goals(&oracle, 1).unwrap());
            let missed: Vec<_> = reports.iter().flat_map(|report| &report.cases).filter(|c| c.outcome != Outcome::Right).collect();
            assert!(missed.is_empty(), "{format:?}: {missed:#?}");
        }
    }

    #[test]
    fn the_prompt_holds_what_a_good_suggestion_depends_on() {
        for format in [PromptFormat::EditSpan, PromptFormat::Zeta2_1] {
            let lacking: Vec<_> =
                missing_context(format).unwrap().into_iter().filter(|(_, missing)| !missing.is_empty()).collect();
            assert!(lacking.is_empty(), "{format:?}: {lacking:#?}");
        }
    }

    #[test]
    fn a_silent_model_gets_nothing_for_edits_and_stops_no_jumps() {
        let ways = [
            (PromptFormat::EditSpan, "<|marker_1|><|marker_1|>"),
            (PromptFormat::Zeta2_1, "<|marker_1|><|marker_1|>"),
            (PromptFormat::EditRegion, "<|keep|>"),
            (PromptFormat::StructuredJson, "{\"action\":\"keep\"}"),
            (PromptFormat::Fim, ""),
        ];
        for (format, reply) in ways {
            let silent: Arc<dyn PredictionBackend> = Arc::new(MockBackend::new("silent", format, reply));
            let report = run_bench(&silent, 1).unwrap();
            let scores = (report.right, report.precision, report.quiet, report.jumps);
            assert_eq!(scores, (0.0, 0.0, 1.0, 1.0), "{format:?}");
        }
    }

    #[test]
    fn silence_and_half_answers_are_told_apart() {
        let case = parse_case(
            "x",
            "a.rs",
            "--- now\nlet total = ‸\nend\n--- want\nlet total = compute(items, rates);\nend\n",
        )
        .unwrap();
        assert_eq!(case.cursor, Position::new(0, 12));
        let edit = |text: &str| PredictionAction::Edit {
            uri: "a.rs".into(),
            edits: vec![pointer_core::TextEdit::new(pointer_core::Range::empty_at(case.cursor), text)],
            next_jump: None,
        };
        assert_eq!(judge(&case, &edit("compute(items, rates);")).0, Outcome::Right);
        assert_eq!(judge(&case, &edit("compute(items);")).0, Outcome::Close);
        assert_eq!(judge(&case, &edit("0;")).0, Outcome::Wrong);
        assert_eq!(judge(&case, &PredictionAction::Keep).0, Outcome::Silent);
    }
}
