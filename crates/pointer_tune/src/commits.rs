//! `pointer-tune bench --commits <repo>`: edits that people really made, taken from the history of
//! any git repository.
//!
//! The cases in `bench/cases.txt` were written for Pointer. These were not, so they say more, and
//! run on one's own project they say what to expect there. A commit doesn't tell in which order its
//! changes were typed. They are taken from top to bottom, file by file, but the imports of a file
//! come last: few people write those before the code that needs them.
//!
//! - **line**: a line that the commit adds is typed for two fifths. What is the rest?
//! - **next**: a change has just been made. Where and what is the next one in that file? Going to
//!   any place that the commit changes, in this file or another, counts as close.
//!
//! With `--goals` each case runs a second time with the commit's message as the goal that the user
//! set. People write that once they are done, so it says more than a goal would. What it gains is the
//! most that a goal can.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail, ensure};
use pointer_backends::MockBackend;
use pointer_core::{
    speculative::end_of_edits, words::is_import_line, EngineConfig, FeedbackOutcome, PointerEngine, Position, Prediction,
    PredictionAction, PredictionBackend, PromptFormat, TriggerKind,
};

use crate::bench::{Outcome, language_of};
use crate::dataset::edit_similarity;
use crate::eval::apply_text_edits;

const MOST_FILES: usize = 40;
const MOST_LINES: usize = 12;
const MOST_CASES_PER_COMMIT: usize = 12;
/// More changes than this in one file are a rewrite.
const MOST_HUNKS: usize = 30;
const LEAST_LINE_CHARS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Line,
    Next,
}

/// A change to consecutive lines, at `start` in the file as it was.
#[derive(Clone, Debug)]
struct Hunk {
    start: usize,
    old: usize,
    new: Vec<String>,
}

#[derive(Clone, Debug)]
struct Case {
    commit: String,
    message: Arc<str>,
    /// The project as it was before the commit.
    project: Arc<Checkout>,
    path: String,
    kind: Kind,
    /// Every state of every file up to now: `(path, text)`, oldest first.
    history: Vec<(String, String)>,
    cursor: Position,
    /// The states that a suggestion may lead to.
    wanted: Vec<String>,
    /// Lines of this file where changes are still to come, as they are counted now.
    places: Vec<usize>,
    /// The same for the files after this one.
    elsewhere: Vec<(String, usize)>,
}

/// The files of one commit, in a folder of their own.
#[derive(Debug)]
struct Checkout(PathBuf);

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git").arg("-C").arg(repo).args(args).stderr(Stdio::inherit()).output()?;
    ensure!(output.status.success(), "git {} failed", args.join(" "));
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn check_out(repo: &Path, commit: &str) -> Result<Checkout> {
    // Two at once may be of the same commit, and each one deletes its folder at the end.
    static CHECKOUTS: AtomicUsize = AtomicUsize::new(0);
    let number = CHECKOUTS.fetch_add(1, Ordering::Relaxed);
    let folder = std::env::temp_dir().join(format!("pointer-commits-{}-{number}", std::process::id()));
    std::fs::create_dir_all(&folder)?;
    let checkout = Checkout(folder);
    let mut archive = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["archive", "--format=tar", commit])
        .stdout(Stdio::piped())
        .spawn()?;
    let tar = archive.stdout.take().context("no output from git archive")?;
    let status = Command::new("tar").arg("-xf").arg("-").arg("-C").arg(&checkout.0).stdin(tar).status()?;
    ensure!(archive.wait()?.success() && status.success(), "could not read {commit}");
    Ok(checkout)
}

