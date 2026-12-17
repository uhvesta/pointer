use exthost::stores::test_support::{gallery_entry, serve_gallery, unsigned, vscode_store};
use exthost::stores::{SETTING, Stores};
use serde_json::json;

use super::{AddStore, MANAGE_STORES, SEARCH_BY_STORE};
use crate::quick_input::Event;
use crate::workbench::Workbench;

fn stores() -> Stores {
    Stores::new(vec![vscode_store("open-vsx", "https://open-vsx.org/vscode/gallery"), vscode_store("example-com", "https://example.com/")], &crate::VERSION)
}

#[test]
fn a_store_url_is_https_or_loopback_http_and_no_store_has() {
    let stores = stores();
    assert_eq!(super::store_url_error(&stores, "http://example.org").as_deref(), Some("Type an https URL, or an http URL on localhost."));
    assert_eq!(super::store_url_error(&stores, "http://127.0.0.1:8080/registry"), None);
    assert_eq!(super::store_url_error(&stores, "http://localhost:8080"), None);
    assert_eq!(super::store_url_error(&stores, "example.org").as_deref(), Some("Type an https URL, or an http URL on localhost."));
    assert_eq!(super::store_url_error(&stores, "https://open-vsx.org/vscode/gallery/").as_deref(), Some("The store 'open-vsx' has this URL."));
    assert_eq!(super::store_url_error(&stores, "https://example.org/registry"), None);
}

#[test]
fn a_store_name_defaults_to_the_host_and_is_unique() {
    let stores = stores();
    assert_eq!(super::unique_store_name(&stores, "https://registry.example.org/api"), "registry.example.org");
    assert_eq!(super::unique_store_name(&stores, "https://example-com:8080/other"), "example-com (2)");
    assert_eq!(super::store_name_error(&stores, "OPEN-VSX").as_deref(), Some("A store named 'open-vsx' exists."));
    assert_eq!(super::store_name_error(&stores, "").as_deref(), Some("Type a name for the store."));
    assert_eq!(super::store_name_error(&stores, "My \"Mirror\"").as_deref(), Some("A store name cannot contain '\"'."));
    assert_eq!(super::store_name_error(&stores, "Mine"), None);
}

/// A product store gets an entry only while the user turns it off, and the entry names only `enabled`, so a later
/// change of the product's store still reaches the user; a store the user added keeps its entry.
#[test]
fn turning_a_store_on_or_off_writes_only_the_difference_from_the_product() {
    let product = vec![json!({ "id": "open-vsx", "name": "Open VSX", "type": "vscode", "url": "https://open-vsx.org/vscode/gallery" })];
    let mut entries = Vec::new();
    super::set_enabled(&mut entries, &product, "open-vsx", false);
    assert_eq!(entries, [json!({ "id": "open-vsx", "enabled": false })]);
    super::set_enabled(&mut entries, &product, "open-vsx", true);
    assert_eq!(entries, Vec::<serde_json::Value>::new());
    let mut entries = vec![json!({ "id": "open-vsx", "url": "https://mirror.example" }), json!({ "id": "mine", "type": "vscode", "url": "https://mine.example" })];
    super::set_enabled(&mut entries, &product, "open-vsx", false);
    super::set_enabled(&mut entries, &product, "mine", false);
    assert_eq!(entries, [json!({ "id": "open-vsx", "url": "https://mirror.example", "enabled": false }), json!({ "id": "mine", "type": "vscode", "url": "https://mine.example", "enabled": false })]);
    super::set_enabled(&mut entries, &product, "open-vsx", true);
    super::set_enabled(&mut entries, &product, "mine", true);
    assert_eq!(entries, [json!({ "id": "open-vsx", "url": "https://mirror.example" }), json!({ "id": "mine", "type": "vscode", "url": "https://mine.example" })]);
}

