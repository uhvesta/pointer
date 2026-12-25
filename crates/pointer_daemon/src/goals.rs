//! What the user says they are working on, for each branch of each project.
//!
//! Goals are kept in `~/.config/pointer/goals.json`, not in the project, so that none ends up in a
//! commit. Nothing in a project can set one: only the user does, through their editor.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use pointer_core::Head;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Every prompt holds the goal, so it can't be a whole specification.
const MOST_CHARS: usize = 4_000;
const DAY: u64 = 24 * 60 * 60;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Goal {
    text: String,
    /// When the user last set it or said that it still holds, in seconds since 1970.
    set_at: u64,
}

/// By project, and then by branch, which is empty without git.
type Kept = BTreeMap<String, BTreeMap<String, Goal>>;

/// The goals of the open project.
pub struct Goals {
    store: Option<PathBuf>,
    project: String,
    branch: String,
    commit: Option<String>,
}

impl Goals {
    pub fn of(root: &Path, head: Head) -> Self {
        Self::kept_in(pointer_backends::user_folder().map(|folder| folder.join("goals.json")), root, head)
    }

    fn kept_in(store: Option<PathBuf>, root: &Path, head: Head) -> Self {
        let project = root.canonicalize().unwrap_or_else(|_| root.to_path_buf()).to_string_lossy().into_owned();
        Self { store, project, branch: head.branch.unwrap_or_default(), commit: head.commit }
    }

    /// Other windows may have changed it, so this reads the file each time.
    fn current(&self) -> Option<Goal> {
        self.kept().get(&self.project)?.get(&self.branch).cloned()
    }

    pub fn text(&self) -> Option<String> {
        self.current().map(|goal| goal.text)
    }

    /// Set the goal, or clear it with nothing but space.
    pub fn set(&self, text: &str) -> Result<()> {
        let text = text.trim();
        let length = text.chars().count();
        ensure!(length <= MOST_CHARS, "a goal can have {MOST_CHARS} characters, and this one has {length}");
        let goal = (!text.is_empty()).then(|| Goal { text: text.to_owned(), set_at: now() });
        self.keep(goal)
    }

    /// Git is at `head` now. A branch that was made from where the user is goes on with their work,
    /// and so with their goal. Any other has its own, or none.
    pub fn follow(&mut self, head: Head) -> Result<()> {
        // No branch means a rebase or the like, which ends where it began.
        let Some(branch) = head.branch else { return Ok(()) };
        if branch != self.branch {
            let goal = self.current();
            let is_known = self.kept().get(&self.project).is_some_and(|goals| goals.contains_key(&branch));
            let goes_on = head.commit == self.commit && !is_known;
            self.branch = branch;
            if goes_on && goal.is_some() {
                self.keep(goal)?;
            }
        }
        self.commit = head.commit;
        Ok(())
    }

    /// For the editor to show.
    pub fn describe(&self) -> Value {
        match self.current() {
            Some(Goal { text, set_at }) => json!({ "text": text, "days": now().saturating_sub(set_at) / DAY }),
            None => Value::Null,
        }
    }

    fn kept(&self) -> Kept {
        let read = |store: &PathBuf| serde_json::from_slice(&std::fs::read(store).ok()?).ok();
        self.store.as_ref().and_then(read).unwrap_or_default()
    }

    fn keep(&self, goal: Option<Goal>) -> Result<()> {
        let store = self.store.as_ref().context("no home directory to keep the goal in")?;
        let mut kept: Kept = match std::fs::read(store) {
            // Better to say so than to lose the goals of other projects.
            Ok(text) => serde_json::from_slice(&text).with_context(|| format!("can't read {}", store.display()))?,
            Err(_) => Kept::default(),
        };
        let goals = kept.entry(self.project.clone()).or_default();
        match goal {
            Some(goal) => goals.insert(self.branch.clone(), goal),
            None => goals.remove(&self.branch),
        };
        kept.retain(|_, goals| !goals.is_empty());
        if let Some(folder) = store.parent() {
            std::fs::create_dir_all(folder)?;
        }
        // Another window that reads it meanwhile must not find half of it.
        let draft = store.with_extension(format!("{}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        serde_json::to_writer_pretty(options.open(&draft)?, &kept)?;
        std::fs::rename(&draft, store).context("can't keep the goal")
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(branch: &str, commit: &str) -> Head {
        Head { branch: Some(branch.into()), commit: Some(commit.into()) }
    }

    #[test]
    fn a_goal_stays_with_its_project_and_branch() {
        let folder = std::env::temp_dir().join(format!("pointer-goals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let open = |root: &str, head| Goals::kept_in(Some(folder.join("goals.json")), Path::new(root), head);
        let mut goals = open("/todo", at("main", "1"));
        assert_eq!(goals.describe(), Value::Null);
        goals.set("  a todo server\nin Go ").unwrap();
        assert_eq!(goals.describe(), json!({ "text": "a todo server\nin Go", "days": 0 }));
        assert!(goals.set(&"x".repeat(MOST_CHARS + 1)).is_err());

        // It is there after a restart and in another window, and in no other project.
        assert_eq!(open("/todo", at("main", "1")).text(), goals.text());
        assert_eq!(open("/shop", at("main", "1")).text(), None);

        // A new branch goes on with it, whatever happens to it there.
        goals.follow(at("search", "1")).unwrap();
        assert_eq!(goals.text().as_deref(), Some("a todo server\nin Go"));
        goals.set("search in the todo server").unwrap();
        goals.follow(Head { branch: None, commit: Some("2".into()) }).unwrap();
        goals.follow(at("search", "3")).unwrap();
        assert_eq!(goals.text().as_deref(), Some("search in the todo server"));

        // One from elsewhere has nothing to do with it.
        goals.follow(at("colleague", "9")).unwrap();
        assert_eq!(goals.text(), None);
        goals.follow(at("main", "3")).unwrap();
        assert_eq!(goals.text().as_deref(), Some("a todo server\nin Go"));
        goals.set(" ").unwrap();
        assert_eq!(goals.text(), None);
        let _ = std::fs::remove_dir_all(folder);
    }
}