/// The changes to existing source files, from `git diff -U0`.
fn parse_diff(diff: &str) -> Vec<(String, Vec<Hunk>)> {
    let mut files: Vec<(String, Vec<Hunk>)> = Vec::new();
    let mut is_known = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            is_known = false;
        } else if let Some(path) = line.strip_prefix("+++ b/").filter(|_| is_known) {
            files.push((path.to_owned(), Vec::new()));
        } else if line.starts_with("--- a/") {
            is_known = true;
        } else if let Some(at) = line.strip_prefix("@@ -").filter(|_| is_known) {
            let old = at.split(' ').next().unwrap_or_default();
            let (start, count) = old.split_once(',').unwrap_or((old, "1"));
            let (start, count): (usize, usize) = (start.parse().unwrap_or(0), count.parse().unwrap_or(0));
            // Git names the line above when nothing is taken away.
            let hunk = Hunk { start: if count == 0 { start } else { start.saturating_sub(1) }, old: count, new: Vec::new() };
            if let Some((_, hunks)) = files.last_mut() {
                hunks.push(hunk);
            }
        } else if let Some(text) = line.strip_prefix('+').filter(|_| is_known)
            && let Some(hunk) = files.last_mut().and_then(|(_, hunks)| hunks.last_mut())
        {
            hunk.new.push(text.to_owned());
        }
    }
    files.retain(|(path, hunks)| (1..=MOST_HUNKS).contains(&hunks.len()) && !["plaintext", "markdown", "json"].contains(&language_of(path)));
    files
}

/// Put changes to imports behind all others.
fn in_likely_order(text: &[String], hunks: &mut [Hunk]) {
    hunks.sort_by_key(|hunk| {
        let old = text.iter().skip(hunk.start).take(hunk.old);
        old.chain(&hunk.new).all(|line| line.trim().is_empty() || is_import_line(line))
    });
}

/// `text` with the first `count` hunks made.
fn after(text: &[String], hunks: &[Hunk], count: usize) -> Vec<String> {
    let mut lines = text.to_vec();
    let mut made: Vec<&Hunk> = hunks[..count].iter().collect();
    made.sort_by_key(|hunk| hunk.start);
    for hunk in made.into_iter().rev() {
        let end = (hunk.start + hunk.old).min(lines.len());
        lines.splice(hunk.start.min(end)..end, hunk.new.iter().cloned());
    }
    lines
}

/// Where `hunk` starts once `made` have been made.
fn start_after(made: &[Hunk], hunk: &Hunk) -> usize {
    let above = made.iter().filter(|other| other.start < hunk.start);
    let shift: isize = above.map(|other| other.new.len() as isize - other.old as isize).sum();
    hunk.start.saturating_add_signed(shift)
}

fn join(lines: &[String]) -> String {
    lines.join("\n") + "\n"
}

/// What the commit is for, without the lines at the end that name people and issues.
fn message_of(text: &str) -> String {
    const MOST_CHARS: usize = 600;
    let is_trailer = |line: &&str| {
        line.split_once(": ").is_some_and(|(name, _)| name.contains('-') && !name.contains(' ')) || line.starts_with("---")
    };
    let lines: Vec<&str> = text.lines().filter(|line| !is_trailer(line)).collect();
    lines.join("\n").trim().chars().take(MOST_CHARS).collect()
}

