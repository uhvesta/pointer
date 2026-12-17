//! Extensions: Manage Stores... and the Filter > Store searches. Upstream has one gallery and no store UI; the port's
//! design is in port/notes.md "Extension stores". The pick lists every store (checked when enabled), the Remove Store
//! button of a store the user added drops it, and Add Store... asks a URL, probes which protocol answers it in the
//! background, asks a name and confirms before the store joins the setting. The setting keeps only the user's
//! difference from the product's stores, so a later product change still reaches the user.

use crate::nls::localize_key;
use exthost::stores::{Lock, Probe, SETTING, STORE_KEY, Store, Stores};
use gpui::{Context, PromptLevel, Window};
use serde_json::Value;

use super::Workbench;
use crate::commands::Outcome;
use crate::main_thread_quick_open::Owner;
use crate::notifications::Notification;
use crate::quick_input::{Button, Entry, Event, Item, Kind, QuickInput, Severity};

pub(crate) const MANAGE_STORES: &str = "workbench.extensions.action.manageStores";
pub(super) const SEARCH_BY_STORE: &str = "extensions.actions.searchByStore.";
const ADD_STORE: &str = "Add Store";

/// The Add Store input box at its step.
#[derive(Clone, Debug, PartialEq)]
pub enum AddStore {
    Url,
    Probing(String),
    Name { probe: Probe, url: String },
}

impl Workbench {
    pub(super) fn register_manage_stores_commands(&mut self) {
        self.commands.register(MANAGE_STORES, |workbench, _, window, cx| {
            workbench.show_manage_stores(window, cx);
            Outcome::done()
        });
    }

    /// The Filter > Store command of each store, by its id, those of `previous` dropped.
    pub(super) fn register_store_searches(&mut self, previous: &Stores) {
        for store in previous.all() {
            self.commands.unregister(&format!("{SEARCH_BY_STORE}{}", store.id));
        }
        for store in self.stores.enabled() {
            let filter = crate::extensions_model::store_filter(&store.name);
            self.commands.register(format!("{SEARCH_BY_STORE}{}", store.id), move |workbench, _, window, cx| {
                workbench.search_extensions(&filter, window, cx);
                Outcome::done()
            });
        }
    }

    fn show_manage_stores(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(lock) = self.stores.lock() {
            let message = match lock {
                Lock::Policy => "The extension stores are set by your organization's policy and cannot be changed.",
                Lock::ServiceUrl => "The extension store is set by extensions.gallery.serviceUrl and cannot be changed here.",
            };
            self.notify(Notification::new(crate::notifications::Severity::Info, message));
            return;
        }
        let product = self.store_layers().0;
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.can_select_many = true;
        input.title = Some("Manage Stores".into());
        input.placeholder = Some("Choose the stores to search and install from".into());
        input.custom_label = Some(format!("{ADD_STORE}..."));
        let remove = Button { codicon: Some("close".into()), tooltip: Some("Remove Store".into()), ..Button::default() };
        let items = self.stores.all().iter().enumerate().map(|(handle, store)| {
            let buttons = if is_listed(&product, &store.id) { Vec::new() } else { vec![remove.clone()] };
            Entry::Item(Item { buttons, description: Some(store.url.clone()), handle: handle as i64, label: store.name.clone(), pickable: true, picked: store.enabled, ..Item::default() })
        });
        input.set_items(items.collect());
        input.select_picked_items();
        let ids = self.stores.all().iter().map(|store| store.id.clone()).collect();
        let id = self.quick_inputs.add(input, Owner::ManageStores(ids));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    pub(crate) fn manage_stores_event(&mut self, id: i64, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Owner::ManageStores(ids)) = self.quick_inputs.owner(id) else { return };
        let ids = ids.clone();
        match event {
            Event::Accept(_) => {
                let selected = self.quick_inputs.get(id).map(QuickInput::selected_handles).unwrap_or_default();
                self.hide_quick_input_by_id(id, window, cx);
                let (product, mut entries) = self.store_layers();
                let mut changed = false;
                for (handle, store_id) in ids.iter().enumerate() {
                    let Some(store) = self.stores.get(store_id) else { continue };
                    let on = selected.contains(&(handle as i64));
                    if on != store.enabled {
                        set_enabled(&mut entries, &product, store_id, on);
                        changed = true;
                    }
                }
                if changed {
                    self.write_stores(entries, cx);
                }
            }
            Event::Custom => {
                self.hide_quick_input_by_id(id, window, cx);
                self.ask_store_url(window, cx);
            }
            Event::TriggerItemButton(handle, _, _) => {
                let Some(store_id) = ids.get(handle as usize).cloned() else { return };
                self.hide_quick_input_by_id(id, window, cx);
                self.remove_store(store_id, window, cx);
            }
            Event::Hide => self.quick_inputs.remove(id),
            _ => {}
        }
    }

