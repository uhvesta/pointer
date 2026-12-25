//! The files of the open project: which there are, what changed on disk, and what git says.
//!
//! Reading them can take a second in a large project, so none of this needs the engine. Someone
//! else calls `changes`, and hands the result to `WorkspaceContext::apply_changes`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use crate::manifest::is_manifest;
use crate::context::truncate_at_line_boundary;

/// Files whose text should not leave the computer. The editors have the same list as a setting.
pub const SECRET_FILES: [&str; 9] =
    [".env*", "*.env", "*.pem", "*.key", "*.p12", "*.pfx", "id_rsa*", "id_ed25519*", "credentials*"];

const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_FILES: usize = 2_000;
const MAX_DIFF_CHARS: usize = 1_500;

const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    "venv",
    "__pycache__",
    "vendor",
    "upstream",
];

const SOURCE_EXTS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "c", "h", "cc", "cpp", "hpp",
    "java", "kt", "swift", "rb", "lua", "zig", "cs", "php",
];

/// A file that is new or different, or `None` for one that is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub uri: String,
    pub text: Option<String>,
}

/// What git knows about the work in progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitState {
    /// The branch, unless it is one that everybody works on and so says nothing.
    pub branch: Option<String>,
    /// Uncommitted changes, those in the latest files first.
    pub diff: Option<String>,
    pub head: Head,
}

/// Where the project's git is at. Nothing without git, and no branch in the middle of a rebase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Head {
    pub branch: Option<String>,
    pub commit: Option<String>,
}

impl Head {
    pub fn of(root: &Path) -> Self {
        let read = |args: &[&str]| git(root, args).map(|out| out.trim().to_owned()).filter(|out| !out.is_empty());
        Self {
            branch: read(&["symbolic-ref", "--short", "-q", "HEAD"]),
            commit: read(&["rev-parse", "-q", "--verify", "HEAD"]),
        }
    }
}

pub struct ProjectFiles {
    root: PathBuf,
    ignored: Vec<String>,
    seen: HashMap<String, (SystemTime, u64)>,
}

impl ProjectFiles {
    /// `ignored` holds patterns for the names of files to leave alone.
    pub fn new(root: &Path, ignored: Vec<String>) -> Self {
        Self { root: root.to_path_buf(), ignored, seen: HashMap::new() }
    }

    /// What is different from the last time, which is everything at first.
    pub fn changes(&mut self) -> Vec<FileChange> {
        let mut files: Vec<(String, SystemTime, u64)> = self
            .names()
            .into_iter()
            .filter(|name| (is_source_file(name) || is_manifest(name)) && !is_ignored(name, &self.ignored))
            .filter_map(|name| {
                let meta = std::fs::metadata(self.root.join(&name)).ok()?;
                let is_small = meta.is_file() && meta.len() <= MAX_FILE_BYTES;
                is_small.then(|| (name, meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len()))
            })
            .collect();
        if files.len() > MAX_FILES {
            // What was worked on last is the likeliest to matter.
            files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            files.truncate(MAX_FILES);
        }
        files.sort();

        let there: HashSet<&String> = files.iter().map(|(name, ..)| name).collect();
        let mut gone: Vec<String> = self.seen.keys().filter(|name| !there.contains(name)).cloned().collect();
        gone.sort();
        let mut changes = Vec::new();
        for uri in gone {
            self.seen.remove(&uri);
            changes.push(FileChange { uri, text: None });
        }
        for (uri, modified, size) in files {
            if self.seen.get(&uri) == Some(&(modified, size)) {
                continue;
            }
            // Text in another encoding is not worth guessing at.
            let text = std::fs::read_to_string(self.root.join(&uri)).ok();
            let is_known = self.seen.insert(uri.clone(), (modified, size)).is_some();
            if text.is_some() || is_known {
                changes.push(FileChange { uri, text });
            }
        }
        changes
    }