fn cases_of(repo: &Path, commit: &str) -> Result<Vec<Case>> {
    let parent = format!("{commit}^");
    let files = parse_diff(&git(repo, &["diff", "-U0", "--no-color", "--no-renames", "--no-ext-diff", &parent, commit])?);
    if files.is_empty() || files.len() > MOST_FILES {
        return Ok(Vec::new());
    }
    let project = Arc::new(check_out(repo, &parent)?);
    let message: Arc<str> = message_of(&git(repo, &["log", "-1", "--format=%B", commit])?).into();
    let mut cases = Vec::new();
    let mut history: Vec<(String, String)> = Vec::new();
    for (at, (path, hunks)) in files.iter().enumerate() {
        let others = files[at + 1..].iter().flat_map(|(path, hunks)| hunks.iter().map(|h| (path.clone(), h.start)));
        let elsewhere: Vec<(String, usize)> = others.collect();
        let Ok(text) = std::fs::read_to_string(project.0.join(path)) else { continue };
        let text: Vec<String> = text.lines().map(str::to_owned).collect();
        history.push((path.clone(), join(&text)));
        let mut hunks = hunks.clone();
        in_likely_order(&text, &mut hunks);
        let hunks = &hunks[..];
        for (k, hunk) in hunks.iter().enumerate() {
            let now = after(&text, hunks, k);
            let start = start_after(&hunks[..k], hunk);
            let case = |kind, lines: &[String], cursor, wanted, places| Case {
                commit: commit[..commit.len().min(10)].to_owned(),
                message: Arc::clone(&message),
                project: Arc::clone(&project),
                path: path.clone(),
                kind,
                history: history.iter().cloned().chain([(path.clone(), join(lines))]).collect(),
                cursor,
                wanted,
                places,
                elsewhere: elsewhere.clone(),
            };
            let is_small = hunk.old.max(hunk.new.len()) <= MOST_LINES;
            let is_code = |line: &String| {
                let code = line.trim();
                code.len() >= LEAST_LINE_CHARS && !["//", "#", "*", "/*", "--"].iter().any(|c| code.starts_with(c))
            };
            if is_small && hunk.old == 0 && let Some(j) = hunk.new.iter().position(is_code) {
                let line: Vec<char> = hunk.new[j].chars().collect();
                let indent = line.iter().take_while(|c| c.is_whitespace()).count();
                let cut = indent + (line.len() - indent) * 2 / 5;
                let mut lines = now.clone();
                let typed = hunk.new[..j].iter().cloned().chain([line[..cut].iter().collect()]);
                lines.splice(start..start, typed);
                // This line, or this one and some of those that follow.
                let wanted = (j + 1..=hunk.new.len()).map(|n| {
                    let mut lines = now.clone();
                    lines.splice(start..start, hunk.new[..n].iter().cloned());
                    join(&lines)
                });
                cases.push(case(Kind::Line, &lines, Position::new(start + j, cut), wanted.collect(), Vec::new()));
            }
            if is_small && k > 0 {
                let last = &hunks[k - 1];
                let last_start = start_after(&hunks[..k - 1], last);
                let at = (last_start + last.new.len().max(1) - 1).min(now.len().saturating_sub(1));
                let cursor = Position::new(at, now.get(at).map_or(0, |line| line.chars().count()));
                let wanted = (k + 1..=hunks.len().min(k + 6)).map(|n| join(&after(&text, hunks, n))).collect();
                let places = hunks[k..].iter().map(|h| start_after(&hunks[..k], h)).collect();
                cases.push(case(Kind::Next, &now, cursor, wanted, places));
            }
            history.push((path.clone(), join(&after(&text, hunks, k + 1))));
        }
    }
    // A few from all over a large commit.
    let step = cases.len().div_ceil(MOST_CASES_PER_COMMIT).max(1);
    Ok(cases.into_iter().step_by(step).collect())
}

/// Up to `limit` cases from the latest commits of `repo`.
fn collect(repo: &Path, limit: usize) -> Result<Vec<Case>> {
    let commits = git(repo, &["rev-list", "--no-merges", "--min-parents=1", "-n", "400", "HEAD"])?;
    let mut cases = Vec::new();
    for commit in commits.lines() {
        cases.extend(cases_of(repo, commit)?);
        if cases.len() >= limit {
            cases.truncate(limit);
            return Ok(cases);
        }
    }
    if cases.is_empty() {
        bail!("no edits to source files in the history of {}", repo.display());
    }
    Ok(cases)
}

fn set_up(backend: &Arc<dyn PredictionBackend>, case: &Case) -> PointerEngine {
    let config = EngineConfig { enable_calibration_gate: false, ..EngineConfig::default() };
    let mut engine = PointerEngine::new(Arc::clone(backend), config);
    engine.index_workspace(&case.project.0);
    let mut open = BTreeSet::new();
    for (version, (path, text)) in case.history.iter().enumerate() {
        if open.insert(path) {
            engine.did_open(path.clone(), language_of(path).into(), text, version as u64 + 1);
        } else {
            engine.did_change(path, text, version as u64 + 1);
        }
    }
    engine.did_move_cursor(&case.path, case.cursor);
    engine
}

