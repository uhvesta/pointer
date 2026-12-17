//! The `Configuration` of platform/configuration/common/configurationModels.ts: the layers of one window and
//! the merged view `getValue` reads. The port has no remote or in-memory values, so those layers are empty and
//! left out; `to_data` still sends them as upstream's `toData` does.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::model::{Change, ConfigurationModel, compare, merge_changes};

#[derive(Clone, Debug, Default)]
pub struct Configuration {
    pub defaults: ConfigurationModel,
    /// `ApplicationConfiguration`: the default profile's application settings in a profile with its own settings.
    pub application: ConfigurationModel,
    pub local_user: ConfigurationModel,
    pub workspace: ConfigurationModel,
    /// Each workspace folder and its `.vscode` settings; a folder window has one.
    pub folders: Vec<(PathBuf, ConfigurationModel)>,
    /// `_layoutConfiguration` (1.151.0): the settings of the named layout active in the window, over user, workspace
    /// and folder settings. A write to it goes through `compare_and_update_layout`.
    pub layout: ConfigurationModel,
    /// The values policies force (`PolicyConfiguration`), over every other layer.
    pub policy: ConfigurationModel,
    /// `WorkbenchState` is not EMPTY: a folder or a workspace file is open, so the workspace layer counts.
    pub has_workspace: bool,
    /// `_workspaceConsolidatedConfiguration`, `_foldersConsolidatedConfigurations` and `overrideConfigurations`:
    /// the merged model per folder and language. A write to a layer field must call `layers_changed`.
    pub(crate) consolidated: RefCell<HashMap<FolderAndLanguage, ConfigurationModel>>,
    /// `context_keys`, dropped with the merged models.
    pub(crate) context_keys: RefCell<Option<Arc<HashMap<String, Value>>>>,
    /// Precomputed `config.*` context keys for `defaults` when all override layers are empty.
    pub(crate) default_context_keys: Option<Arc<HashMap<String, Value>>>,
}

type FolderAndLanguage = (Option<PathBuf>, Option<String>);

/// `IConfigurationOverrides`: a file the value is read for, and a language.
#[derive(Clone, Debug, Default)]
pub struct Overrides<'a> {
    pub resource: Option<&'a Path>,
    pub override_identifier: Option<&'a str>,
}

/// `IConfigurationValue`: what each layer holds for one key, as `inspect` reports it.
#[derive(Clone, Debug, Default)]
pub struct Inspected {
    pub value: Option<Value>,
    pub default_value: Option<Value>,
    pub policy_value: Option<Value>,
    pub application: Layer,
    pub user_local: Layer,
    pub workspace: Layer,
    pub workspace_folder: Layer,
    /// `layoutValue`: a named layout has no language specific values.
    pub layout: Layer,
}

/// One layer's value for a key, and its value inside the `[language]` block asked for.
#[derive(Clone, Debug, Default)]
pub struct Layer {
    pub value: Option<Value>,
    pub override_value: Option<Value>,
}

impl Configuration {
    /// `getValue(section, overrides)`.
    pub fn get_value(&self, section: Option<&str>, overrides: &Overrides) -> Option<Value> {
        let folder = self.folder_for(overrides.resource);
        if overrides.override_identifier.is_none()
            && self.application.keys.is_empty()
            && self.local_user.keys.is_empty()
            && self.workspace.keys.is_empty()
            && self.policy.keys.is_empty()
            && self.layout.keys.is_empty()
            && folder.and_then(|folder| self.folders.iter().find(|(path, _)| path == folder)).is_none_or(|(_, model)| model.keys.is_empty())
        {
            return self.defaults.get_value(section);
        }
        let key = (folder.map(Path::to_path_buf), overrides.override_identifier.map(str::to_string));
        let mut consolidated = self.consolidated.borrow_mut();
        consolidated.entry(key).or_insert_with(|| self.consolidated(overrides)).get_value(section)
    }

    /// Drops the merged models after a layer changed.
    pub fn layers_changed(&mut self) {
        self.consolidated.get_mut().clear();
        *self.context_keys.get_mut() = None;
    }

