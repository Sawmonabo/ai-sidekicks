//! A managed account follows the terminal's plugin choices and hook approvals. File copies
//! are confined to the account. Codex installs the selected versions and reconciles remote apps.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value, json};
use sidekicks_platforms::{ConditionalWrite, HeldFolder};
use sidekicks_provider::driver::plugin::inventory::{child, metadata};
use sidekicks_provider::driver::plugin::plugin_failure;
use sidekicks_provider::driver::session_pack::MARKETPLACE_PREFIX;
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use tokio_util::sync::CancellationToken;
use toml_edit::{DocumentMut, Item, Table, ser::ValueSerializer};

use super::{INSTALL_RECORD, MARKETPLACES, request};
use crate::app_server_protocol::{
    CONFIG_BATCH_WRITE_METHOD, MARKETPLACE_UPGRADE_METHOD, PLUGIN_LIST_METHOD,
    PLUGIN_RECONCILE_METHOD,
};
use crate::config_read::{
    CODEX_CONFIG_FILE_NAME, CodexConfigLayerSource, read_account_config, read_codex_config,
    read_codex_config_file,
};
use crate::privacy::LaunchSettings;
use crate::service::home::CodexHomeKind;
use crate::service::process::LaunchFolders;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests};

/// Only a local account copy may follow personal plugin choices.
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
    name.split_once(':')
        .is_some_and(|(id, _)| id.contains('@') && !account_setting(id))
}

async fn config(home: &Path) -> Result<Value, CodexError> {
    let settings = read_codex_config_file(&home.join(CODEX_CONFIG_FILE_NAME))
        .await
        .map_err(CodexError::ConfigUnreadable)?
        .map(|file| file.table)
        .unwrap_or_default();
    plugin_config(settings)
}

fn plugin_config(settings: toml::Table) -> Result<Value, CodexError> {
    let settings: toml::Table = settings
        .into_iter()
        .filter(|(key, _)| matches!(key.as_str(), "plugins" | "marketplaces" | "hooks"))
        .collect();
    serde_json::to_value(settings).map_err(|error| CodexError::Transport {
        detail: "Couldn't read Codex's plugin settings.".to_owned(),
        cause: Some(Box::new(error)),
    })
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
    Ok(pinned_settings(&home.join(MARKETPLACES), shared))
}