struct Fixture {
    dir: std::path::PathBuf,
    messages: std::sync::mpsc::Receiver<crate::host_sync::HostMessage>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A workbench whose user `extensions.stores` are `stores` (none for null), with custom dialogs and the side bar
/// showing; the host is a channel.
fn workbench_on_stores<'a>(name: &str, stores: serde_json::Value, cx: &'a mut gpui::TestAppContext) -> (Fixture, gpui::Entity<Workbench>, &'a mut gpui::VisualTestContext) {
    let dir = std::env::temp_dir().join(format!("code-gpui-stores-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let user = dir.join("data/User");
    std::fs::create_dir_all(&user).unwrap();
    let mut settings = json!({ "extensions.verifySignature": false, "window.dialogStyle": "custom" });
    if !stores.is_null() {
        settings[SETTING] = stores;
    }
    std::fs::write(user.join("settings.json"), settings.to_string()).unwrap();
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), user, None)));
    let (sender, messages) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), settings, crate::host_sync::HostSync::new(sender), cx);
        workbench.set_part_hidden(crate::workbench::layout::Part::SideBar, false, cx);
        workbench
    });
    (Fixture { dir, messages }, workbench, cx)
}

fn search(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, value: &str) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.search", vec![json!(value)], window, cx)));
    cx.run_until_parked();
}

/// The first view's rows: id and footer.
fn rows(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> Vec<(String, String)> {
    workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.panes[0].extensions.iter().map(|extension| (extension.identifier().id, super::super::extensions_list_view::row_publisher(&workbench.stores, extension))).collect())
}

/// The user's own `extensions.stores`, null when the settings do not name it.
fn stores_setting(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> serde_json::Value {
    let inspected = workbench.read_with(cx, |workbench, _| workbench.settings.lock().unwrap().configuration.inspect(SETTING, &Default::default()));
    inspected.user_local.value.unwrap_or_default()
}

fn gallery() -> String {
    serve_gallery(vec![("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[]))])
}

/// The product's Open VSX moved to `open_vsx`, and the user's Mirror at `mirror`.
fn both(open_vsx: String, mirror: String) -> serde_json::Value {
    json!([{ "id": "open-vsx", "url": open_vsx }, { "id": "mirror", "name": "Mirror", "type": "vscode", "url": mirror }])
}

/// A search lists every enabled store's results in one view, each row naming its store; `@store:` and Filter > Store
/// narrow it to one store.
#[gpui::test]
fn a_search_merges_the_stores_and_each_row_names_its_store(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("merge", both(gallery(), other), cx);
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx), [("redhat.toml".to_owned(), "Red Hat · Open VSX".to_owned()), ("beta.toml".to_owned(), "Red Hat · Mirror".to_owned())]);
    search(&workbench, cx, "@store:Mirror toml");
    assert_eq!(rows(&workbench, cx).len(), 1);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(&format!("{SEARCH_BY_STORE}open-vsx"), Vec::new(), window, cx)));
    cx.run_until_parked();
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.search.value.clone()), "@store:\"Open VSX\"");
}

/// A store that does not answer gets its error row and the others still list; Retry asks that store alone again.
#[gpui::test]
fn an_unreachable_store_has_an_error_row_and_retry_asks_it_again(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("retry", both(exthost::stores::test_support::closed_url(), other), cx);
    search(&workbench, cx, "toml");
    let failed = |workbench: &Workbench| workbench.extensions_viewlet.panes[0].stores.iter().filter(|paging| paging.error.is_some()).map(|paging| paging.store.clone()).collect::<Vec<_>>();
    assert_eq!(workbench.read_with(cx, |workbench, _| (failed(workbench), workbench.extensions_viewlet.panes[0].message.clone())), (vec!["open-vsx".to_owned()], None));
    assert_eq!(rows(&workbench, cx).len(), 1);
    let url = gallery();
    workbench.update(cx, |workbench, cx| {
        let mut stores = workbench.stores.all().to_vec();
        stores[0].url = url;
        workbench.stores = Stores::new(stores, &crate::VERSION);
        workbench.retry_store(0, "open-vsx", cx);
    });
    cx.run_until_parked();
    assert!(workbench.read_with(cx, |workbench, _| failed(workbench).is_empty()));
    assert_eq!(rows(&workbench, cx).iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["beta.toml", "redhat.toml"]);
}

