use config::registry::Registry;

use super::*;

/// Settings with `user` as the user's settings.json.
pub(crate) fn settings(name: &str, user: &str) -> Settings {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rscode-settings-{}-{name}-{next}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), user).unwrap();
    let settings = Settings::load(Registry::with_extensions(&[]), dir.clone(), None);
    std::fs::remove_dir_all(&dir).unwrap();
    settings
}

/// `editor.experimental.preferTreeSitter.<language>` picks VS Code's tree-sitter grammar of its four languages, and
/// only theirs.
#[test]
fn prefer_tree_sitter_picks_the_built_in_tree_sitter_grammar() {
    let settings = settings("prefer", r#"{ "editor.experimental.preferTreeSitter.typescript": true, "editor.experimental.preferTreeSitter.css": false, "editor.experimental.preferTreeSitter.json": true }"#);
    assert_eq!(tree_sitter_grammar("typescript", &settings).map(|grammar| grammar.language_id), Some("typescript"));
    assert!(tree_sitter_grammar("css", &settings).is_none());
    assert!(tree_sitter_grammar("ini", &settings).is_none(), "off by default");
    assert!(tree_sitter_grammar("json", &settings).is_none(), "not one of TREESITTER_ALLOWED_SUPPORT");
}

/// Each of the four grammars compiles from the app root, and a second load reuses the first.
#[test]
fn the_four_grammars_load_once() {
    for grammar in GRAMMARS.iter() {
        let loaded = grammar.load().unwrap_or_else(|error| panic!("{}: {error}", grammar.language_id));
        assert!(Arc::ptr_eq(&loaded, &grammar.load().unwrap()));
    }
}
