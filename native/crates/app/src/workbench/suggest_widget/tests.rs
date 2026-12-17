use super::break_all;

#[test]
fn a_detail_breaks_anywhere_unless_it_has_indented_lines() {
    assert_eq!(break_all("function matchMedia(query: string): MediaQueryList", 41), ["function matchMedia(query: string): Media", "QueryList"]);
    assert_eq!(break_all("abc  def", 3), ["abc", "def"]);
    assert_eq!(break_all("type A = {\n    a: 1\n}", 5), ["type A = {", "    a: 1", "}"]);
}

#[test]
fn editor_localization_suggestion_messages_only_replace_empty_states() {
    use super::State;
    let _pack = crate::nls::test_pack::set(serde_json::json!({
        "vs/editor/contrib/suggest/browser/suggestWidget": {"suggestWidget.loading": "Ładowanie...", "suggestWidget.noSuggestions": "Brak sugestii."}
    }));
    assert_eq!(State::Loading.message().as_deref(), Some("Ładowanie..."));
    assert_eq!(State::Empty.message().as_deref(), Some("Brak sugestii."));
    assert_eq!(State::Open.message(), None);
}