/// With every store disabled a search says so and offers Manage Stores; an `@store:` of a disabled store finds nothing.
#[gpui::test]
fn no_enabled_store_offers_manage_stores(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("none", json!([{ "id": "open-vsx", "enabled": false }]), cx);
    let message = |workbench: &Workbench| (workbench.extensions_viewlet.panes[0].no_stores, workbench.extensions_viewlet.panes[0].message.as_ref().map(|(_, message)| message.clone()));
    search(&workbench, cx, "toml");
    assert_eq!(workbench.read_with(cx, |workbench, _| message(workbench)), (true, Some(super::super::extensions_view::NO_STORES.to_owned())));
    search(&workbench, cx, "@store:\"Open VSX\" toml");
    assert_eq!(workbench.read_with(cx, |workbench, _| message(workbench)), (false, Some("No extensions found.".to_owned())));
}

fn accept_manage_stores(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, selected: &[i64]) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.with_current_quick_input(window, cx, |input| {
            input.set_selected_items(selected);
            input.accept_from_ui();
        }))
    });
    cx.run_until_parked();
}

/// Manage Stores lists every store, checked while enabled, with Remove Store only on a store the user added;
/// accepting writes `enabled`, and the shown views query the stores again.
#[gpui::test]
fn manage_stores_enables_the_checked_stores_and_the_views_follow(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("toggle", both(gallery(), other), cx);
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx).len(), 2);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    let shown = workbench.read_with(cx, |workbench, _| {
        let input = workbench.quick_inputs.current().expect("the pick");
        let rows: Vec<_> = input.order.iter().map(|row| (input.rows[*row].item.label.clone(), input.rows[*row].item.buttons.len())).collect();
        (input.title.clone(), input.custom_label.clone(), input.selected_handles(), rows)
    });
    assert_eq!(shown, (Some("Manage Stores".into()), Some("Add Store...".into()), vec![0, 1], vec![("Open VSX".to_owned(), 0), ("Mirror".to_owned(), 1)]));
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.with_current_quick_input(window, cx, |input| {
            input.set_selected_items(&[0]);
            input.accept_from_ui();
        }))
    });
    cx.run_until_parked();
    assert_eq!(stores_setting(&workbench, cx)[1]["enabled"], json!(false));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.stores.enabled().count()), 1);
    assert_eq!(rows(&workbench, cx), [("redhat.toml".to_owned(), "Red Hat · Open VSX".to_owned())]);
}

/// Without a setting of the user's, accepting Manage Stores unchanged writes nothing; turning the product's store off
/// and on again leaves no setting behind.
#[gpui::test]
fn manage_stores_keeps_an_untouched_setting_empty(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("untouched", serde_json::Value::Null, cx);
    let settings_file = fixture.dir.join("data/User/settings.json");
    let before = std::fs::read_to_string(&settings_file).unwrap();
    assert!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.panes.is_empty()), "no view asks the product's Open VSX");
    accept_manage_stores(&workbench, cx, &[0]);
    assert_eq!(std::fs::read_to_string(&settings_file).unwrap(), before);
    accept_manage_stores(&workbench, cx, &[]);
    assert_eq!(stores_setting(&workbench, cx), json!([{ "id": "open-vsx", "enabled": false }]));
    accept_manage_stores(&workbench, cx, &[0]);
    assert_eq!(stores_setting(&workbench, cx), serde_json::Value::Null);
    assert!(!std::fs::read_to_string(&settings_file).unwrap().contains(SETTING));
}

/// A list an `ExtensionStores` policy sets cannot change: Manage Stores says so instead of opening.
#[gpui::test]
fn a_policy_list_cannot_be_managed(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("policy", json!([{ "id": "open-vsx", "enabled": false }]), cx);
    workbench.update(cx, |workbench, _| {
        let policy = json!([{ "id": "company", "type": "vscode", "url": exthost::stores::test_support::closed_url() }]).to_string();
        workbench.settings.lock().unwrap().set_policy_values([("ExtensionStores".to_owned(), json!(policy))].into());
        workbench.stores = workbench.configured_stores();
    });
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.quick_inputs.current().is_none());
        assert_eq!(workbench.notifications.model.items[0].message.raw, "The extension stores are set by your organization's policy and cannot be changed.");
        assert_eq!(workbench.stores.all().iter().map(|store| store.id.as_str()).collect::<Vec<_>>(), ["company"]);
    });
}

