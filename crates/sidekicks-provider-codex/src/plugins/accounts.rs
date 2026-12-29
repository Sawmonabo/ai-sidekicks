//! Shared Codex preferences and plugin selections on managed accounts. Stage changes
//! in the selected folder before launch. A running service edits its own user layer.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sidekicks_platforms::{ConditionalWrite, HeldFolder};
use sidekicks_provider::driver::plugin::inventory::{child, metadata};
use sidekicks_provider::driver::plugin::plugin_failure;
use sidekicks_provider::driver::session_pack::MARKETPLACE_PREFIX;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_store::database::stored_column::StoredJsonFault;
use tokio_util::sync::CancellationToken;
use toml_edit::{DocumentMut, Item, Table, TableLike, ser::ValueSerializer};

use super::{INSTALL_RECORD, MARKETPLACES, request};
use crate::app_server_protocol::{
    CONFIG_BATCH_WRITE_METHOD, MARKETPLACE_UPGRADE_METHOD, PLUGIN_LIST_METHOD,
    PLUGIN_RECONCILE_METHOD,
};
use crate::config_read::{
    CODEX_CONFIG_FILE_NAME, CodexConfigLayerSource, FeatureRequirements, invalid_toml,
    read_account_config, read_codex_config, read_codex_config_file, read_codex_requirements,
    read_feature_switches, replace_user_settings, unreadable_config_reply,
};
use crate::privacy::LaunchSettings;
use crate::rules::settings::guest_launch_settings;
use crate::service::home::CodexHomeKind;
use crate::service::process::LaunchFolders;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::toml_input::TomlInput;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests, unreadable_reply};

pub(crate) mod files;
mod policy;
mod preferences;

pub(crate) use preferences::Preferences;

const INVALID_PLUGIN_INPUT: &str = "Couldn't read Codex's plugin settings.";
const PREPARE_FAILURE: &str = "Couldn't prepare this account's Codex settings.";

/// Only a local account copy may follow personal choices.
pub(crate) fn managed(service: &CodexService, personal: &Path) -> bool {
    let home = service.home();
    // The mounted account home belongs to Windows. A guest sign-in or renewal may use its
    // credential store, but must never replace its plugin choices with the Linux terminal's.
    !service.uses_mounted_home()
        && home.codex_home != personal
        && matches!(
            home.kind,
            CodexHomeKind::Account(_) | CodexHomeKind::ApiKeyAccount(_) | CodexHomeKind::Switching
        )
}

/// A save belongs only to live copies on the same installation.
pub(super) fn running(
    registry: &CodexServiceRegistry,
    guest: Option<&GuestHome>,
) -> Vec<Arc<CodexService>> {
    registry
        .services()
        .into_iter()
        .filter(|service| {
            service.is_serving()
                && match (service.dependencies().guest.as_deref(), guest) {
                    (Some(home), Some(selection)) => home.shares_storage(selection),
                    (None, None) => true,
                    _ => false,
                }
                && managed(service, &service.launch_personal_home())
        })
        .collect()
}

/// Marketplaces whose plugins stay with the account that selected them.
pub(super) fn private_marketplace(name: &str) -> bool {
    name.starts_with(MARKETPLACE_PREFIX)
        || name.starts_with("workspace-shared-with-me")
        || matches!(
            name,
            "openai-curated-remote" | "created-by-me-remote" | "workspace-directory"
        )
}

fn account_setting(name: &str) -> bool {
    name.rsplit_once('@')
        .is_some_and(|(_, market)| private_marketplace(market))
}