fn invalid_plugin_input() -> CodexError {
    CodexError::Transport {
        detail: "Couldn't read Codex's plugin settings.".to_owned(),
        cause: None,
    }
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
pub(super) async fn revision(home: &Path) -> Result<Option<u64>, CodexError> {
    let settings = config(home).await?;
    let settings = read_within_ceiling(&home.join(MARKETPLACES), move |root| {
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

/// Pins marketplaces on the disk of the original service selection. A guest
/// publication uses only the running channel that supplied its settings.
pub(crate) async fn prepare(
    service: &Arc<CodexService>,
    settings: &LaunchSettings,
) -> Result<(), CodexError> {
    if settings.plugins.is_none() {
        return Ok(());
    }
    let personal_home = service.launch_personal_home();
    let check = service.launch_check().ok_or_else(invalid_plugin_input)?;
    if !managed(service, &personal_home)
        || check.is_withdrawn()
        || service.selected_home_path(&check.folders).is_none()
    {
        return Err(invalid_plugin_input());
    }
    if let Some(guest) = &service.dependencies().guest {
        service.verify_plugin_home().await?;
        service.check_personal_home()?;
        LaunchSettings::in_guest(service, &personal_home, guest, Some(settings)).await?;
        return Ok(());
    }
    let home = &service.home().codex_home;
    let selected = check.folders.clone();
    let parent = read_within_ceiling(home, move |folder| open_selected(folder, &selected))
        .await
        .map_err(|error| CodexError::Transport {
            detail: "Couldn't open this account's plugin folder.".to_owned(),
            cause: Some(Box::new(error)),
        })?;
    let owner = Arc::clone(service);
    prepare_on_disk(
        home,
        parent,
        settings,
        &service.dependencies().data_folder,
        &personal_home,
        move |_, _| {
            check.folders.verify_entry()?;
            if check.is_withdrawn() || owner.personal_home_changed() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        },
    )
    .await
}

/// Update the selected entries, preserving private marketplace and hook state.
/// A malformed file or changed directory never authorizes replacement.
pub(crate) async fn prepare_on_disk(
    home: &Path,
    parent: HeldFolder,
    input: &LaunchSettings,
    data: &Path,
    personal_home: &Path,
    verify: impl Fn(&HeldFolder, &Path) -> io::Result<()> + Send + 'static,
) -> Result<(), CodexError> {
    let path = home.join(CODEX_CONFIG_FILE_NAME);
    let personal = input.plugins.as_ref().ok_or_else(invalid_plugin_input)?;
    let (parent, file) = read_account_config(&path, parent)
        .await
        .map_err(CodexError::ConfigUnreadable)?;
    let (settings, original) = match file {
        Some(file) => (file.table, Some(file.snapshot)),
        None => (toml::Table::new(), None),
    };
    let mut account = plugin_config(settings)?;
    let before = account.clone();
    follow(&mut account, personal);
    if before == account {
        return Ok(());
    }
    // A parser error can include the person's configuration.
    let invalid = || CodexError::Transport {
        detail: "Couldn't prepare this account's plugin settings.".to_owned(),
        cause: None,
    };
    let text = match &original {
        Some(file) => std::str::from_utf8(&file.bytes).map_err(|_| invalid())?,
        None => "",
    };
    let mut document = text
        .parse::<DocumentMut>()
        .map_err(|_invalid_toml| invalid())?;
    for section in ["plugins", "marketplaces"] {
        if before[section] != account[section] {
            let value = account[section]
                .serialize(ValueSerializer::new())
                .map_err(|_invalid_toml| invalid())?;
            document.insert(section, Item::Value(value));
        }
    }
    if before["hooks"]["state"] != account["hooks"]["state"] {
        let hooks = document
            .entry("hooks")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(invalid)?;
        let state = account["hooks"]["state"]
            .serialize(ValueSerializer::new())
            .map_err(|_invalid_toml| invalid())?;
        hooks.insert("state", Item::Value(state));
    }
    let current_source = input
        .publication_check(data, personal_home)
        .await
        .map_err(|error| CodexError::Driver(crate::lifecycle::internal(error)))?;
    let home = home.to_owned();
    let cancelled = CancellationToken::new();
    let _withdraw = cancelled.clone().drop_guard();
    let rendered = document.to_string();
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
        detail: "Couldn't save this account's plugin settings.".to_owned(),
        cause: Some(Box::new(error)),
    })
}

// Read the account layer and version from this very service, including in a
// distribution. No host filesystem access is needed to decide whether to edit it.
async fn update(connection: CodexRequests<'_>, personal: &Value) -> Result<bool, CodexError> {
    let layer = read_codex_config::<Value>(connection, None, true)
        .await?
        .layers
        .unwrap_or_default()
        .into_iter()
        .find(|layer| layer.name.kind == CodexConfigLayerSource::USER_KIND);
    let (before, version) = layer.map_or_else(
        || (json!({}), None),
        |layer| (layer.config, Some(layer.version)),
    );
    let mut after = before.clone();
    follow(&mut after, personal);
    let edits: Vec<_> = [
        ("plugins", "/plugins"),
        ("marketplaces", "/marketplaces"),
        ("hooks.state", "/hooks/state"),
    ]
    .into_iter()
    .filter(|(_, key)| before.pointer(key) != after.pointer(key))
    .map(|(key, path)| json!({"keyPath":key,"value":after.pointer(path),"mergeStrategy":"replace"}))
    .collect();
    if edits.is_empty()
        && [personal, &before].iter().all(|settings| {
            settings["plugins"].as_object().is_none_or(|plugins| {
                plugins.keys().all(|name| {
                    name.rsplit_once('@')
                        .is_some_and(|(_, market)| market.starts_with(MARKETPLACE_PREFIX))
                })
            }) && settings["marketplaces"]
                .as_object()
                .is_none_or(Map::is_empty)
        })
    {
        return Ok(false);
    }
    if !edits.is_empty() {
        connection
            .request(
                CONFIG_BATCH_WRITE_METHOD,
                &json!({
                    "edits":edits,"expectedVersion":version,"reloadUserConfig":true
                }),
            )
            .await?;
    }
    Ok(true)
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

/// Loads the installed plugins before the first thread and after terminal changes. Codex
/// fetches its own remote installations. Only local markets need the forced list.
pub(crate) async fn refresh(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    settings: &LaunchSettings,
) -> Result<(), CodexError> {
    let Some(personal) = &settings.plugins else {
        return Ok(());
    };
    // An empty local pair has no layer to update or plugin list to reconcile.
    // Missing and unreadable are distinct. Never inspect a guest via a host name.
    if personal.as_object().is_some_and(Map::is_empty)
        && service.dependencies().guest.is_none()
        && !has_native_config(service).await?
    {
        return service.check_personal_connection(connection);
    }
    let guards = [service.plugin_withdrawal()];
    let connection = CodexRequests::for_plugins(connection, service, settings, &guards);
    if !update(connection, personal).await? {
        return Ok(());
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
    Ok(())
}
