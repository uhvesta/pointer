//! Pointer must not offer to write what is there already, or what comes with a language.

use std::path::Path;

use pointer_core::context::WorkspaceContext;
use pointer_core::history::EditHistory;

#[test]
fn nothing_is_missing_from_code_that_works() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut workspace = WorkspaceContext::default();
    workspace.index_workspace(&root);
    let files: Vec<String> = workspace.files().cloned().collect();
    assert!(files.len() > 50, "{files:?}");
    for uri in files {
        let text = workspace.lines_of(&uri).unwrap_or_default().join("\n");
        workspace.open_document(uri.clone(), String::new(), &text, 1);
        let missing = workspace.missing(&uri, true, &EditHistory::default());
        assert!(missing.is_empty(), "{uri}: {missing:?}");
        workspace.close_document(&uri);
    }
}