    /// The product's entries of `extensions.stores` (its default) and the user's own entries, those the stores leave
    /// out included.
    fn store_layers(&self) -> (Vec<Value>, Vec<Value>) {
        let inspected = self.settings.lock().unwrap().configuration.inspect(SETTING, &config::configuration::Overrides::default());
        let entries = |value: Option<Value>| value.and_then(|value| value.as_array().cloned()).unwrap_or_default();
        (entries(inspected.default_value), entries(inspected.user_local.value.or(inspected.application.value)))
    }

    /// Writes the user's entries; none removes the setting, so the product's stores apply as they change.
    fn write_stores(&mut self, entries: Vec<Value>, cx: &mut Context<Self>) {
        let before = self.model_creation_options();
        let value = (!entries.is_empty()).then_some(Value::Array(entries));
        let written = self.settings.lock().unwrap().update_value(SETTING, value.as_ref(), config::service::Target::User, None, &[]);
        match written {
            Ok(change) => self.configuration_changed(&change, before, cx),
            Err(error) => self.notify_error(error),
        }
    }

    /// Remove Store: the extensions installed from it stay installed and no longer update, which a dialog says
    /// first.
    fn remove_store(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let installed = self.extensions.iter().filter(|extension| extension.description[STORE_KEY] == id.as_str()).count();
        if installed == 0 {
            return self.write_stores_without(&id, cx);
        }
        let name = self.stores.get(&id).map_or(id.clone(), |store| store.name.clone());
        let detail = match installed {
            1 => "1 extension of this profile installed from it stays installed and won't update.".to_owned(),
            count => format!("{count} extensions of this profile installed from it stay installed and won't update."),
        };
        let answer = crate::dialog::show_message_box(window, crate::dialog::InTests::Refuse, PromptLevel::Warning, &format!("Remove the store '{name}'?"), Some(&detail), &["Remove Store", &localize_key(Some("vs/platform/dialogs/common/dialogs#cancelButton"), "Cancel")], None, cx);
        cx.spawn(async move |workbench, cx| {
            if matches!(answer.await, Ok((0, _))) {
                let _ = workbench.update(cx, |workbench, cx| workbench.write_stores_without(&id, cx));
            }
        })
        .detach();
    }

    fn write_stores_without(&mut self, id: &str, cx: &mut Context<Self>) {
        let entries = self.store_layers().1.into_iter().filter(|entry| entry["id"] != id);
        self.write_stores(entries.collect(), cx);
    }

    fn ask_store_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.title = Some(ADD_STORE.into());
        input.placeholder = Some("https://".into());
        input.prompt = Some("The URL of a gallery that speaks the VS Code Marketplace protocol".into());
        let id = self.quick_inputs.add(input, Owner::AddStore(AddStore::Url));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    pub(crate) fn add_store_event(&mut self, id: i64, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Owner::AddStore(step)) = self.quick_inputs.owner(id) else { return };
        let step = step.clone();
        let value = self.quick_inputs.get(id).map(|input| input.input_box.value.trim().to_owned()).unwrap_or_default();
        match (event, step) {
            (Event::ChangeValue(typed), AddStore::Url | AddStore::Probing(_)) => {
                let message = (!typed.trim().is_empty()).then(|| store_url_error(&self.stores, typed.trim())).flatten();
                self.set_add_store_step(id, AddStore::Url, message);
            }
            (Event::ChangeValue(typed), AddStore::Name { probe, url }) => {
                let message = store_name_error(&self.stores, typed.trim());
                self.set_add_store_step(id, AddStore::Name { probe, url }, message);
            }
            (Event::Accept(_), AddStore::Url) if !value.is_empty() && store_url_error(&self.stores, &value).is_none() => {
                let url = value.trim_end_matches('/').to_owned();
                self.set_add_store_step(id, AddStore::Probing(url.clone()), None);
                self.probe_store(id, url, window, cx);
            }
            (Event::Accept(_), AddStore::Name { probe, url }) if store_name_error(&self.stores, &value).is_none() => {
                self.hide_quick_input_by_id(id, window, cx);
                let store = self.new_store(probe, url, value);
                self.confirm_store(store, window, cx);
            }
            (Event::Hide, _) => self.quick_inputs.remove(id),
            _ => return,
        }
        self.flush_quick_input_events(window, cx);
    }

    fn set_add_store_step(&mut self, id: i64, step: AddStore, message: Option<String>) {
        if let Some(input) = self.quick_inputs.get_mut(id) {
            input.busy = matches!(step, AddStore::Probing(_));
            input.severity = if message.is_some() { Severity::Error } else { Severity::Ignore };
            input.validation_message = message;
        }
        if let Some(Owner::AddStore(current)) = self.quick_inputs.owner_mut(id) {
            *current = step;
        }
    }

    /// The probe runs in the background; a URL typed meanwhile drops its answer.
    fn probe_store(&mut self, id: i64, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let probe = {
            let url = url.clone();
            cx.background_executor().spawn(async move { Stores::probe(&url, &crate::VERSION) })
        };
        cx.spawn_in(window, async move |workbench, cx| {
            let probe = probe.await;
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                if !matches!(workbench.quick_inputs.owner(id), Some(Owner::AddStore(AddStore::Probing(probing))) if *probing == url) {
                    return;
                }
                match probe {
                    Some(probe) => {
                        let name = unique_store_name(&workbench.stores, &url);
                        workbench.set_add_store_step(id, AddStore::Name { probe, url }, None);
                        if let Some(input) = workbench.quick_inputs.get_mut(id) {
                            input.prompt = Some("The name the Extensions view shows for the store".into());
                            input.placeholder = None;
                            input.set_value(name);
                        }
                    }
                    None => workbench.set_add_store_step(id, AddStore::Url, Some("No extension store answers at this URL.".into())),
                }
                workbench.flush_quick_input_events(window, cx);
            });
        })
        .detach();
    }

    /// The user's store at `url`: its id from the host, numbered past the ids in use; `verify` is `none` when the
    /// probe found no signature.
    fn new_store(&self, probe: Probe, url: String, name: String) -> Store {
        let (product, user) = self.store_layers();
        let host = exthost::stores::url_authority(&url).map_or("", |(host, _)| host);
        let id = exthost::stores::store_id_from_host(host, |id| self.stores.get(id).is_some() || is_listed(&product, id) || is_listed(&user, id));
        let verify = if probe.signs { probe.kind.default_verify() } else { exthost::stores::Verify::None };
        Store { id, name, kind: probe.kind, url, enabled: true, verify, origin: exthost::stores::Origin::User }
    }

    /// The confirmation before a store joins: what it can do, and for a store that signs nothing, the check that is
    /// lost.
    fn confirm_store(&mut self, store: Store, window: &mut Window, cx: &mut Context<Self>) {
        let message = format!("Extensions from '{}' run with your user rights. Only add stores you trust.", store.name);
        let detail = store.signing().is_none().then_some("This store does not sign its extensions: they install without a signature check, so a package changed on the way or on the store installs unnoticed.");
        let answer = crate::dialog::show_message_box(window, crate::dialog::InTests::Refuse, PromptLevel::Warning, &message, detail, &[ADD_STORE, &localize_key(Some("vs/platform/dialogs/common/dialogs#cancelButton"), "Cancel")], None, cx);
        cx.spawn(async move |workbench, cx| {
            if matches!(answer.await, Ok((0, _))) {
                let _ = workbench.update(cx, |workbench, cx| {
                    let mut entries = workbench.store_layers().1;
                    entries.push(store.to_value());
                    workbench.write_stores(entries, cx);
                });
            }
        })
        .detach();
    }
}

