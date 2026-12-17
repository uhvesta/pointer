use std::path::PathBuf;

use exthost::scan::{ScannedExtension, scan_extension};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("cli-process-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Fixture { root }
    }

    fn built_in(&self, name: &str) -> ScannedExtension {
        let folder = self.root.join("builtin").join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let manifest = serde_json::json!({ "name": name, "publisher": "vscode", "version": "1.0.0", "engines": { "vscode": "^1.0.0" } });
        std::fs::write(folder.join("package.json"), manifest.to_string()).unwrap();
        scan_extension(&folder, true).unwrap()
    }

    fn run(&self, args: &[&str], system: &[ScannedExtension]) -> anyhow::Result<String> {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let (parsed, _) = crate::argv::parse_and_validate(&args).unwrap();
        let mut out = Vec::new();
        super::run(&parsed, &self.root, &self.root, system, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn locate_extension_finds_a_built_in() {
    let fixture = Fixture::new("locate");
    let git = fixture.built_in("git");
    let located = fixture.run(&["--locate-extension", "vscode.git"], &[git]).unwrap();
    assert_eq!(located, format!("{}\n", fixture.root.join("builtin").join("git").display()));
}

#[test]
fn uninstall_extension_refuses_a_built_in() {
    let fixture = Fixture::new("uninstall-builtin");
    let git = fixture.built_in("git");
    let output = fixture.run(&["--uninstall-extension", "vscode.git"], &[git]).unwrap();
    assert_eq!(output, "Extension 'vscode.git' is a Built-in extension and cannot be uninstalled\n");
}

#[test]
fn install_source_alone_runs_in_the_cli_process() {
    let fixture = Fixture::new("install-source");
    let args = vec!["--install-source".to_string(), "setup".to_string()];
    assert!(super::handles(&crate::argv::parse_and_validate(&args).unwrap().0));
    assert_eq!(fixture.run(&["--install-source", "setup"], &[]).unwrap(), "");
}

#[test]
fn signature_verification_follows_the_user_setting() {
    let fixture = Fixture::new("verify-signature");
    let settings = fixture.root.join("settings.json");
    let verify = |settings: &std::path::Path| super::verify_signature(&super::default_profile_settings(settings));
    assert!(verify(&settings), "on without a settings file");
    std::fs::write(&settings, "{\n  // off for a private gallery\n  \"extensions.verifySignature\": false,\n}").unwrap();
    assert!(!verify(&settings));
    std::fs::write(&settings, "{ \"extensions.verifySignature\": \"no\" }").unwrap();
    assert!(verify(&settings), "a value that is not a boolean keeps it on");
}

/// cliProcessMain.ts reads the settings and the policies: the user's stores add to the product's, the
/// `ExtensionStores` policy replaces and locks them, `ExtensionGalleryServiceUrl` names the one store.
#[test]
fn the_command_line_reads_the_stores_of_the_settings_and_the_policies() {
    let registry = config::registry::Registry::core();
    let ids = |stores: &exthost::stores::Stores| stores.all().iter().map(|store| store.id.clone()).collect::<Vec<_>>();
    let settings = serde_json::json!({ "extensions.stores": [{ "id": "mine", "type": "vscode", "url": "https://mine.example" }] });
    let no_policy = config::model::ConfigurationModel::default();
    let stores = super::stores_of(&settings, &registry, &no_policy);
    assert_eq!((ids(&stores), stores.lock()), (vec!["open-vsx".to_owned(), "mine".to_owned()], None));

    let mut policy = config::model::ConfigurationModel::default();
    policy.set_value("extensions.stores", serde_json::json!([{ "id": "company", "type": "vscode", "url": "https://company.example" }]));
    let stores = super::stores_of(&settings, &registry, &policy);
    assert_eq!((ids(&stores), stores.lock()), (vec!["company".to_owned()], Some(exthost::stores::Lock::Policy)));

    let mut policy = config::model::ConfigurationModel::default();
    policy.set_value("extensions.gallery.serviceUrl", "https://gallery.company.example".into());
    let stores = super::stores_of(&settings, &registry, &policy);
    assert_eq!((ids(&stores), stores.lock()), (vec!["gallery-company-example".to_owned()], Some(exthost::stores::Lock::ServiceUrl)));
}