/// Remove Store of a store extensions were installed from says they stay installed and won't update, then drops it.
#[gpui::test]
fn removing_a_store_with_installed_extensions_asks_first(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("remove", both(gallery(), gallery()), cx);
    let installed = exthost::scan::ScannedExtension { id: "redhat.toml".into(), location: fixture.dir.clone(), description: json!({ "name": "toml", "publisher": "redhat", "version": "1.0.0", "store": "mirror" }).into() };
    workbench.update(cx, |workbench, _| workbench.extensions = vec![installed]);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.events.push(Event::TriggerItemButton(1, 0, None)))));
    cx.run_until_parked();
    let dialog = workbench.update(cx, |workbench, cx| {
        let shown = workbench.dialogs.first().map(|shown| (shown.dialog.message.clone(), shown.dialog.detail.clone())).expect("the dialog");
        workbench.close_custom_dialog(0, cx);
        shown
    });
    assert_eq!(dialog, ("Remove the store 'Mirror'?".into(), Some("1 extension of this profile installed from it stays installed and won't update.".into())));
    cx.run_until_parked();
    assert_eq!(stores_setting(&workbench, cx).as_array().unwrap().iter().map(|store| store["id"].clone()).collect::<Vec<_>>(), [json!("open-vsx")]);
}

/// Add Store... with `url`: the URL step, the probe, the name step with `name` typed, and the confirmation's message
/// and detail; the confirmation is accepted.
fn add_store(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, url: &str, name: &str) -> (String, Option<String>, Option<String>) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.events.push(Event::Custom))));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| {
        let id = workbench.quick_inputs.current().unwrap().id;
        workbench.set_add_store_step(id, AddStore::Probing(url.to_owned()), None);
        workbench.probe_store(id, url.to_owned(), window, cx);
    });
    cx.run_until_parked();
    let proposed = workbench.read_with(cx, |workbench, _| workbench.quick_inputs.current().map(|input| input.input_box.value.clone()));
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.with_current_quick_input(window, cx, |input| {
            input.set_value(name.into());
            input.accept_from_ui();
        }))
    });
    cx.run_until_parked();
    let (message, detail) = workbench.update(cx, |workbench, cx| {
        let shown = workbench.dialogs.first().map(|shown| (shown.dialog.message.clone(), shown.dialog.detail.clone())).expect("the confirmation");
        workbench.close_custom_dialog(0, cx);
        shown
    });
    cx.run_until_parked();
    (message, detail, proposed)
}

/// Add Store... asks an https URL, probes which protocol answers it, proposes the host as the name and confirms before
/// the store joins the setting, its id from the host.
#[gpui::test]
fn add_store_probes_names_and_confirms(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("add", json!([{ "id": "open-vsx", "enabled": false }]), cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.events.push(Event::Custom))));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.set_value("http://example.org".into()))));
    let validation = workbench.read_with(cx, |workbench, _| workbench.quick_inputs.current().and_then(|input| input.validation_message.clone()));
    assert_eq!(validation.as_deref(), Some("Type an https URL, or an http URL on localhost."));
    workbench.update_in(cx, |workbench, window, cx| {
        let id = workbench.quick_inputs.current().unwrap().id;
        workbench.hide_quick_input_by_id(id, window, cx);
    });
    let url = serve_gallery(vec![("pub.a".into(), gallery_entry("pub.a", &[], &[]))]);
    let (message, detail, proposed) = add_store(&workbench, cx, &url, "Local");
    assert_eq!((message.as_str(), detail, proposed.as_deref()), ("Extensions from 'Local' run with your user rights. Only add stores you trust.", None, Some("127.0.0.1")));
    assert_eq!(stores_setting(&workbench, cx), json!([{ "id": "open-vsx", "enabled": false }, { "id": "127-0-0-1", "name": "Local", "type": "vscode", "url": url }]));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.stores.enabled().map(|store| store.name.clone()).collect::<Vec<_>>()), ["Local"]);
}

/// A store whose extensions carry no signature joins with `verify: "none"` only after a confirmation that names the
/// check that is lost.
#[gpui::test]
fn adding_a_store_that_signs_nothing_warns_first(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("add-unsigned", json!([{ "id": "open-vsx", "enabled": false }]), cx);
    let url = serve_gallery(vec![("pub.a".into(), unsigned(gallery_entry("pub.a", &[], &[])))]);
    let (_, detail, _) = add_store(&workbench, cx, &url, "Unsigned");
    assert_eq!(detail.as_deref(), Some("This store does not sign its extensions: they install without a signature check, so a package changed on the way or on the store installs unnoticed."));
    assert_eq!(stores_setting(&workbench, cx)[1]["verify"], json!("none"));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.stores.get("127-0-0-1").and_then(exthost::stores::Store::signing)), None);
}