    /// contextKeyService.ts `ConfigAwareContextValuesContainer`: `config.<setting>` is the setting's value, one key per
    /// value that is not an object. Kept until a layer changes, and shared: the workbench asks for them several times a
    /// frame, and they are thousands.
    pub fn context_keys(&self) -> Arc<HashMap<String, Value>> {
        let empty_overrides = self.application.keys.is_empty() && self.local_user.keys.is_empty() && self.workspace.keys.is_empty() && self.policy.keys.is_empty() && self.layout.keys.is_empty();
        if empty_overrides && let Some(keys) = &self.default_context_keys {
            return keys.clone();
        }
        let mut cached = self.context_keys.borrow_mut();
        cached
            .get_or_insert_with(|| {
                let mut keys = HashMap::new();
                if empty_overrides {
                    insert_context_keys("config", &self.defaults.contents, &mut keys);
                } else {
                    let key = (None, None);
                    let mut consolidated = self.consolidated.borrow_mut();
                    let model = consolidated.entry(key).or_insert_with(|| self.consolidated(&Overrides::default()));
                    insert_context_keys("config", &model.contents, &mut keys);
                }
                Arc::new(keys)
            })
            .clone()
    }

    /// `inspect(key, overrides)`, the layers MainThreadConfiguration and `updateValue` decide a write target from.
    pub fn inspect(&self, key: &str, overrides: &Overrides) -> Inspected {
        let layer = |model: Option<&ConfigurationModel>| {
            let Some(model) = model else { return Layer::default() };
            let override_value = overrides.override_identifier.and_then(|identifier| model.get_override_value(Some(key), identifier));
            let value = match overrides.override_identifier {
                Some(identifier) => model.override_for(identifier).get_value(Some(key)),
                None => model.get_value(Some(key)),
            };
            Layer { value, override_value }
        };
        Inspected {
            value: self.get_value(Some(key), overrides),
            default_value: layer(Some(&self.defaults)).value,
            policy_value: self.policy.get_value(Some(key)),
            application: layer((!self.application.keys.is_empty()).then_some(&self.application)),
            user_local: layer(Some(&self.local_user)),
            workspace: layer(self.has_workspace.then_some(&self.workspace)),
            workspace_folder: layer(self.folder_model_for(overrides.resource)),
            layout: layer(Some(&self.layout)),
        }
    }

    /// `getConsolidatedConfigurationModel`: defaults, then application, user, workspace, the folder the resource is in and
    /// the active named layout, then the `[language]` block, then the policy values. Upstream merges the layout into the
    /// workspace model and again over a folder's (`getLayoutConfigurationBelowMemory`): it wins over both, and the
    /// memory layer over it, which the port has not.
    fn consolidated(&self, overrides: &Overrides) -> ConfigurationModel {
        let folder = self.folder_model_for(overrides.resource);
        let mut layers = Vec::with_capacity(5);
        if !self.application.keys.is_empty() {
            layers.push(self.application.clone());
        }
        if !self.local_user.keys.is_empty() {
            layers.push(self.local_user.clone());
        }
        if !self.workspace.keys.is_empty() {
            layers.push(self.workspace.clone());
        }
        if let Some(folder) = folder.filter(|folder| !folder.keys.is_empty()) {
            layers.push(folder.clone());
        }
        if !self.layout.keys.is_empty() {
            layers.push(self.layout.clone());
        }
        let merged = if layers.is_empty() { self.defaults.clone() } else { self.defaults.merge(&layers) };
        let mut merged = match overrides.override_identifier {
            Some(identifier) => merged.override_for(identifier),
            None => merged,
        };
        for key in &self.policy.keys {
            merged.set_value(key, self.policy.get_value(Some(key)).expect("a model key has a value"));
        }
        merged
    }

    /// `getFolderConfigurationModelForResource`: the model of the folder closest to the resource.
    fn folder_model_for(&self, resource: Option<&Path>) -> Option<&ConfigurationModel> {
        let folder = self.folder_for(resource)?;
        self.folders.iter().find(|(path, _)| path == folder).map(|(_, model)| model)
    }

