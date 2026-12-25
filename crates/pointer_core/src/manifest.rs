//! What a project says it is made of: its name and what it depends on.

/// The file that declares dependencies, for source files with these extensions.
const MANIFESTS: &[(&str, &[&str])] = &[
    ("go.mod", &["go"]),
    ("Cargo.toml", &["rs"]),
    ("package.json", &["ts", "tsx", "js", "jsx", "mjs", "cjs", "vue", "svelte"]),
    ("pyproject.toml", &["py"]),
    ("requirements.txt", &["py"]),
];
const MOST_DEPENDENCIES: usize = 60;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub name: Option<String>,
    /// As they are written, some with a version behind a space.
    pub dependencies: Vec<String>,
}

fn file_name(uri: &str) -> &str {
    uri.rsplit(['/', '\\']).next().unwrap_or(uri)
}

/// `requirements-dev.txt` is one more `requirements.txt`.
fn kind(uri: &str) -> &str {
    let name = file_name(uri);
    if name.starts_with("requirements") && name.ends_with(".txt") { "requirements.txt" } else { name }
}

pub fn is_manifest(uri: &str) -> bool {
    MANIFESTS.iter().any(|(name, _)| *name == kind(uri))
}

/// Whether the manifest at `manifest` is about the source file at `source`: the same language, and in
/// its folder or one above it.
pub fn covers(manifest: &str, source: &str) -> bool {
    let extension = source.rsplit('.').next().unwrap_or_default();
    let folder = &manifest[..manifest.len() - file_name(manifest).len()];
    let is_for_it = |(name, extensions): &(&str, &[&str])| *name == kind(manifest) && extensions.contains(&extension);
    source.starts_with(folder) && MANIFESTS.iter().any(is_for_it)
}

impl Manifest {
    pub fn parse(uri: &str, text: &str) -> Self {
        let mut found = match kind(uri) {
            "go.mod" => go_mod(text),
            "package.json" => package_json(text),
            "requirements.txt" => Self { name: None, dependencies: text.lines().filter_map(requirement).collect() },
            _ => toml(text),
        };
        found.dependencies.truncate(MOST_DEPENDENCIES);
        found
    }

    /// The names alone, as code would import them: the last part of a path, `-` as `_`.
    pub fn imported_names(&self) -> impl Iterator<Item = String> {
        self.dependencies.iter().map(|dependency| {
            let name = dependency.split([' ', '=', '<', '>', '~', '!', '[', ';']).next().unwrap_or_default();
            name.to_lowercase().replace('-', "_")
        })
    }

    pub fn describe(&self, uri: &str) -> String {
        let mut out = uri.to_owned();
        if let Some(name) = &self.name {
            out.push_str(&format!(" ({name})"));
        }
        if !self.dependencies.is_empty() {
            out.push_str(&format!(" depends on: {}", self.dependencies.join(", ")));
        }
        out + "\n"
    }
}

fn go_mod(text: &str) -> Manifest {
    let mut found = Manifest::default();
    let mut in_require = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix("module ") {
            found.name = Some(name.trim_matches(['"', ' ']).to_owned());
        } else if line.starts_with("require (") {
            in_require = true;
        } else if line == ")" {
            in_require = false;
        } else if let Some(required) = line.strip_prefix("require ").or(in_require.then_some(line))
            && !line.contains("// indirect")
            && !line.is_empty()
        {
            found.dependencies.push(required.to_owned());
        }
    }
    found
}

fn package_json(text: &str) -> Manifest {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else { return Manifest::default() };
    let mut dependencies = Vec::new();
    for kind in ["dependencies", "devDependencies", "peerDependencies"] {
        for (name, version) in json[kind].as_object().into_iter().flatten() {
            dependencies.push(format!("{name} {}", version.as_str().unwrap_or_default()).trim_end().to_owned());
        }
    }
    Manifest { name: json["name"].as_str().map(str::to_owned), dependencies }
}

fn requirement(line: &str) -> Option<String> {
    let line = line.split('#').next().unwrap_or_default().trim();
    line.starts_with(char::is_alphanumeric).then(|| line.to_owned())
}