/// The extensions of the gallery installs sent to the host, with the store each came from.
fn installs(messages: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>) -> Vec<(String, String)> {
    messages.try_iter().filter_map(|message| match message.extensions {
        Some((exthost::extension_management::Job::InstallGallery(_, extension), _)) => Some((extension.id, extension.store)),
        _ => None,
    }).collect()
}

/// The trust key of Red Hat in the store `id`, a store the user named.
fn red_hat_in(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, id: &str) -> (String, String) {
    let authority = workbench.read_with(cx, |workbench, _| workbench.stores.get(id).and_then(exthost::stores::Store::publisher_authority)).expect("a store the user named");
    (format!("{authority}/redhat"), "Red Hat".into())
}

/// An install from a row asks the row's store; the trust dialog names the publisher with where it is registered.
#[gpui::test]
fn a_row_installs_from_its_store_after_trusting_the_publisher(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("row-install", both(gallery(), gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("extensions.install", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx)));
    cx.run_until_parked();
    let message = workbench.update(cx, |workbench, cx| {
        let message = workbench.dialogs.first().map(|shown| shown.dialog.message.clone()).expect("the trust dialog");
        workbench.close_custom_dialog(0, cx);
        message
    });
    assert_eq!(message, "Do you trust the publisher \"Red Hat\"?");
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
}

/// An installed extension installs again only from the store it came from, and never while that store is disabled or
/// removed.
#[gpui::test]
fn an_installed_extension_installs_only_from_its_enabled_store(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("recorded-store", both(gallery(), gallery()), cx);
    let installed = |store: &str| exthost::scan::ScannedExtension { id: "redhat.toml".into(), location: fixture.dir.clone(), description: json!({ "name": "toml", "publisher": "redhat", "version": "0.9.0", "store": store }).into() };
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| {
        workbench.trust_publishers(&[trusted]);
        workbench.extensions = vec![installed("mirror")];
    });
    workbench.update(cx, |workbench, cx| drop(workbench.install_from_gallery("redhat.toml".into(), None, false, Some("open-vsx".into()), cx)));
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
    let refusal = |workbench: &mut Workbench, store: &str, cx: &mut gpui::Context<Workbench>| {
        workbench.extensions = vec![installed(store)];
        match workbench.install_from_gallery("redhat.toml".into(), None, false, None, cx) {
            crate::commands::Outcome::Ready(Err(error)) => error.to_string(),
            _ => panic!("refused at once"),
        }
    };
    workbench.update(cx, |workbench, cx| {
        let mut stores = workbench.stores.all().to_vec();
        stores[1].enabled = false;
        workbench.stores = Stores::new(stores, &crate::VERSION);
        assert!(refusal(workbench, "mirror", cx).contains("cannot be installed because its store 'Mirror' is disabled."));
        assert!(refusal(workbench, "gone", cx).contains("cannot be installed because its store 'gone' was removed."));
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), []);
}

/// Accepting Manage Stores without a change writes nothing, and a change leaves the entries the stores leave out as
/// they are.
#[gpui::test]
fn manage_stores_writes_only_a_change_of_the_listed_stores(cx: &mut gpui::TestAppContext) {
    let mut stores = both(gallery(), gallery());
    stores.as_array_mut().unwrap().push(json!({ "id": "broken", "type": "other", "url": "https://broken.example" }));
    let (fixture, workbench, cx) = workbench_on_stores("unchanged", stores, cx);
    let settings_file = fixture.dir.join("data/User/settings.json");
    let before = std::fs::read_to_string(&settings_file).unwrap();
    accept_manage_stores(&workbench, cx, &[0, 1]);
    assert_eq!(std::fs::read_to_string(&settings_file).unwrap(), before);
    accept_manage_stores(&workbench, cx, &[1]);
    let written = stores_setting(&workbench, cx);
    assert_eq!((written[0]["enabled"].clone(), written[1].get("enabled").cloned(), written[2].clone()), (json!(false), None, json!({ "id": "broken", "type": "other", "url": "https://broken.example" })));
}