fn table(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn hook_settings(config: &Value) -> Map<String, Value> {
    table(&config["hooks"]["state"])
}

fn shared_hook(name: &str) -> bool {
    name.split_once(':').is_some_and(|(id, _)| {
        id.contains('@') && !id.contains(['/', '\\']) && !account_setting(id)
    })
}

async fn config(home: &Path) -> Result<Value, CodexError> {
    let settings = read_codex_config_file(&home.join(CODEX_CONFIG_FILE_NAME))
        .await
        .map_err(CodexError::ConfigUnreadable)?
        .map_or_default(|file| file.table);
    plugin_config(settings)
}

fn plugin_config(settings: toml::Table) -> Result<Value, CodexError> {
    let settings: toml::Table = settings
        .into_iter()
        .filter(|(key, _)| matches!(key.as_str(), "plugins" | "marketplaces" | "hooks"))
        .collect();
    serde_json::to_value(settings).map_err(invalid_plugin_json)
}

/// Avoids starting account services where the terminal has no plugins to install.
pub(super) async fn has_plugins(home: &Path) -> Result<bool, CodexError> {
    let config = config(home).await?;
    Ok(config["plugins"]
        .as_object()
        .is_some_and(|values| !values.is_empty())
        || config["marketplaces"]
            .as_object()
            .is_some_and(|values| !values.is_empty()))
}

/// Prepare only the transferable entries on the disk holding the selected home.
/// A malformed section cannot stand in for an intentional empty listing.
pub(crate) fn shared_settings(home: &Path, config: toml::Table) -> Result<Value, CodexError> {
    let settings = plugin_config(config)?;
    for section in [
        settings.get("plugins"),
        settings.get("marketplaces"),
        settings["hooks"].get("state"),
    ]
    .into_iter()
    .flatten()
    {
        if !section
            .as_object()
            .is_some_and(|rows| rows.values().all(Value::is_object))
        {
            return Err(invalid_plugin_input());
        }
    }
    if settings
        .get("hooks")
        .is_some_and(|hooks| !hooks.is_object())
    {
        return Err(invalid_plugin_input());
    }
    let mut shared = json!({});
    follow(&mut shared, &settings);
    let root = home.join(MARKETPLACES);
    UpdateSource::require_native_path(&root)
        .map_err(|error| CodexError::transport_failure(INVALID_PLUGIN_INPUT, error))?;
    policy::select(pinned_settings(&root, shared))
}

fn invalid_plugin_input() -> CodexError {
    CodexError::Transport {
        detail: INVALID_PLUGIN_INPUT.to_owned(),
        cause: None,
    }
}

fn invalid_plugin_json(error: serde_json::Error) -> CodexError {
    CodexError::transport_failure(INVALID_PLUGIN_INPUT, StoredJsonFault::from(error))
}

fn pinned_settings(root: &Path, mut settings: Value) -> Value {
    if let Some(markets) = settings
        .get_mut("marketplaces")
        .and_then(Value::as_object_mut)
    {
        for (name, market) in markets {
            let Some(folder) = child(root, name) else {
                continue;
            };
            let installed = metadata(&folder, INSTALL_RECORD);
            if market["source"].is_string()
                && market["source"] == installed["source"]
                && let Some(revision) = installed["revision"].as_str()
            {
                market["ref"] = revision.into();
            }
        }
    }
    settings
}

/// Marketplace revisions count as changes, even where the original branch name stays the same.
pub(crate) async fn revision(home: &Path) -> Result<Option<u64>, CodexError> {
    read_within_ceiling(
        &home.join(CODEX_CONFIG_FILE_NAME),
        UpdateSource::require_native_path,
    )
    .await
    .map_err(|error| CodexError::transport_failure(INVALID_PLUGIN_INPUT, error))?;
    let settings = config(home).await?;
    let settings = read_within_ceiling(&home.join(MARKETPLACES), move |root| {
        UpdateSource::require_native_path(root)?;
        Ok(pinned_settings(root, settings))
    })
    .await
    .map_err(|error| CodexError::Transport {
        detail: "Couldn't read Codex's installed marketplaces.".to_owned(),
        cause: Some(Box::new(error)),
    })?;
    if settings["plugins"].is_null() && settings["marketplaces"].is_null() {
        return Ok(None);
    }
    let mut state = DefaultHasher::new();
    settings["plugins"].hash(&mut state);
    settings["marketplaces"].hash(&mut state);
    for (name, value) in hook_settings(&settings) {
        if shared_hook(&name) {
            name.hash(&mut state);
            value.hash(&mut state);
        }
    }
    Ok(Some(state.finish()))
}

fn follow(current: &mut Value, personal: &Value) {
    let mut plugins = table(&current["plugins"]);
    plugins.retain(|id, _| account_setting(id));
    plugins.extend(
        table(&personal["plugins"])
            .into_iter()
            .filter(|(id, _)| !account_setting(id)),
    );
    if !plugins.is_empty() || current.get("plugins").is_some() {
        current["plugins"] = Value::Object(plugins);
    }

    let mut marketplaces = table(&current["marketplaces"]);
    marketplaces.retain(|name, _| private_marketplace(name));
    marketplaces.extend(
        table(&personal["marketplaces"])
            .into_iter()
            .filter(|(name, _)| !private_marketplace(name)),
    );
    if !marketplaces.is_empty() || current.get("marketplaces").is_some() {
        current["marketplaces"] = Value::Object(marketplaces);
    }
    let mut hooks = hook_settings(current);
    hooks.retain(|name, _| !shared_hook(name));
    hooks.extend(
        hook_settings(personal)
            .into_iter()
            .filter(|(name, _)| shared_hook(name)),
    );
    if (!hooks.is_empty() || !current["hooks"]["state"].is_null())
        && (current["hooks"].is_null() || current["hooks"].is_object())
    {
        current["hooks"]["state"] = Value::Object(hooks);
    }
}

// Both publication paths take the same user-layer delta. Null is Codex's delete operation.
// Account-specific plugin rows and the rest of the hooks table never belong to a replacement.
fn changes(
    before: &Value,
    input: &LaunchSettings,
    with_plugins: bool,
) -> (BTreeMap<String, Value>, bool) {
    let mut changes = input.preferences.changes(before);
    let Some(plugins) = input.plugins.as_ref().filter(|_| with_plugins) else {
        return (changes, false);
    };
    let mut after = json!({});
    for key in ["plugins", "marketplaces", "hooks"] {
        if let Some(current) = before.get(key) {
            after[key] = current.clone();
        }
    }
    follow(&mut after, plugins);
    policy::retain_account_state(before, &mut after);
    let mut plugin_change = false;
    for (key, path) in [
        ("plugins", "/plugins"),
        ("marketplaces", "/marketplaces"),
        ("hooks.state", "/hooks/state"),
    ] {
        if let Some(value) = after.pointer(path)
            && before.pointer(path) != Some(value)
        {
            changes.insert(key.to_owned(), value.clone());
            plugin_change = true;
        }
    }
    (changes, plugin_change)
}

/// Codex follows config links when editing a plugin. Even a retained account
/// must have an absent file or a regular file with only this name.
pub(crate) fn has_account_config(parent: &HeldFolder, home: &Path) -> io::Result<bool> {
    Ok(parent
        .open_isolated_file(home, Path::new(CODEX_CONFIG_FILE_NAME))?
        .is_some())
}

fn open_selected(home: &Path, selected: &LaunchFolders) -> io::Result<HeldFolder> {
    selected.verify_entry()?;
    let held = HeldFolder::open(home)?;
    selected.verify_entry()?;
    Ok(held)
}

/// Check the selected native parent and its current child on the same worker.
pub(crate) async fn has_native_config(service: &CodexService) -> Result<bool, CodexError> {
    let check = service.launch_check().ok_or_else(invalid_plugin_input)?;
    if service.dependencies().guest.is_some()
        || service.selected_home_path(&check.folders).is_none()
    {
        return Err(invalid_plugin_input());
    }
    read_within_ceiling(&service.home().codex_home, move |home| {
        has_account_config(&open_selected(home, &check.folders)?, home)
    })
    .await
    .map_err(|error| CodexError::Driver(crate::lifecycle::internal(error)))
}

/// Live config edits belong to the running service. Its instruction and rule
/// files still need the same original-folder checks as a fresh launch.
#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) enum Publication {
    /// Stage config and the user's files before spawning the service.
    Launch,
    /// Refresh files only. The live service changes its own config.
    Files,
}