/// Whether the commit still has a change to make around there.
fn is_due(case: &Case, uri: &str, line: usize) -> bool {
    (uri == case.path && case.places.iter().any(|place| place.abs_diff(line) <= 2))
        || case.elsewhere.iter().any(|(path, place)| path == uri && place.abs_diff(line) <= 2)
}

/// How `action` does, for someone who has `text` in front of them.
fn judge(case: &Case, text: &str, action: &PredictionAction) -> (Outcome, String) {
    let now = &case.history[case.history.len() - 1].1;
    match action {
        PredictionAction::Keep => (Outcome::Silent, String::new()),
        PredictionAction::Jump { target } => {
            let line = target.position.line;
            let outcome = if is_due(case, &target.uri, line) { Outcome::Close } else { Outcome::Wrong };
            let reason = target.reason.as_deref().unwrap_or_default();
            (outcome, format!("jump to {}:{} ({reason})", target.uri, line + 1))
        }
        PredictionAction::Edit { edits, .. } => {
            let got = apply_text_edits(text, edits);
            let shown = edits.iter().map(|e| format!("{}: {}", e.range.start.line + 1, e.new_text)).collect::<Vec<_>>();
            let clean = |text: &str| text.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
            if case.wanted.iter().any(|wanted| clean(wanted) == clean(&got)) {
                return (Outcome::Right, String::new());
            }
            let is_near = |wanted: &String| {
                1.0 - edit_similarity(&changed(now, &got, wanted).0, &changed(now, &got, wanted).1) <= 0.25
            };
            let outcome = if case.wanted.iter().any(is_near) { Outcome::Close } else { Outcome::Wrong };
            (outcome, shown.join("\n"))
        }
    }
}

/// Go on accepting for as long as pointer has more of the same answer. Whether the text is right after
/// one of those steps.
fn is_right_later(engine: &mut PointerEngine, case: &Case, first: Prediction) -> bool {
    let mut text = case.history[case.history.len() - 1].1.clone();
    let mut version = case.history.len() as u64;
    let mut shown = first;
    while shown.has_more {
        let PredictionAction::Edit { edits, .. } = &shown.action else { return false };
        let Some(cursor) = end_of_edits(edits) else { return false };
        text = apply_text_edits(&text, edits);
        version += 1;
        engine.did_change(&case.path, &text, version);
        engine.record_feedback(&shown.id, FeedbackOutcome::Accepted);
        match engine.predict(&case.path, cursor, TriggerKind::AfterAccept) {
            Ok(next) if next.from_cache => shown = next,
            _ => return false,
        }
        if judge(case, &text, &shown.action).0 == Outcome::Right {
            return true;
        }
    }
    false
}

/// The parts of `got` and `wanted` that differ from each other or from `now`.
fn changed(now: &str, got: &str, wanted: &str) -> (String, String) {
    let texts = [now, got, wanted].map(|text| text.lines().collect::<Vec<_>>());
    let shortest = texts.iter().map(Vec::len).min().unwrap_or(0);
    let same = |at: &dyn Fn(&Vec<&str>, usize) -> String, i: usize| {
        at(&texts[0], i) == at(&texts[1], i) && at(&texts[0], i) == at(&texts[2], i)
    };
    let top = (0..shortest).take_while(|&i| same(&|text, i| text[i].to_owned(), i)).count();
    let below = (0..shortest - top).take_while(|&i| same(&|text, i| text[text.len() - 1 - i].to_owned(), i)).count();
    let cut = |text: &Vec<&str>| text[top..text.len() - below].join("\n");
    (cut(&texts[1]), cut(&texts[2]))
}

