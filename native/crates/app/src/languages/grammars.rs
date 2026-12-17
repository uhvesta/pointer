//! treeSitterLibraryService.ts: VS Code's own tree-sitter grammars, those of `TREESITTER_ALLOWED_SUPPORT`, each
//! compiled once for the process on its first use (docs/tree-sitter.md "Grammar choice").

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};

use config::configuration::Overrides;
use config::service::Settings;
use serde_json::Value;

/// `EDITOR_EXPERIMENTAL_PREFER_TREESITTER`.
pub const PREFER_TREE_SITTER: &str = "editor.experimental.preferTreeSitter";

static APP_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Where VS Code's tree-sitter grammars and queries are: the packaged app folder, else the VS Code tree.
pub fn set_app_root(root: &Path) {
    let _ = APP_ROOT.set(root.to_path_buf());
}

fn app_root() -> &'static Path {
    APP_ROOT.get_or_init(|| PathBuf::from(env!("VSCODE_SRC")))
}

/// The languages of VS Code's tree-sitter grammars; port/tools/package/shipped-files.ts reads it to ship their files.
const TREESITTER_ALLOWED_SUPPORT: [&str; 4] = ["css", "typescript", "ini", "regex"];

/// The grammars never depend on the running extensions, so a registry rebuilt for another set of them compiles
/// nothing again.
static GRAMMARS: LazyLock<[TreeSitterGrammar; 4]> = LazyLock::new(|| TREESITTER_ALLOWED_SUPPORT.map(|language_id| TreeSitterGrammar { language_id, loaded: OnceLock::new() }));

/// One of VS Code's tree-sitter grammars, compiled on its first use off the main thread.
pub struct TreeSitterGrammar {
    pub language_id: &'static str,
    loaded: OnceLock<Result<Arc<treesitter::Grammar>, String>>,
}

impl TreeSitterGrammar {
    /// `_languagesCache` and `getHighlightingQueries`: reads the wasm and the highlights query and compiles them,
    /// once; slow (the TypeScript query alone takes tens of milliseconds), so never on the main thread.
    pub fn load(&self) -> Result<Arc<treesitter::Grammar>, String> {
        self.loaded.get_or_init(|| self.compile().map(Arc::new)).clone()
    }

    fn compile(&self) -> Result<treesitter::Grammar, String> {
        let root = app_root();
        let language_id = self.language_id;
        let wasm_path = root.join(format!("node_modules/@vscode/tree-sitter-wasm/wasm/tree-sitter-{language_id}.wasm"));
        let wasm = std::fs::read(&wasm_path).map_err(|error| format!("{}: {error}", wasm_path.display()))?;
        let highlights_path = root.join(format!("src/vs/editor/common/languages/highlights/{language_id}.scm"));
        let highlights = std::fs::read_to_string(&highlights_path).map_err(|error| format!("{}: {error}", highlights_path.display()))?;
        let language = treesitter::load_language(language_id, &wasm).map_err(|error| error.to_string())?;
        // Without injections every token is in the model's language, so no id needs telling apart.
        treesitter::Grammar::new(treesitter::GrammarOptions { language_id, encoded_language_id: 1, language, highlights: &highlights }).map_err(|error| error.to_string())
    }
}

/// `supportsLanguage`: VS Code's tree-sitter grammar of `language` while `editor.experimental.preferTreeSitter.<language>`
/// is on, which `_createTokenBackend` then tokenizes the model with.
pub fn tree_sitter_grammar(language: &str, settings: &Settings) -> Option<&'static TreeSitterGrammar> {
    let grammar = GRAMMARS.iter().find(|grammar| grammar.language_id == language)?;
    let preferred = settings.get_value(Some(&format!("{PREFER_TREE_SITTER}.{language}")), &Overrides::default()) == Some(Value::Bool(true));
    preferred.then_some(grammar)
}

#[cfg(test)]
pub(crate) mod tests;