    fn folder_for(&self, resource: Option<&Path>) -> Option<&Path> {
        let resource = resource?;
        self.folders.iter().map(|(folder, _)| folder.as_path()).filter(|folder| resource.starts_with(folder)).max_by_key(|folder| folder.components().count())
    }

    /// `compareAndUpdatePolicyConfiguration`.
    pub fn compare_and_update_policy(&mut self, policy: ConfigurationModel) -> Change {
        let change = compare(Some(&self.policy), Some(&policy));
        if !change.keys.is_empty() {
            self.policy = policy;
            self.layers_changed();
        }
        change
    }

    /// `compareAndUpdateApplicationConfiguration`. The change compares the raw files, so a model parsed with other
    /// scopes or exclusions from the same file is taken even when it reports no change.
    pub fn compare_and_update_application(&mut self, application: ConfigurationModel) -> Change {
        let change = compare(Some(&self.application), Some(&application));
        self.application = application;
        self.layers_changed();
        change
    }

    /// `compareAndUpdateLocalUserConfiguration`.
    pub fn compare_and_update_local_user(&mut self, user: ConfigurationModel) -> Change {
        let change = compare(Some(&self.local_user), Some(&user));
        self.local_user = user;
        self.layers_changed();
        change
    }

    /// `compareAndUpdateFolderConfiguration`; in a folder window (`single_folder`) the folder model is also the
    /// workspace model, as `onWorkspaceFolderConfigurationChanged` does for WorkbenchState.FOLDER.
    pub fn compare_and_update_folder(&mut self, folder: &Path, folder_model: ConfigurationModel, single_folder: bool) -> Change {
        let Some((_, current)) = self.folders.iter_mut().find(|(path, _)| path == folder) else { return Change::default() };
        let folder_change = compare(Some(current), Some(&folder_model));
        if !folder_change.keys.is_empty() {
            *current = folder_model.clone();
            self.layers_changed();
        }
        if !single_folder {
            return folder_change;
        }
        merge_changes(&[folder_change, self.compare_and_update_workspace(folder_model)])
    }

    /// `compareAndUpdateWorkspaceConfiguration`.
    pub fn compare_and_update_workspace(&mut self, workspace: ConfigurationModel) -> Change {
        let change = compare(Some(&self.workspace), Some(&workspace));
        if !change.keys.is_empty() {
            self.workspace = workspace;
            self.layers_changed();
        }
        change
    }

    /// `compareAndUpdateLayoutConfiguration`.
    pub fn compare_and_update_layout(&mut self, layout: ConfigurationModel) -> Change {
        let change = compare(Some(&self.layout), Some(&layout));
        if !change.keys.is_empty() {
            self.layout = layout;
            self.layers_changed();
        }
        change
    }

    /// `toData()`: the `IConfigurationData` `$initializeConfiguration` and `$acceptConfigurationChanged` carry.
    pub fn to_data(&self) -> Value {
        let empty = ConfigurationModel::default().to_json();
        let folders: Vec<Value> = self.folders.iter().map(|(folder, model)| json!([file_uri(folder), model.to_json()])).collect();
        json!({
            "defaults": self.defaults.to_json(),
            "policy": self.policy.to_json(),
            "application": self.application.to_json(),
            "userLocal": self.local_user.to_json_with_raw(),
            "userRemote": empty,
            "workspace": self.workspace.to_json(),
            "folders": folders,
            "layout": self.layout.to_json(),
        })
    }
}

/// The settings below `prefix` as `prefix.<section>.<key>` context keys, one per value that is not an object.
pub(crate) fn insert_context_keys(prefix: &str, sections: &serde_json::Map<String, Value>, context: &mut HashMap<String, Value>) {
    for (key, value) in sections {
        let key = format!("{prefix}.{key}");
        match value {
            Value::Object(children) => insert_context_keys(&key, children, context),
            value => drop(context.insert(key, value.clone())),
        }
    }
}
/// `UriComponents` of a `file:` URI, as the extension host revives it.
fn file_uri(path: &Path) -> Value {
    json!({ "$mid": 1, "scheme": "file", "authority": "", "path": path.to_string_lossy(), "query": "", "fragment": "" })
}