/// Ask `backend` for each case, and count how it does.
pub fn run_commits(
    backend: &Arc<dyn PredictionBackend>,
    repo: &Path,
    limit: usize,
    show: bool,
    with_goals: bool,
) -> Result<String> {
    let cases = collect(repo, limit)?;
    let mut out = format!("{} edits from the history of {}\n", cases.len(), repo.display());
    if !with_goals {
        return Ok(out + &run_cases(backend, &cases, show, false));
    }
    for (heading, with_goal) in [("without a goal", false), ("with the commit's message as the goal", true)] {
        out.push_str(&format!("\n{heading}\n{}", run_cases(backend, &cases, show, with_goal)));
    }
    Ok(out)
}

fn run_cases(backend: &Arc<dyn PredictionBackend>, cases: &[Case], show: bool, with_goal: bool) -> String {
    let mut out = String::new();
    let mut details = String::new();
    let mut waits = Vec::new();
    for (kind, name) in [(Kind::Line, "rest of a line"), (Kind::Next, "next change")] {
        let mut counts = [0_usize; 5];
        let mut later = 0;
        let of_kind: Vec<&Case> = cases.iter().filter(|case| case.kind == kind).collect();
        for case in &of_kind {
            let mut engine = set_up(backend, case);
            engine.set_goal(with_goal.then_some(&*case.message));
            let (outcome, got) = match engine.predict(&case.path, case.cursor, TriggerKind::Automatic) {
                Ok(prediction) => {
                    waits.push(prediction.latency_ms);
                    let judged = judge(case, &case.history[case.history.len() - 1].1, &prediction.action);
                    // An answer in several steps is as good as the same one at once.
                    if judged.0 != Outcome::Right && is_right_later(&mut engine, case, prediction) {
                        later += 1;
                        (Outcome::Right, String::new())
                    } else {
                        judged
                    }
                }
                Err(error) => (Outcome::Failed, format!("{error:#}")),
            };
            counts[outcome as usize] += 1;
            if show && !got.is_empty() {
                details.push_str(&format!("\n--- {} {}:{} {outcome:?}\n{got}\n", case.commit, case.path, case.cursor.line + 1));
            }
        }
        let [right, close, wrong, silent, failed] = counts;
        let share = |part: usize| part as f32 * 100.0 / of_kind.len().max(1) as f32;
        out.push_str(&format!(
            "{name:<15} {:>3}: {:>3.0}% exactly right, {:>3.0}% close, {:>3.0}% wrong, {:>3.0}% nothing",
            of_kind.len(), share(right), share(close), share(wrong), share(silent)
        ));
        if later > 0 {
            out.push_str(&format!(" ({later} of the right ones after more than one Tab)"));
        }
        out.push_str(&if failed > 0 { format!(", {failed} failed\n") } else { "\n".to_owned() });
    }
    waits.sort_unstable();
    out.push_str(&format!("median wait {} ms\n", waits.get(waits.len() / 2).copied().unwrap_or(0)));
    out + &details
}