/// Prepares shared choices on the disk of the original service selection. A guest
/// publication uses only the running channel that supplied its settings.
pub(crate) async fn prepare(
    service: &Arc<CodexService>,
    settings: &LaunchSettings,
) -> Result<(), CodexError> {
    let owner = Arc::clone(service);
    publish(service, settings, Publication::Launch, None, move || {
        !owner.personal_home_changed()
    })
    .await
    .map(drop)
}

/// Refresh only the personal files for a retained service. Its
/// config has already been checked, and remains under that service's control.
pub(crate) async fn rejoin(
    service: &CodexService,
    settings: &LaunchSettings,
) -> Result<(), CodexError> {
    let selected = service.launch_personal_home();
    let homes = service.dependencies().personal_home.clone();
    publish(service, settings, Publication::Files, None, move || {
        homes.current() == selected
    })
    .await
    .map(drop)
}

// Only the versioned user-layer write needs to finish beside the file
// publication. Plugin reconciliation can call back into the service later.
struct LiveEdit<'a> {
    requests: CodexRequests<'a>,
    with_plugins: bool,
    reconcile: bool,
}

async fn publish(
    service: &CodexService,
    settings: &LaunchSettings,
    scope: Publication,
    edit: Option<LiveEdit<'_>>,
    admitted: impl Fn() -> bool + Send + 'static,
) -> Result<bool, CodexError> {
    let personal_home = service.launch_personal_home();
    if !managed(service, &personal_home) {
        return Ok(false);
    }
    let files = service.personal_files().ok_or_else(invalid_plugin_input)?;
    let mut generation = files.begin().await?;
    service.check_personal_home()?;
    let check = service.launch_check().ok_or_else(invalid_plugin_input)?;
    if check.is_withdrawn() || service.selected_home_path(&check.folders).is_none() {
        return Err(invalid_plugin_input());
    }
    let hooks = if let Some(guest) = &service.dependencies().guest {
        service.verify_plugin_home().await?;
        guest_launch_settings(service, &personal_home, guest, Some((settings, scope))).await?
    } else {
        let home = &service.home().codex_home;
        let selected = check.folders.clone();
        let parent = read_within_ceiling(home, move |folder| open_selected(folder, &selected))
            .await
            .map_err(|error| CodexError::Transport {
                detail: "Couldn't open this account's Codex folder.".to_owned(),
                cause: Some(Box::new(error)),
            })?;
        prepare_on_disk(
            home,
            parent,
            (settings, scope),
            &service.dependencies().data_folder,
            &personal_home,
            service.dependencies().personal_home.native_home(),
            move |_, _| {
                check.folders.verify_entry()?;
                if check.is_withdrawn() || !admitted() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            },
        )
        .await?
    };
    let synchronized = matches!(scope, Publication::Launch) || edit.is_some();
    let changed = if let Some(edit) = edit {
        update(service, edit, settings).await?
    } else {
        false
    };
    service.check_personal_home()?;
    generation.accept(settings, hooks, synchronized);
    Ok(changed)
}

