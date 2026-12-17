use std::sync::Arc;

use serde_json::json;

use super::test_support::{closed_url, gallery_entry, serve_gallery, serve_logged_gallery, vscode_store};
use super::*;

const VERSION: &str = "1.147.0";

fn installed(id: &str, store: Option<&str>) -> ScannedExtension {
    let mut description = json!({ "name": id, "version": "0.0.1", "uuid": format!("uuid-{id}") });
    if let Some(store) = store {
        description[STORE_KEY] = json!(store);
    }
    ScannedExtension { id: id.into(), location: PathBuf::new(), description: Arc::new(description) }
}

fn ids<'a>(stores: impl Iterator<Item = &'a Store>) -> Vec<&'a str> {
    stores.map(|store| store.id.as_str()).collect()
}

fn temp(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("stores-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn product() -> Value {
    json!([{ "id": "open-vsx", "name": "Open VSX", "type": "vscode", "url": "https://open-vsx.org/vscode/gallery" }])
}

fn merged(product: &Value, user: &Value) -> (Stores, Vec<SettingProblem>) {
    Stores::from_settings(&StoreSettings { product: Some(product), user: Some(user), ..StoreSettings::default() }, VERSION)
}

fn info(id: &str) -> ExtensionInfo {
    ExtensionInfo { id: id.into(), ..ExtensionInfo::default() }
}

fn entries(ids: &[&str]) -> Vec<(String, Value)> {
    ids.iter().map(|id| (id.to_string(), gallery_entry(id, &[], &[]))).collect()
}

#[test]
fn the_list_keeps_the_setting_order_and_skips_disabled_stores() {
    let user = json!([
        { "id": "off", "type": "vscode", "url": "https://off.example/gallery", "enabled": false },
        { "id": "mirror", "name": "Mirror", "type": "vscode", "url": "https://mirror.example/gallery/" },
    ]);
    let (stores, problems) = merged(&product(), &user);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(ids(stores.all().iter()), ["open-vsx", "off", "mirror"]);
    assert_eq!(ids(stores.enabled()), ["open-vsx", "mirror"]);
    assert_eq!(stores.get("mirror").unwrap().url, "https://mirror.example/gallery");
    assert_eq!(stores.get("off").unwrap().name, "off", "a store without a name shows its id");
    assert_eq!(ids(stores.only("MIRROR").all().iter()), ["mirror"], "@store: takes the id or the name, ignoring case");
    assert_eq!(ids(stores.only("open vsx").all().iter()), ["open-vsx"]);
    assert!(stores.only("off").all().is_empty(), "a disabled store answers no narrowed search");
    assert_eq!(stores.galleries().count(), 2);
    assert_eq!(stores.get("off").unwrap().to_value(), json!({ "id": "off", "name": "off", "type": "vscode", "url": "https://off.example/gallery", "enabled": false }));
}

#[test]
fn duplicate_and_invalid_stores_are_ignored_and_reported() {
    let user = json!([
        { "id": "mirror", "type": "vscode", "url": "https://mirror.example/gallery" },
        { "id": "mirror", "type": "vscode", "url": "https://other.example/gallery" },
        { "id": "same", "type": "vscode", "url": "https://OPEN-VSX.org/vscode/gallery/" },
        { "id": "case", "type": "vscode", "url": "https://mirror.example/Gallery" },
        { "id": "wrong", "type": "npm", "url": "https://registry.example" },
        { "name": "No Id", "type": "vscode", "url": "https://no-id.example" },
        { "id": "Upper", "type": "vscode", "url": "https://upper.example" },
        { "id": "con", "type": "vscode", "url": "https://device.example" },
        { "id": "local", "type": "vscode", "url": "file:///tmp/gallery" },
        "Open VSX",
        { "id": "plain", "type": "vscode", "url": "http://gallery.example" },
        { "id": "loopback", "type": "vscode", "url": "http://127.0.0.1:8080" },
        { "id": "disguised", "type": "vscode", "url": "http://localhost@gallery.example" },
        { "id": "flag", "type": "vscode", "url": "https://flag.example", "enabled": "no" },
    ]);
    let (stores, problems) = merged(&product(), &user);
    assert_eq!(ids(stores.all().iter()), ["open-vsx", "mirror", "case", "loopback"], "a path differs by case, a host does not");
    let reported: Vec<(usize, &str)> = problems.iter().map(|problem| (problem.index, problem.message.as_str())).collect();
    let id = "A store is ignored: its id must be lower-case letters, digits and '-', and not a device name.";
    let url = "its URL must start with https://, or with http:// for localhost.";
    assert_eq!(
        reported,
        [
            (1, "The store 'mirror' is listed more than once; only the first entry is used.".to_owned()),
            (2, "The store 'same' has the URL of the store 'open-vsx'; only the first entry is used.".to_owned()),
            (4, "The store 'wrong' is ignored: its type must be \"vscode\".".to_owned()),
            (5, id.to_owned()),
            (6, id.to_owned()),
            (7, id.to_owned()),
            (8, format!("The store 'local' is ignored: {url}")),
            (9, id.to_owned()),
            (10, format!("The store 'plain' is ignored: {url}")),
            (12, format!("The store 'disguised' is ignored: {url}")),
            (13, "The store 'flag' is ignored: its enabled must be true or false.".to_owned()),
        ]
        .iter()
        .map(|(index, message)| (*index, message.as_str()))
        .collect::<Vec<_>>()
    );
}

/// Owner decision 1: Open VSX alone, enabled, in both copies of the default.
#[test]
fn the_product_stores_are_the_setting_default() {
    let product: Value = serde_json::from_str(include_str!("../../../../../port/product.json")).unwrap();
    let registry = config::registry::Registry::core();
    let property = registry.property(SETTING).expect("extensions.stores is registered");
    assert_eq!(property.schema["default"], product["extensionStores"]);
    let (stores, problems) = Stores::from_settings(&StoreSettings { product: Some(&product["extensionStores"]), ..StoreSettings::default() }, VERSION);
    assert!(problems.is_empty());
    assert_eq!(ids(stores.enabled()), ["open-vsx"]);
    assert_eq!(stores.get("open-vsx").unwrap().origin, Origin::Product);
    assert_eq!(stores.get("open-vsx").unwrap().verify, Verify::Gallery);
}

#[test]
fn a_store_url_is_https_or_http_on_the_loopback_host() {
    for url in ["https://open-vsx.org/vscode/gallery", "HTTPS://gallery.example", "http://localhost", "http://127.0.0.1:8080/x", "http://[::1]:8080"] {
        assert!(is_store_url(url), "{url}");
    }
    for url in ["http://example.org", "http://127.0.0.2", "http://localhost.example.org", "http://localhost@example.org", "http://user@localhost:1", "https://user:secret@gallery.example", "https://a.example\\@b.example/x", "http://::1/", "file:///tmp", "https://", "https:// example.org", "example.org", ""] {
        assert!(!is_store_url(url), "{url}");
    }
}

/// A product store the user changed keeps the product's later changes to the fields the user did not name, and keeps
/// its place first unless the user's entry puts it after an added store.
#[test]
fn a_product_store_merges_with_the_user_entry_of_its_id() {
    let user = json!([{ "id": "mirror", "type": "vscode", "url": "https://mirror.example" }, { "id": "open-vsx", "enabled": false }]);
    let later_product = json!([{ "id": "open-vsx", "name": "Open VSX (EU)", "type": "vscode", "url": "https://eu.open-vsx.org/vscode/gallery" }]);
    let (stores, problems) = merged(&later_product, &user);
    assert!(problems.is_empty());
    assert_eq!(ids(stores.all().iter()), ["mirror", "open-vsx"], "the user's entry places the product store");
    let open_vsx = stores.get("open-vsx").unwrap();
    assert_eq!((open_vsx.name.as_str(), open_vsx.url.as_str(), open_vsx.enabled, open_vsx.origin), ("Open VSX (EU)", "https://eu.open-vsx.org/vscode/gallery", false, Origin::Product));
    let (stores, _) = merged(&later_product, &json!([{ "id": "mirror", "type": "vscode", "url": "https://mirror.example" }]));
    assert_eq!(ids(stores.all().iter()), ["open-vsx", "mirror"], "an untouched product store comes first");
    let (stores, _) = merged(&product(), &json!([{ "id": "open-vsx", "url": "https://elsewhere.example/gallery" }]));
    assert_eq!(stores.get("open-vsx").unwrap().origin, Origin::User, "a URL of the user's makes the store the user's");
}

/// The fields a later build adds are ignored; a value this build cannot honor never installs with less.
#[test]
fn an_unknown_field_is_ignored_and_an_unknown_check_turns_the_store_off() {
    let user = json!([
        { "id": "mirror", "type": "vscode", "url": "https://mirror.example", "priority": 3, "sha256": true },
        { "id": "open-vsx", "verify": { "key": "-----BEGIN PUBLIC KEY-----" } },
        { "id": "keyed", "type": "vscode", "url": "https://keyed.example", "verify": { "key": "k" } },
        { "id": "future", "type": "github-releases", "url": "https://github.com/owner" },
    ]);
    let (stores, problems) = merged(&product(), &user);
    assert_eq!(ids(stores.all().iter()), ["mirror", "open-vsx"]);
    assert!(stores.get("mirror").unwrap().enabled);
    assert!(!stores.get("open-vsx").unwrap().enabled);
    let reported: Vec<(usize, &str)> = problems.iter().map(|problem| (problem.index, problem.message.as_str())).collect();
    assert_eq!(
        reported,
        [
            (1, "The store 'open-vsx' is turned off: its verify must be \"gallery\" or \"none\"."),
            (2, "The store 'keyed' is ignored: its verify must be \"gallery\" or \"none\"."),
            (3, "The store 'future' is ignored: its type must be \"vscode\"."),
        ]
    );
}

/// The `ExtensionStores` policy is the whole list; `extensions.gallery.serviceUrl` is one vscode store. Both lock it.
#[test]
fn a_policy_or_the_gallery_service_url_replaces_and_locks_the_list() {
    let user = json!([{ "id": "mirror", "type": "vscode", "url": "https://mirror.example" }]);
    let policy = json!([{ "id": "corp", "name": "Corp", "type": "vscode", "url": "https://gallery.corp.example" }]);
    let settings = StoreSettings { product: Some(&product()), user: Some(&user), policy: Some(&policy), service_url: Some(("https://other.example", true)) };
    let (stores, problems) = Stores::from_settings(&settings, VERSION);
    assert!(problems.is_empty(), "the user's entries are not read");
    assert_eq!(ids(stores.all().iter()), ["corp"]);
    assert_eq!((stores.lock(), stores.get("corp").unwrap().origin), (Some(Lock::Policy), Origin::Policy));
    let (stores, _) = Stores::from_settings(&StoreSettings { policy: None, service_url: Some(("https://marketplace.corp.example/_apis/public/gallery/", true)), ..settings }, VERSION);
    assert_eq!(ids(stores.all().iter()), ["marketplace-corp-example"]);
    let store = &stores.all()[0];
    assert_eq!((store.url.as_str(), store.name.as_str(), store.origin, stores.lock()), ("https://marketplace.corp.example/_apis/public/gallery", "marketplace.corp.example", Origin::Policy, Some(Lock::ServiceUrl)));
    let (stores, _) = Stores::from_settings(&StoreSettings { policy: None, service_url: Some(("https://marketplace.corp.example", false)), ..settings }, VERSION);
    assert_eq!((stores.all()[0].origin, stores.lock()), (Origin::User, Some(Lock::ServiceUrl)), "the user's own service URL is the user's store");
}

/// extensions.contribution.ts registers `extensions.gallery.serviceUrl` with `included: false`: no settings list holds
/// it, while the user's value and the `ExtensionGalleryServiceUrl` policy are still read.
#[test]
fn the_gallery_service_url_is_hidden_and_still_read() {
    let registry = config::registry::Registry::core();
    assert!(!registry.keys().iter().any(|key| key == SERVICE_URL_SETTING) && registry.excluded.contains_key(SERVICE_URL_SETTING));
    let user = temp("service-url");
    std::fs::write(user.join("settings.json"), json!({ SERVICE_URL_SETTING: "https://gallery.company.example" }).to_string()).unwrap();
    let mut settings = config::service::Settings::load(registry, user, None);
    let read = |settings: &config::service::Settings| {
        let (stores, _) = Stores::from_configuration(&settings.configuration, VERSION);
        (stores.all()[0].id.clone(), stores.all()[0].origin, stores.lock())
    };
    assert_eq!(read(&settings), ("gallery-company-example".to_owned(), Origin::User, Some(Lock::ServiceUrl)));
    settings.set_policy_values([("ExtensionGalleryServiceUrl".to_owned(), json!("https://gallery.policy.example"))].into());
    assert_eq!(read(&settings), ("gallery-policy-example".to_owned(), Origin::Policy, Some(Lock::ServiceUrl)));
}

#[test]
fn two_stores_with_the_same_publisher_name_give_two_trust_keys() {
    let (stores, _) = merged(&product(), &json!([{ "id": "mirror", "type": "vscode", "url": "https://Mirror.example:8443/gallery" }]));
    let key = |store: &str| GalleryExtension { publisher: "RedHat".into(), publisher_authority: stores.get(store).unwrap().publisher_authority(), ..GalleryExtension::default() }.publisher_trust_key();
    assert_eq!(key("open-vsx"), "redhat", "the product's store keeps upstream's bare key");
    assert_eq!(key("mirror"), "mirror.example:8443/redhat");
}

#[test]
fn add_store_ids_come_from_the_host_and_stay_unique() {
    assert_eq!(store_id_from_host("Gallery.Corp.example", |_| false), "gallery-corp-example");
    assert_eq!(store_id_from_host("open-vsx.org", |id| ["open-vsx-org", "open-vsx-org-2"].contains(&id)), "open-vsx-org-3");
    assert_eq!(store_id_from_host("con", |_| false), "store-con");
    assert_eq!(store_id_from_host("::1", |_| false), "1");
    assert!(is_store_id(&store_id_from_host(&"x.".repeat(80), |_| false)));
}

#[test]
fn a_download_never_leaves_its_store_folder() {
    let root = temp("download-location");
    let stores = Stores::new(vec![vscode_store("gallery", &closed_url())], VERSION);
    for version in ["1.0.0\\..\\..\\x", "1.0.0/../../x", "C:x", "1.0.0.", "1.0.0 ", "1.0\u{1}"] {
        let hostile = GalleryExtension { id: "a.b".into(), version: version.into(), target_platform: UNDEFINED, store: "gallery".into(), ..GalleryExtension::default() };
        let error = stores.download(&hostile, Operation::Install, &root, false).unwrap_err();
        assert_eq!(error.to_string(), format!("The store 'gallery' sent an invalid extension id or version: 'a.b-{}'.", version.to_lowercase()));
    }
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "nothing is written for a refused key");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn each_store_downloads_into_a_folder_of_its_own() {
    let root = temp("download-folders");
    let extension = |store: &str| GalleryExtension { id: "a.b".into(), version: "1.0.0".into(), target_platform: UNIVERSAL, store: store.into(), ..GalleryExtension::default() };
    assert_eq!(download_location(&extension("open-vsx"), &root).unwrap(), root.join("open-vsx/a.b-1.0.0-universal"));
    assert_eq!(download_location(&extension("mirror"), &root).unwrap(), root.join("mirror/a.b-1.0.0-universal"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_store_that_fails_leaves_the_others_standing() {
    let up = serve_gallery(entries(&["a.yaml"]));
    let stores = Stores::new(vec![vscode_store("down", &closed_url()), vscode_store("up", &up)], VERSION);
    let pages = stores.search(&QueryOptions { text: "yaml".into(), ..QueryOptions::default() });
    assert_eq!(pages.iter().map(|page| page.store.as_str()).collect::<Vec<_>>(), ["down", "up"]);
    assert!(pages[0].result.is_err());
    assert_eq!(pages[1].result.as_ref().unwrap().0.iter().map(|extension| extension.id.as_str()).collect::<Vec<_>>(), ["a.yaml"]);
    let found = stores.get_extensions(&[info("a.yaml")], true).unwrap();
    assert_eq!(found.iter().map(|extension| (extension.id.as_str(), extension.store.as_str())).collect::<Vec<_>>(), [("a.yaml", "up")]);
    assert!(stores.get_extensions(&[info("a.missing")], true).unwrap_err().to_string().starts_with("down: "), "a missing id next to a failed store answers that store's error");
}

#[test]
fn ids_resolve_in_the_stores_in_their_order() {
    let (first, first_requests) = serve_logged_gallery(entries(&["a.html"]));
    let second = serve_gallery(entries(&["a.html", "a.toml"]));
    let stores = Stores::new(vec![vscode_store("first", &first), vscode_store("second", &second)], VERSION);
    assert_eq!(stores.installable_extension("a.html", None, false, None).unwrap().store, "first", "the first store that has the id answers");
    assert_eq!(stores.installable_extension("a.toml", None, false, None).unwrap().store, "second");
    first_requests.lock().unwrap().clear();
    assert_eq!(stores.installable_extension("a.html", None, false, Some("second")).unwrap().store, "second", "a requested store answers alone");
    assert!(first_requests.lock().unwrap().is_empty());
    let found = stores.get_extensions(&[info("a.toml"), info("a.html")], false).unwrap();
    assert_eq!(found.iter().map(|extension| (extension.id.as_str(), extension.store.as_str())).collect::<Vec<_>>(), [("a.toml", "second"), ("a.html", "first")]);
    assert_eq!(
        Stores::new(Vec::new(), VERSION).installable_extension("a.html", None, false, None).unwrap_err().to_string(),
        "The extension 'a.html' cannot be installed because no extension store is enabled. Enable one in Extensions: Manage Stores..."
    );
}

#[test]
fn updates_ask_only_the_store_an_extension_came_from() {
    let (first, first_requests) = serve_logged_gallery(entries(&["a.html", "a.toml"]));
    let (second, second_requests) = serve_logged_gallery(entries(&["a.html", "a.toml", "a.css"]));
    let mut off = vscode_store("off", &closed_url());
    off.enabled = false;
    let stores = Stores::new(vec![vscode_store("first", &first), vscode_store("second", &second), off], VERSION);
    let installed = [installed("a.html", Some("second")), installed("a.toml", None), installed("a.css", Some("off")), installed("a.js", Some("gone"))];
    let updates = stores.updates(&installed.iter().map(update_query).collect::<Vec<_>>()).unwrap();
    let found: Vec<(&str, &str)> = updates.iter().map(|extension| (extension.id.as_str(), extension.store.as_str())).collect();
    assert_eq!(found, [("a.html", "second"), ("a.toml", "first")]);
    assert!(!first_requests.lock().unwrap().iter().any(|body| body.contains("a.html")), "an extension of the second store is not asked of the first");
    assert!(!second_requests.lock().unwrap().iter().any(|body| body.contains("a.toml") || body.contains("a.css")));
}

/// A store answers only for the ids it was asked: its row for another store's extension is no update.
#[test]
fn a_store_cannot_update_an_extension_of_another_store() {
    let first = serve_gallery(entries(&["a.toml"]));
    let second = serve_gallery(vec![("a.html".into(), gallery_entry("a.html", &[], &[])), ("a.html".into(), gallery_entry("a.toml", &[], &[]))]);
    let stores = Stores::new(vec![vscode_store("first", &first), vscode_store("second", &second)], VERSION);
    let updates = stores.updates(&[update_query(&installed("a.html", Some("second"))), update_query(&installed("a.toml", Some("first")))]).unwrap();
    let found: Vec<(&str, &str)> = updates.iter().map(|extension| (extension.id.as_str(), extension.store.as_str())).collect();
    assert_eq!(found, [("a.html", "second"), ("a.toml", "first")]);
}

#[test]
fn a_renamed_store_keeps_its_extensions_updating() {
    let url = serve_gallery(entries(&["a.yaml"]));
    let before = json!([{ "id": "mirror", "name": "Mirror", "type": "vscode", "url": url }]);
    let after = json!([{ "id": "mirror", "name": "Company Mirror", "type": "vscode", "url": url }]);
    let installed = [installed("a.yaml", Some("mirror"))];
    for user in [before, after] {
        let (stores, _) = merged(&product(), &user);
        assert!(matches!(stores.installed_store(&installed[0]), InstalledStore::Enabled(store) if store.id == "mirror"));
        assert_eq!(stores.updates(&[update_query(&installed[0])]).unwrap().iter().map(|extension| extension.store.as_str()).collect::<Vec<_>>(), ["mirror"]);
    }
}

#[test]
fn an_install_comes_from_the_installed_store_else_the_requested_one() {
    let mut off = vscode_store("off", &closed_url());
    off.enabled = false;
    let stores = Stores::new(vec![vscode_store("first", &closed_url()), off], VERSION);
    assert_eq!(stores.install_store("a.b", Some(&installed("a.b", Some("first"))), Some("other")).unwrap().as_deref(), Some("first"));
    assert_eq!(stores.install_store("a.b", Some(&installed("a.b", None)), Some("first")).unwrap().as_deref(), Some("first"));
    assert_eq!(stores.install_store("a.b", None, None).unwrap(), None);
    assert_eq!(stores.install_store("a.b", Some(&installed("a.b", Some("off"))), None).unwrap_err().to_string(), "The extension 'a.b' cannot be installed because its store 'off' is disabled.");
    assert_eq!(stores.install_store("a.b", Some(&installed("a.b", Some("gone"))), None).unwrap_err().to_string(), "The extension 'a.b' cannot be installed because its store 'gone' was removed.");
    assert_eq!(stores.installable_extension("a.b", None, false, Some("gone")).unwrap_err().to_string(), "The extension 'a.b' cannot be installed because its store 'gone' was removed.");
    assert_eq!(stores.installable_extension("a.b", None, false, Some("off")).unwrap_err().to_string(), "The extension 'a.b' cannot be installed because its store 'off' is disabled.");
}

#[test]
fn each_store_is_asked_for_its_own_page() {
    let (first, first_requests) = serve_logged_gallery(entries(&["a.yaml"]));
    let (second, second_requests) = serve_logged_gallery(entries(&["b.yaml"]));
    let stores = Stores::new(vec![vscode_store("first", &first), vscode_store("second", &second)], VERSION);
    let pages = stores.search_pages(&[("second".into(), 3)], &QueryOptions { text: "yaml".into(), ..QueryOptions::default() });
    assert_eq!(pages.iter().map(|page| page.store.as_str()).collect::<Vec<_>>(), ["second"]);
    assert!(first_requests.lock().unwrap().is_empty());
    assert!(second_requests.lock().unwrap()[0].contains("\"pagenumber\":3"));
}

#[test]
fn an_earlier_store_error_wins_over_a_later_empty_answer() {
    let empty = serve_gallery(Vec::new());
    let stores = Stores::new(vec![vscode_store("down", &closed_url()), vscode_store("empty", &empty)], VERSION);
    assert!(stores.get_all_compatible_versions("a.b", None, false, None).is_err());
}

#[test]
fn a_probe_tells_whether_a_gallery_signs() {
    // The probe searches for "a", which the fake gallery answers with the extension named "a".
    let signed = serve_gallery(vec![("pub.a".into(), gallery_entry("pub.a", &[], &[]))]);
    let unsigned = serve_gallery(vec![("pub.a".into(), super::test_support::unsigned(gallery_entry("pub.a", &[], &[])))]);
    assert_eq!(Stores::probe(&signed, VERSION), Some(Probe { kind: StoreKind::VsCode, signs: true }));
    assert_eq!(Stores::probe(&unsigned, VERSION), Some(Probe { kind: StoreKind::VsCode, signs: false }));
    assert_eq!(Stores::probe(&closed_url(), VERSION), None);
}

/// Only a managed store is believed about a private extension and a verified domain.
#[test]
fn a_store_the_user_added_is_not_believed_about_its_publishers() {
    let mut entry = gallery_entry("a.yaml", &[], &[]);
    entry["publisher"]["domain"] = json!("https://microsoft.com");
    entry["publisher"]["isDomainVerified"] = json!(true);
    for version in entry["versions"].as_array_mut().unwrap() {
        version["properties"].as_array_mut().unwrap().push(json!({ "key": "PrivateMarketplace", "value": "true" }));
    }
    let url = serve_gallery(vec![("a.yaml".into(), entry)]);
    let user = Stores::new(vec![vscode_store("mirror", &url)], VERSION).get_extensions(&[info("a.yaml")], false).unwrap();
    assert_eq!((user[0].private, user[0].publisher_domain.clone()), (false, None));
    let policy = Stores::new(vec![Store { origin: Origin::Policy, ..vscode_store("corp", &url) }], VERSION).get_extensions(&[info("a.yaml")], false).unwrap();
    assert_eq!((policy[0].private, policy[0].publisher_domain.clone()), (true, Some(("https://microsoft.com".into(), true))));
}

/// `extensions.stores` and `extensions.gallery.serviceUrl` are application settings: a workspace or folder value of
/// either changes nothing, while the same value of the user's does.
#[test]
fn a_workspace_cannot_add_a_store_or_replace_the_gallery() {
    let model = |value: Value| config::model::parse_content(&value.to_string(), None, &config::model::ParseFilter::default()).model;
    let mirror = json!({ SETTING: [{ "id": "mirror", "type": "vscode", "url": "https://mirror.example" }], SERVICE_URL_SETTING: "https://gallery.company.example" });
    let mut configuration = config::configuration::Configuration::default();
    configuration.defaults = model(json!({ SETTING: product(), SERVICE_URL_SETTING: "" }));
    configuration.workspace = model(mirror.clone());
    configuration.folders = vec![(PathBuf::from("/folder"), model(mirror.clone()))];
    configuration.has_workspace = true;
    configuration.layers_changed();
    let (stores, _) = Stores::from_configuration(&configuration, VERSION);
    assert_eq!((ids(stores.all().iter()), stores.lock()), (vec!["open-vsx"], None));
    configuration.local_user = model(mirror);
    configuration.layers_changed();
    let (stores, _) = Stores::from_configuration(&configuration, VERSION);
    assert_eq!((ids(stores.all().iter()), stores.lock()), (vec!["gallery-company-example"], Some(Lock::ServiceUrl)));
}