const URL_PROMPT: &str = "Type an https URL, or an http URL on localhost.";

/// Why `url` cannot be a new store: not https (or http on the loopback host), or a store has it.
fn store_url_error(stores: &Stores, url: &str) -> Option<String> {
    if !exthost::stores::is_store_url(url) {
        return Some(URL_PROMPT.into());
    }
    let url = url.trim_end_matches('/');
    stores.all().iter().find(|store| exthost::stores::same_url(&store.url, url)).map(|store| format!("The store '{}' has this URL.", store.name))
}

fn store_name_error(stores: &Stores, name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Type a name for the store.".into());
    }
    // `@store:"<name>"` cannot quote a name with a quote.
    if name.contains('"') {
        return Some("A store name cannot contain '\"'.".into());
    }
    stores.all().iter().find(|store| store.name.eq_ignore_ascii_case(name)).map(|store| format!("A store named '{}' exists.", store.name))
}

/// The URL's host, numbered when a store has that name.
fn unique_store_name(stores: &Stores, url: &str) -> String {
    let host = exthost::stores::url_authority(url).map_or("", |(host, _)| host);
    std::iter::once(host.to_owned()).chain((2..).map(|number| format!("{host} ({number})"))).find(|name| store_name_error(stores, name).is_none()).expect("an unused name")
}

fn is_listed(entries: &[Value], id: &str) -> bool {
    entries.iter().any(|entry| entry["id"] == id)
}

/// Turns the store `id` on or off in the user's `entries`: an entry the user added gets `enabled`; a product store
/// gets an entry only while it differs from the product, and the entry goes once it names nothing but the id.
fn set_enabled(entries: &mut Vec<Value>, product: &[Value], id: &str, enabled: bool) {
    let product_enabled = product.iter().find(|entry| entry["id"] == id).map(|entry| entry["enabled"].as_bool().unwrap_or(true));
    let index = match entries.iter().position(|entry| entry["id"] == id) {
        Some(index) => index,
        None => {
            entries.push(serde_json::json!({ "id": id }));
            entries.len() - 1
        }
    };
    let Some(entry) = entries[index].as_object_mut() else { return };
    if enabled == product_enabled.unwrap_or(true) {
        entry.remove("enabled");
    } else {
        entry.insert("enabled".into(), Value::Bool(enabled));
    }
    if product_enabled.is_some() && entry.len() == 1 {
        entries.remove(index);
    }
}

#[cfg(test)]
mod tests;