/// A view rebuilt while its query is out drops the answer to the earlier query: a store search lists its rows once,
/// an `@id:` lookup shows only the last answer.
#[gpui::test]
fn a_view_applies_only_the_answer_to_its_last_query(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("stale", both(gallery(), other), cx);
    search(&workbench, cx, "toml");
    workbench.update(cx, |workbench, cx| {
        workbench.show_extensions_views(true, cx);
        workbench.show_extensions_views(true, cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(&workbench, cx).len(), 2);

    search(&workbench, cx, "@id:redhat.toml");
    let found = |workbench: &Workbench| workbench.extensions_viewlet.panes.iter().any(|pane| pane.extensions.iter().any(|extension| extension.identifier().id == "redhat.toml"));
    assert!(workbench.read_with(cx, |workbench, _| found(workbench)));
    workbench.update(cx, |workbench, cx| {
        workbench.show_extensions_views(true, cx);
        let mut stores = workbench.stores.all().to_vec();
        stores[0].url = exthost::stores::test_support::closed_url();
        stores[1].url = exthost::stores::test_support::closed_url();
        workbench.stores = Stores::new(stores, &crate::VERSION);
        workbench.show_extensions_views(true, cx);
    });
    cx.run_until_parked();
    let offline = |workbench: &Workbench| workbench.extensions_viewlet.panes.iter().any(|pane| pane.message.as_ref().is_some_and(|(_, message)| message.starts_with("Unable to search the Marketplace")));
    assert_eq!(workbench.read_with(cx, |workbench, _| (found(workbench), offline(workbench))), (false, true));
}

/// The Install of a manage menu asks the store of the row it was opened on, though another store lists the id first.
#[gpui::test]
fn a_manage_menu_installs_from_the_store_of_its_row(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("menu-install", both(gallery(), gallery()), cx);
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| workbench.trust_publishers(&[trusted]));
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx).iter().map(|(_, footer)| footer.as_str()).collect::<Vec<_>>(), ["Red Hat · Open VSX", "Red Hat · Mirror"]);
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[1].clone();
        workbench.show_manage_extension_menu(row, false, gpui::point(gpui::px(0.), gpui::px(0.)), window, cx);
        let menu = workbench.context_menu.as_ref().expect("the manage menu");
        let install = menu.levels[0].actions.iter().position(|action| matches!(action, crate::menus::MenuAction::Command { id, .. } if id == "extensions.install"));
        workbench.run_context_menu_item(0, install.expect("an Install item"), false, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.menu_store.clone()), None, "a later install has no store of the menu");
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[1].clone();
        workbench.show_manage_extension_menu(row, false, gpui::point(gpui::px(0.), gpui::px(0.)), window, cx);
        workbench.hide_context_menu(window, cx);
        assert_eq!(workbench.extensions_viewlet.menu_store, None, "a dismissed menu leaves no store");
    });
}

/// Install Specific Version on the second store's row lists that store's versions and installs from it.
#[gpui::test]
fn install_specific_version_installs_from_the_store_of_its_row(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("another-version", both(gallery(), gallery()), cx);
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.trust_publishers(&[trusted]);
    });
    search(&workbench, cx, "toml");
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[1].clone();
        workbench.install_another_version(&row, window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
}

#[gpui::test]
fn empty_gallery_and_filters_follow_the_display_language(cx: &mut gpui::TestAppContext) {
    let _pack = crate::nls::test_pack::set(json!({
        "vs/workbench/contrib/extensions/browser/extensionsViews": {"no extensions found": "Nie znaleziono rozszerzeń."},
        "vs/workbench/contrib/extensions/browser/extensions.contribution": {"featured filter": "Polecane"}
    }));
    let (_fixture, workbench, cx) = workbench_on_stores("empty-gallery", both(serve_gallery(vec![]), serve_gallery(vec![])), cx);
    search(&workbench, cx, "missing");
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.extensions_viewlet.panes[0].message.as_ref().unwrap().1, "Nie znaleziono rozszerzeń.");
        let actions = super::super::extensions_list_view::extensions_filter_actions(&workbench.stores);
        assert!(matches!(&actions[0], crate::menus::MenuAction::Command { id, title, .. } if id == "extensions.filter.featured" && title == "Polecane"));
    });
}