    /// Relative to the root, with forward slashes. Git leaves out what the project ignores.
    fn names(&self) -> Vec<String> {
        let listed = git(&self.root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"]);
        let names: Vec<String> = listed
            .unwrap_or_default()
            .split('\0')
            .filter(|name| !name.is_empty() && !name.split('/').rev().skip(1).any(is_skipped_folder))
            .map(str::to_owned)
            .collect();
        if names.is_empty() { self.walk() } else { names }
    }

    fn walk(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut folders = vec![self.root.clone()];
        while let Some(folder) = folders.pop() {
            if names.len() >= 10 * MAX_FILES {
                break;
            }
            for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_dir() {
                    if !is_skipped_folder(&entry.file_name().to_string_lossy()) {
                        folders.push(entry.path());
                    }
                } else if let Ok(name) = entry.path().strip_prefix(&self.root) {
                    names.push(name.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        names
    }

    pub fn git_state(&self) -> GitState {
        let head = Head::of(&self.root);
        let is_telling = |name: &String| {
            !["main", "master", "trunk", "develop", "development", "dev"].contains(&name.as_str())
        };
        let mut args: Vec<String> =
            ["diff", "HEAD", "--unified=2", "--no-color", "--no-ext-diff", "--no-textconv", "--relative", "--", "."]
                .map(str::to_owned)
                .into();
        args.extend(self.ignored.iter().map(|pattern| format!(":(exclude,icase,glob)**/{pattern}")));
        let diff = git(&self.root, &args.iter().map(String::as_str).collect::<Vec<_>>());
        GitState {
            branch: head.branch.clone().filter(is_telling),
            diff: diff.and_then(|diff| self.latest_first(&diff)),
            head,
        }
    }

    /// Only the start of a long diff fits into a prompt, so start with what was changed last.
    fn latest_first(&self, diff: &str) -> Option<String> {
        let mut files: Vec<(Option<SystemTime>, String)> = Vec::new();
        for line in diff.lines() {
            if let Some(names) = line.strip_prefix("diff --git ") {
                let name = names.split_once(" b/").map_or("", |(_, name)| name);
                let modified = std::fs::metadata(self.root.join(name)).and_then(|meta| meta.modified()).ok();
                files.push((modified, String::new()));
            }
            if let Some((_, text)) = files.last_mut() {
                text.push_str(line);
                text.push('\n');
            }
        }
        files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        let text: String = files.into_iter().map(|(_, text)| text).collect();
        let text = truncate_at_line_boundary(text.trim(), MAX_DIFF_CHARS);
        (!text.is_empty()).then_some(text)
    }
}

/// One file as it is on disk, if it is one that the index holds.
pub(crate) fn read_source(root: &Path, uri: &str) -> Option<String> {
    let path = root.join(uri);
    let is_small = std::fs::metadata(&path).is_ok_and(|meta| meta.len() <= MAX_FILE_BYTES);
    (is_small && is_source_file(uri)).then(|| std::fs::read_to_string(path).ok())?
}

/// What the project says to the people and programs that work on it, as `(name, text)`.
pub fn read_notes(root: &Path, ignored: &[String], most_chars: usize) -> Vec<(String, String)> {
    const NOTES: [&str; 5] = ["AGENTS.md", "CLAUDE.md", "CONTRIBUTING.md", "README.md", "README"];
    let mut left = most_chars;
    let mut found = Vec::new();
    for name in NOTES {
        let path = root.join(name);
        let is_small = std::fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_FILE_BYTES);
        if left == 0 || !is_small || is_ignored(name, ignored) || git(root, &["check-ignore", "--", name]).is_some() {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        // One long file must not crowd out the others.
        let text = truncate_at_line_boundary(text.trim(), left.min(most_chars / 2));
        left -= text.len();
        if !text.is_empty() {
            found.push((name.to_owned(), text));
        }
    }
    found
}

/// Read a file that the language server pointed to, which can be part of a library. The answer also
/// holds a name for it that says nothing about this computer. `None` for a file of the project that
/// the index leaves out, for one that is too large, and for a language's own library, which every
/// model knows.
pub fn read_declaring_file(root: Option<&Path>, path: &Path, ignored: &[String]) -> Option<(String, String)> {
    const LARGEST: u64 = 2 * 1024 * 1024;
    const LIBRARIES: [&str; 6] = ["node_modules/", "site-packages/", "registry/src/", "pkg/mod/", "checkouts/", "gems/"];
    const WELL_KNOWN: [&str; 7] =
        ["typescript/lib/lib.", "/rustlib/src/", "typeshed/stdlib/", "/lib/python3", "/go/src/", "@types/node/", "/usr/include/"];
    let full = path.to_string_lossy().replace('\\', "/");
    let library = LIBRARIES.iter().find_map(|folder| Some(full.rfind(folder)? + folder.len()));
    let is_well_known = WELL_KNOWN.iter().any(|part| full.contains(part)) && !full.contains("site-packages/");
    let is_left_out = library.is_none() && root.is_some_and(|root| path.starts_with(root));
    if is_well_known || is_left_out || is_ignored(&full, ignored) {
        return None;
    }
    let name = match library {
        Some(start) => full[start..].to_owned(),
        None => full.rsplit('/').next().unwrap_or(&full).to_owned(),
    };
    let is_small = std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() <= LARGEST);
    is_small.then(|| Some((name, std::fs::read_to_string(path).ok()?)))?
}

/// This runs in whatever project is open, so follow none of its settings that run programs.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotepath=false", "-C"])
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Whether pointer may offer to create `path` in the project at `root`. Not in folders that it never
/// reads, nor where git ignores what is there, which something else generates.
pub(crate) fn may_create(root: &Path, path: &str, ignored: &[String]) -> bool {
    let is_outside = Path::new(path).is_absolute() || path.split('/').any(|part| part == "..");
    let is_skipped = path.split('/').rev().skip(1).any(is_skipped_folder);
    !is_outside && !is_skipped && !is_ignored(path, ignored) && git(root, &["check-ignore", "--", path]).is_none()
}

fn is_skipped_folder(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name)
}

pub(crate) fn is_source_file(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| SOURCE_EXTS.contains(&extension.to_ascii_lowercase().as_str()))
}

/// Whether the name of the file at `path` fits one of `patterns`, in which `*` stands for anything.
pub fn is_ignored(path: &str, patterns: &[String]) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    patterns.iter().any(|pattern| fits(&name, &pattern.to_lowercase()))
}