/// Enough of TOML for `Cargo.toml` and `pyproject.toml`.
fn toml(text: &str) -> Manifest {
    let mut found = Manifest::default();
    let mut section = String::new();
    let mut in_list = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') && !in_list {
            section = line.trim_matches(['[', ']']).to_owned();
            // `[dependencies.serde]`
            if let Some((_, name)) = section.split_once("dependencies.") {
                found.dependencies.push(name.to_owned());
            }
            continue;
        }
        if in_list {
            in_list = !line.starts_with(']');
            let entry = line.trim_matches(['"', '\'', ',', ' ', ']']);
            if in_list && !entry.is_empty() && !entry.starts_with('#') {
                found.dependencies.push(entry.to_owned());
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim());
        if key == "name" && ["package", "project", "tool.poetry"].contains(&section.as_str()) {
            found.name = Some(value.trim_matches(['"', '\'']).to_owned());
        } else if (key == "dependencies" && section == "project")
            || (value.starts_with('[') && ["project.optional-dependencies", "dependency-groups"].contains(&section.as_str()))
        {
            in_list = !value.contains(']');
            let entries = value.trim_matches(['[', ']']).split("\",").map(|entry| entry.trim_matches(['"', '\'', ' ', ',']));
            found.dependencies.extend(entries.filter(|entry| !entry.is_empty()).map(str::to_owned));
        } else if section.ends_with("dependencies") && key != "python" && !key.starts_with('#') {
            let version = value.split('"').nth(1).filter(|_| value.starts_with('"')).unwrap_or_default();
            let name = key.split('.').next().unwrap_or(key);
            found.dependencies.push(format!("{name} {version}").trim_end().to_owned());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_is_read() {
        let of = |uri: &str, text: &str| {
            let Manifest { name, dependencies } = Manifest::parse(uri, text);
            (name.unwrap_or_default(), dependencies.join("|"))
        };
        let go = "module todo\n\ngo 1.26\n\nrequire (\n\tgithub.com/jackc/pgx/v5 v5.9.1\n\tmodernc.org/sqlite v1.50.0\n)\n\nrequire (\n\tgithub.com/x/y v1 // indirect\n)\n";
        assert_eq!(of("go.mod", go), ("todo".into(), "github.com/jackc/pgx/v5 v5.9.1|modernc.org/sqlite v1.50.0".into()));
        let json = r#"{"name": "shop", "dependencies": {"zod": "^4.0.0"}, "devDependencies": {"vitest": "3"}}"#;
        assert_eq!(of("web/package.json", json), ("shop".into(), "zod ^4.0.0|vitest 3".into()));
        let cargo = "[package]\nname = \"tool\"\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\nanyhow = \"1.0\"\nown.workspace = true\n[dependencies.ureq]\nversion = \"3\"\n";
        assert_eq!(of("Cargo.toml", cargo), ("tool".into(), "serde|anyhow 1.0|own|ureq".into()));
        let python = "[project]\nname = \"app\"\ndependencies = [\n  \"httpx>=0.28\",\n  'pydantic',\n]\n[tool.x]\na = 1\n";
        assert_eq!(of("pyproject.toml", python), ("app".into(), "httpx>=0.28|pydantic".into()));
        assert_eq!(of("pyproject.toml", "[project]\ndependencies = [\"a\", \"b>1\"]\n").1, "a|b>1");
        assert_eq!(of("requirements.txt", "# x\nFlask==3.1\n-r other.txt\n").1, "Flask==3.1");
        assert_eq!(of("package.json", "{").1, "");
    }

    #[test]
    fn a_manifest_covers_its_folder_and_language() {
        assert!(covers("go.mod", "store/sql.go") && covers("web/package.json", "web/src/a.ts"));
        assert!(!covers("web/package.json", "api/a.ts") && !covers("go.mod", "web/a.ts") && !covers("notes.txt", "a.py"));
        let deps = Manifest::parse("requirements.txt", "Flask-Login==3\nhttpx[http2]>=1\n");
        assert_eq!(deps.imported_names().collect::<Vec<_>>(), ["flask_login", "httpx"]);
    }
}