/// Without a model: does the prompt hold the names that the rest of the line needs? Names that are
/// new to the project are left out, because no prompt could hold them.
pub fn missing_names(repo: &Path, limit: usize, show: bool) -> Result<String> {
    let backend: Arc<dyn PredictionBackend> = Arc::new(MockBackend::new("none", PromptFormat::EditSpan, ""));
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let (mut needed, mut held, mut complete, mut lines) = (0, 0, 0, 0);
    let mut details = String::new();
    let cases = collect(repo, limit)?;
    for case in cases.iter().filter(|case| case.kind == Kind::Line) {
        let engine = set_up(&backend, case);
        let Some(line) = case.wanted[0].lines().nth(case.cursor.line) else { continue };
        let chars: Vec<char> = line.chars().collect();
        let from = (0..=case.cursor.column).rev().take_while(|&i| i == case.cursor.column || is_word(chars[i])).last();
        let rest: String = chars[from.unwrap_or(case.cursor.column)..].iter().collect();
        let names: BTreeSet<&str> = rest
            .split(|c| !is_word(c))
            .filter(|name| name.len() >= 3 && !name.starts_with(|c: char| c.is_ascii_digit()))
            .filter(|name| engine.workspace().is_known_name(name))
            .collect();
        let Some(prepared) = engine.prepare_prediction(&case.path, case.cursor, TriggerKind::Automatic) else { continue };
        let words: BTreeSet<&str> = prepared.prompt.prompt.split(|c| !is_word(c)).collect();
        let lacking: Vec<&str> = names.iter().filter(|name| !words.contains(*name)).copied().collect();
        lines += 1;
        needed += names.len();
        held += names.len() - lacking.len();
        complete += usize::from(lacking.is_empty());
        if show && !lacking.is_empty() {
            details.push_str(&format!("{} {}:{} lacks {}: {}\n", case.commit, case.path, case.cursor.line + 1, lacking.join(", "), line.trim()));
        }
    }
    // For the next change: can the model get to where it is?
    let (mut nexts, mut here, mut listed, mut outlined, mut far_chars) = (0, 0, 0, 0, 0);
    for case in cases.iter().filter(|case| case.kind == Kind::Next) {
        let engine = set_up(&backend, case);
        let Some(ctx) = engine.build_context(&case.path, case.cursor, TriggerKind::Automatic) else { continue };
        let is_here = case.places.iter().any(|place| (ctx.editable_start_line..ctx.editable_end_line).contains(place));
        let is_listed = ctx.jump_candidates.iter().any(|c| is_due(case, &c.target.uri, c.target.position.line));
        nexts += 1;
        let mut far: Vec<&(usize, String)> = ctx.far_lines.outline.iter().chain(&ctx.far_lines.mentions).collect();
        far.sort();
        let is_in_reach = |place: usize| {
            let above = far.iter().rev().find(|(line, _)| *line <= place);
            let below = far.iter().find(|(line, _)| *line > place);
            above.into_iter().chain(below).any(|(line, _)| {
                let there = engine.build_context(&case.path, Position::new(*line, 0), TriggerKind::Automatic);
                there.is_some_and(|there| (there.editable_start_line..there.editable_end_line).contains(&place))
            })
        };
        let is_outlined = !is_here && !is_listed && case.places.iter().any(|place| is_in_reach(*place));
        outlined += usize::from(is_outlined);
        far_chars += far.iter().map(|(_, text)| text.len() + 14).sum::<usize>();
        if show && !is_here && !is_listed && !is_outlined {
            let lines: Vec<String> = case.places.iter().map(|place| (place + 1).to_string()).collect();
            details.push_str(&format!("{} {}:{} hides what is next, at {}\n", case.commit, case.path, case.cursor.line + 1, lines.join(", ")));
        }
        here += usize::from(is_here);
        listed += usize::from(is_listed && !is_here);
    }
    let share = |part: usize, whole: usize| part as f32 * 100.0 / whole.max(1) as f32;
    Ok(format!(
        "{complete} of {lines} prompts ({:.0}%) hold every known name that the rest of the line needs, {held} of {needed} names ({:.0}%)\n\
         {nexts} next changes: {here} where the model can edit, {listed} more on its list of other places, {outlined} more near a line of the file's outline (of {} characters on average)\n{details}",
        share(complete, lines),
        share(held, needed),
        far_chars / nexts.max(1)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: &str = "fn alpha() {\n    one();\n}\n\nfn beta() {\n    two();\n}\n";
    const AFTER: &str = "fn alpha() {\n    one();\n    report_total(all_items);\n}\n\nfn beta() {\n    two(1);\n}\n";

    fn repo(name: &str) -> Checkout {
        let folder = std::env::temp_dir().join(format!("pointer-repo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("src")).unwrap();
        let git = |args: &[&str]| {
            let who = ["-c", "user.name=a", "-c", "user.email=a@example.invalid", "-c", "core.autocrlf=false"];
            let status = Command::new("git").arg("-C").arg(&folder).args(who).args(args).status().unwrap();
            assert!(status.success());
        };
        git(&["init", "-q"]);
        for text in [BEFORE, AFTER] {
            std::fs::write(folder.join("src/a.rs"), text).unwrap();
            std::fs::write(folder.join("src/lib.rs"), "pub fn report_total(all_items: u8) {}\n").unwrap();
            git(&["add", "-A"]);
            git(&["commit", "-qm", "x"]);
        }
        Checkout(folder)
    }

    #[test]
    fn a_commit_becomes_lines_to_finish_and_changes_to_follow() {
        let repo = repo("cases");
        let cases = collect(&repo.0, 10).unwrap();
        let [line, next] = &cases[..] else { panic!("{cases:#?}") };
        assert_eq!((line.kind, line.cursor), (Kind::Line, Position::new(2, 13)));
        assert!(line.history.last().unwrap().1.contains("\n    report_to\n}"), "{line:#?}");
        assert_eq!((next.kind, next.cursor.line, &next.places[..]), (Kind::Next, 2, &[6][..]));
        assert_eq!(next.wanted, [AFTER]);

        let edit = |line, from, to, text: &str| PredictionAction::Edit {
            uri: "src/a.rs".into(),
            edits: vec![pointer_core::TextEdit::new(
                pointer_core::Range::new(Position::new(line, from), Position::new(line, to)),
                text,
            )],
            next_jump: None,
        };
        assert_eq!(judge(line, &line.history.last().unwrap().1, &edit(2, 13, 13, "tal(all_items);")).0, Outcome::Right);
        assert_eq!(judge(line, &line.history.last().unwrap().1, &edit(2, 13, 13, "tal(all_item);")).0, Outcome::Close);
        assert_eq!(judge(line, &line.history.last().unwrap().1, &edit(2, 13, 13, "ast();")).0, Outcome::Wrong);
        assert_eq!(judge(next, &next.history.last().unwrap().1, &edit(6, 8, 8, "1")).0, Outcome::Right);
        assert_eq!(judge(next, &next.history.last().unwrap().1, &PredictionAction::Keep).0, Outcome::Silent);
    }

    #[test]
    fn an_answer_in_several_steps_counts_as_the_whole() {
        let repo = repo("steps");
        // Those three lines are what the commit wrote, and more than one statement.
        let (before, after) = ("fn a() {\n}\n", "fn a() {\n    let total_of_all = one();\n    print_it(total_of_all);\n    leave_now();\n}\n");
        let case = Case {
            history: vec![("src/a.rs".into(), before.replace("{\n", "{\n    let total_\n"))],
            cursor: Position::new(1, 14),
            wanted: vec![after.to_owned()],
            ..collect(&repo.0, 10).unwrap().remove(0)
        };
        let reply = "<|marker_2|>\n    let total_of_all = one();\n    print_it(total_of_all);\n    leave_now();\n<|marker_3|>";
        let backend: Arc<dyn PredictionBackend> = Arc::new(MockBackend::new("steps", PromptFormat::EditSpan, reply));
        let report = run_cases(&backend, &[case], true, false);
        assert!(report.contains("100% exactly right") && report.contains("(1 of the right ones after"), "{report}");
    }

    #[test]
    fn a_goal_from_a_commit_names_no_one() {
        let message = "Take a list: fix #12\n\nIt took one.\n\nSigned-off-by: Ann <a@example.invalid>\nCo-authored-by: Bo\n";
        assert_eq!(message_of(message), "Take a list: fix #12\n\nIt took one.");
    }

    #[test]
    fn the_prompt_is_checked_for_the_names_of_the_line() {
        let repo = repo("names");
        let found = missing_names(&repo.0, 10, true).unwrap();
        assert!(found.starts_with("1 of 1 prompts (100%)"), "{found}");
        let silent: Arc<dyn PredictionBackend> =
            Arc::new(MockBackend::new("silent", PromptFormat::EditSpan, "<|marker_1|><|marker_1|>"));
        assert!(run_commits(&silent, &repo.0, 10, true, false).unwrap().contains("rest of a line    1:   0% exactly right"));
        let both = run_commits(&silent, &repo.0, 10, false, true).unwrap();
        assert!(both.contains("without a goal") && both.contains("as the goal"), "{both}");
    }
}