fn fits(name: &str, pattern: &str) -> bool {
    let Some((start, rest)) = pattern.split_once('*') else { return name == pattern };
    let Some(name) = name.strip_prefix(start) else { return false };
    (0..=name.len()).filter(|&i| name.is_char_boundary(i)).any(|i| fits(&name[i..], rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("pointer-project-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn git(&self, args: &[&str]) {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"];
            let done = Command::new("git").arg("-C").arg(&self.0).args(identity).args(args).output().unwrap();
            assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        }

        fn files(&self) -> ProjectFiles {
            ProjectFiles::new(&self.0, SECRET_FILES.map(str::to_owned).into())
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn uris(changes: &[FileChange]) -> Vec<&str> {
        changes.iter().map(|change| change.uri.as_str()).collect()
    }

    #[test]
    fn secret_and_ignored_files_are_left_out_with_and_without_git() {
        let folder = Folder::new("ignored");
        for name in ["src/a.ts", "credentials.ts", "src/Credentials.prod.py", "node_modules/x.js", "notes.md"] {
            folder.write(name, "x");
        }
        assert_eq!(uris(&folder.files().changes()), ["src/a.ts"]);

        folder.write("generated/api.ts", "x");
        folder.write(".gitignore", "generated/\n");
        folder.git(&["init", "-q"]);
        assert_eq!(uris(&folder.files().changes()), ["src/a.ts"]);
    }

    #[test]
    fn only_what_changed_on_disk_is_read_again() {
        let folder = Folder::new("changes");
        folder.write("a.rs", "one");
        folder.write("b.rs", "two");
        let mut files = folder.files();
        assert_eq!(files.changes().len(), 2);
        assert_eq!(files.changes(), []);
        folder.write("a.rs", "longer");
        std::fs::remove_file(folder.0.join("b.rs")).unwrap();
        let changes = files.changes();
        assert_eq!(uris(&changes), ["b.rs", "a.rs"]);
        assert_eq!((changes[0].text.as_deref(), changes[1].text.as_deref()), (None, Some("longer")));
    }

    #[test]
    fn git_tells_the_branch_and_staged_changes_but_no_secrets() {
        let folder = Folder::new("git");
        folder.git(&["init", "-q", "-b", "main"]);
        folder.write("a.rs", "one\n");
        folder.write("credentials.rs", "one\n");
        folder.git(&["add", "."]);
        folder.git(&["commit", "-q", "-m", "x"]);
        let GitState { branch, diff, head } = folder.files().git_state();
        assert_eq!((branch, diff, head.branch.as_deref()), (None, None, Some("main")));
        assert!(head.commit.is_some());
        folder.git(&["checkout", "-q", "-b", "add-rate-limit"]);
        folder.write("a.rs", "one\ntwo\n");
        folder.write("credentials.rs", "hunter2\n");
        folder.git(&["add", "."]);
        let GitState { branch, diff, .. } = folder.files().git_state();
        assert_eq!(branch.as_deref(), Some("add-rate-limit"));
        let diff = diff.unwrap();
        assert!(diff.contains("+two") && !diff.contains("hunter2"), "{diff}");
    }

    #[test]
    fn notes_are_read_unless_they_are_left_out() {
        let folder = Folder::new("notes");
        folder.git(&["init", "-q"]);
        folder.write(".gitignore", "CLAUDE.md\n");
        folder.write("CLAUDE.md", "mine alone\n");
        folder.write("AGENTS.md", &"Use tabs.\n".repeat(30));
        folder.write("README.md", "# Todo\n");
        folder.write("CONTRIBUTING.md", "secret plans\n");
        let notes = read_notes(&folder.0, &["contributing*".to_owned()], 200);
        assert_eq!(notes.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["AGENTS.md", "README.md"]);
        assert!(notes[0].1.len() <= 100 && notes[1].1 == "# Todo", "{notes:?}");
    }

    #[test]
    fn a_library_file_is_read_and_a_left_out_project_file_is_not() {
        let folder = Folder::new("library");
        for name in ["app/node_modules/pay/index.d.ts", "app/secret/local.ts", "app/node_modules/typescript/lib/lib.dom.d.ts"] {
            folder.write(name, "x");
        }
        let root = folder.0.join("app");
        let read = |name: &str| read_declaring_file(Some(&root), &folder.0.join(name), &["*.key.ts".to_owned()]);
        assert_eq!(read("app/node_modules/pay/index.d.ts"), Some(("pay/index.d.ts".into(), "x".into())));
        assert_eq!(read("app/secret/local.ts"), None);
        assert_eq!(read("app/node_modules/typescript/lib/lib.dom.d.ts"), None);
        folder.write("elsewhere/shared.ts", "y");
        assert_eq!(read("elsewhere/shared.ts"), Some(("shared.ts".into(), "y".into())));
        folder.write("elsewhere/a.key.ts", "z");
        assert_eq!(read("elsewhere/a.key.ts"), None);
    }

    #[test]
    fn patterns_fit_names_like_the_editors_do() {
        let is = |path: &str, pattern: &str| is_ignored(path, &[pattern.to_owned()]);
        assert!(is("a/.env.local", ".env*") && is("server.KEY", "*.key") && is("x.gen.ts", "*.gen.*"));
        assert!(!is("a/env", ".env*") && !is("keys.ts", "*.key") && !is("credentials/a.ts", "credentials*"));
    }
}