/// Update the selected entries, preserving private marketplace and hook state.
/// A malformed file or changed directory never authorizes replacement.
pub(crate) async fn prepare_on_disk(
    home: &Path,
    parent: HeldFolder,
    input: (&LaunchSettings, Publication),
    data: &Path,
    personal_home: &Path,
    user_home: Option<&Path>,
    verify: impl Fn(&HeldFolder, &Path) -> io::Result<()> + Send + 'static,
) -> Result<files::HookFiles, CodexError> {
    let (parent, verify, hooks) = files::transfer(data, personal_home, home, parent, verify)
        .await
        .map_err(|error| CodexError::Driver(crate::lifecycle::internal(error)))?;
    let (input, scope) = input;
    if matches!(scope, Publication::Files)
        || (!input.preferences.is_selected() && input.plugins.is_none())
    {
        return Ok(hooks);
    }
    let path = home.join(CODEX_CONFIG_FILE_NAME);
    let (parent, file) = read_account_config(&path, parent)
        .await
        .map_err(CodexError::ConfigUnreadable)?;
    let (settings, original) = match file {
        Some(file) => (file.table, Some(file.snapshot)),
        None => (toml::Table::new(), None),
    };
    // A parser error can include the person's configuration.
    let invalid = || CodexError::Transport {
        detail: PREPARE_FAILURE.to_owned(),
        cause: None,
    };
    let selected: toml::Table = settings
        .into_iter()
        .filter(|(name, _)| {
            matches!(name.as_str(), "plugins" | "marketplaces" | "hooks")
                || input.preferences.includes_section(name)
        })
        .collect();
    let before = serde_json::to_value(selected).map_err(|error| {
        CodexError::transport_failure(PREPARE_FAILURE, StoredJsonFault::from(error))
    })?;
    let (edits, _) = changes(&before, input, !input.restrictions.no_plugins);
    if edits.is_empty() {
        return Ok(hooks);
    }
    let text = match &original {
        Some(file) => std::str::from_utf8(&file.bytes)
            .map_err(|error| CodexError::transport_failure(PREPARE_FAILURE, error))?,
        None => "",
    };
    let mut document = text.parse::<DocumentMut>().map_err(|error| {
        CodexError::transport_failure(PREPARE_FAILURE, invalid_toml(&path, text, error.span()))
    })?;
    for (path, value) in edits {
        let mut table: &mut dyn TableLike = document.as_table_mut();
        let mut name = path.as_str();
        while let Some((section, rest)) = name.split_once('.') {
            if !table.contains_key(section) {
                // TableLike::insert also handles a parent written inline.
                table.insert(section, Item::Table(Table::new()));
            }
            table = table
                .get_mut(section)
                .and_then(Item::as_table_like_mut)
                .ok_or_else(invalid)?;
            name = rest;
        }
        if value.is_null() {
            table.remove(name);
        } else {
            let value = TomlInput(&value)
                .serialize(ValueSerializer::new())
                .map_err(|error| {
                    // A custom serializer message can contain settings from this account.
                    let safe = if matches!(error, toml_edit::ser::Error::Custom(_)) {
                        toml_edit::ser::Error::Custom("invalid TOML value".to_owned())
                    } else {
                        error
                    };
                    CodexError::transport_failure(PREPARE_FAILURE, safe)
                })?;
            table.insert(name, Item::Value(value));
        }
    }
    let current_source = input
        .publication_check(data, personal_home, user_home)
        .await
        .map_err(|error| CodexError::Driver(crate::lifecycle::internal(error)))?;
    let home = home.to_owned();
    let cancelled = CancellationToken::new();
    let _withdraw = cancelled.clone().drop_guard();
    let rendered = document.to_string();
    if rendered.len() > sidekicks_platforms::wsl::MAX_FRAME_BYTES {
        return Err(invalid());
    }
    tokio::task::spawn_blocking(move || {
        let publication = match &original {
            Some(file) => ConditionalWrite::Replace(file.file()),
            None => ConditionalWrite::Create(0o600),
        };
        let current = || match &original {
            Some(file) => file.matches_isolated(&parent, &path),
            None => Ok(parent
                .open_isolated_file(&home, Path::new(CODEX_CONFIG_FILE_NAME))?
                .is_none()),
        };
        let ready = || {
            !cancelled.is_cancelled()
                && current_source()
                && verify(&parent, &home).is_ok()
                && !cancelled.is_cancelled()
        };
        write_and_flush_while(
            &path,
            rendered.as_bytes(),
            &parent,
            publication,
            current,
            ready,
        )
        .map_err(io::Error::other)?
        .map(|_| ())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|written| written)
    .map_err(|error| CodexError::Transport {
        detail: "Couldn't save this account's Codex settings.".to_owned(),
        cause: Some(Box::new(error)),
    })?;
    Ok(hooks)
}

// Read the account layer and version from this very service, including in a
// distribution. No host filesystem access is needed to decide whether to edit it.
async fn update(
    service: &CodexService,
    LiveEdit {
        requests: connection,
        with_plugins,
        reconcile,
    }: LiveEdit<'_>,
    settings: &LaunchSettings,
) -> Result<bool, CodexError> {
    let plugins = settings.plugins.as_ref().filter(|_| with_plugins);
    if (!settings.preferences.is_selected() && plugins.is_none())
        || (!settings.preferences.has_values()
            && plugins.and_then(Value::as_object).is_none_or(Map::is_empty)
            && service.dependencies().guest.is_none()
            && !has_native_config(service).await?)
    {
        return Ok(false);
    }
    let layer = read_codex_config::<serde::de::IgnoredAny>(connection, None, true)
        .await?
        .layers
        .unwrap_or_default()
        .into_iter()
        .find(|layer| layer.name.kind == CodexConfigLayerSource::USER_KIND);
    let before = layer.as_ref().map_or(&Value::Null, |layer| &layer.config);
    let (mut changes, plugin_change) = changes(before, settings, with_plugins);
    if changes.keys().any(|path| path.starts_with("features."))
        && let Some(pins) = read_codex_requirements::<FeatureRequirements>(connection).await?
    {
        settings.preferences.respect_pins(&mut changes, &pins);
    }
    if !changes.is_empty() {
        let user = layer
            .as_ref()
            .filter(|layer| layer.disabled_reason.is_none() && !layer.version.is_empty())
            .ok_or_else(unreadable_config_reply)?;
        // New sessions load the edited layer themselves. Reloading all running
        // threads here would also cancel unrelated MCP authorizations.
        replace_user_settings(connection, changes, Some(user.version.clone()), Some(false))
            .await
            .map_err(|mut error| {
                error.remove_private_detail(false);
                error
            })?
            .ok_or_else(|| unreadable_reply(CONFIG_BATCH_WRITE_METHOD))?;
    }
    Ok(plugin_change
        || (reconcile
            && with_plugins
            && settings
                .plugins
                .as_ref()
                .is_some_and(|personal| has_installations(personal) || has_installations(before))))
}

// Project packs have their own installer and reconciliation schedule.
fn has_installations(settings: &Value) -> bool {
    settings["plugins"].as_object().is_some_and(|plugins| {
        plugins.keys().any(|name| {
            name.rsplit_once('@')
                .is_none_or(|(_, market)| !market.starts_with(MARKETPLACE_PREFIX))
        })
    }) || settings["marketplaces"]
        .as_object()
        .is_some_and(|markets| !markets.is_empty())
}

async fn upgrade(connection: CodexRequests<'_>) -> Result<(), CodexError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let result: Result<Value, _> =
            request(connection, MARKETPLACE_UPGRADE_METHOD, json!({})).await;
        let reason = match &result {
            Ok(response) => response["errors"]
                .as_array()
                .and_then(|errors| errors.first())
                .and_then(|entry| entry["message"].as_str()),
            Err(CodexError::ProviderRequest { message, .. }) => Some(message.as_str()),
            Err(_) => None,
        };
        let Some(reason) = reason else {
            return result.map(|_| ());
        };
        if !(reason.contains("in flight") || reason.contains("in progress"))
            || tokio::time::Instant::now() >= deadline
        {
            return Err(CodexError::Driver(plugin_failure(reason)));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Update the account's shared choices before a thread and on personal edits.
/// Return whether this service can use the project pack. Even an explicit
/// personal opt-in cannot override the account's current managed requirements.
pub(crate) async fn refresh(
    service: &CodexService,
    socket: &CodexAppServerConnection,
    login: &CancellationToken,
    settings: &LaunchSettings,
    reconcile: bool,
    has_pack: bool,
) -> Result<bool, CodexError> {
    let guards = [service.plugin_withdrawal(), login];
    let connection = CodexRequests::for_plugins(socket, service, settings, &guards);
    let with_plugins = !service.effective_restrictions(settings)?.no_plugins;
    let edit = Some(LiveEdit {
        requests: connection,
        with_plugins,
        reconcile,
    });
    let selected = service.launch_personal_home();
    let homes = service.dependencies().personal_home.clone();
    let active = login.clone();
    let disconnected = socket.disconnected();
    let connected = disconnected.clone();
    let admitted =
        move || !active.is_cancelled() && !connected.is_cancelled() && homes.current() == selected;
    let refresh = tokio::select! {
        biased;
        () = login.cancelled() => return Err(invalid_plugin_input()),
        () = disconnected.cancelled() => return Err(invalid_plugin_input()),
        result = publish(service, settings, Publication::Files, edit, admitted) => result?,
    };
    if !with_plugins {
        return Ok(false);
    }
    if !refresh && !has_pack {
        return Ok(true);
    }
    // Query the effective account after the edit. Codex can run a plugin's
    // login from plugin/install without consulting this switch itself.
    let [allowed] = read_feature_switches(connection, None, ["plugins"]).await?;
    if allowed != Some(true) {
        return Ok(false);
    }
    if !refresh {
        return Ok(true);
    }
    let reconciliation: Value = request(connection, PLUGIN_RECONCILE_METHOD, json!({})).await?;
    upgrade(connection).await?;
    let listed: Value = request(
        connection,
        PLUGIN_LIST_METHOD,
        json!({
            "marketplaceKinds":["local"],"forceRefetch":true
        }),
    )
    .await?;
    if reconciliation["failedRemotePluginIds"]
        .as_array()
        .is_some_and(|failed| !failed.is_empty())
    {
        return Err(CodexError::Driver(plugin_failure(
            "Codex couldn't refresh all remote plugins.",
        )));
    }
    if let Some(message) = listed["marketplaceLoadErrors"][0]["message"].as_str() {
        return Err(CodexError::Driver(plugin_failure(message)));
    }
    Ok(true)
}
