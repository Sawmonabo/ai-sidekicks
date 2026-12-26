//! A managed account follows the terminal's plugin choices and hook approvals. File copies
//! are confined to the account. Codex installs the selected versions and reconciles remote apps.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value, json};
use sidekicks_provider::driver::plugin::inventory::{child, metadata};
use sidekicks_provider::driver::plugin::plugin_failure;
use sidekicks_provider::driver::session_pack::MARKETPLACE_PREFIX;
use sidekicks_std::file::atomic_write::write_file_atomically;
use toml_edit::{DocumentMut, Item, Table, ser::ValueSerializer};

use super::{INSTALL_RECORD, MARKETPLACES, request};
use crate::app_server_protocol::{
    CONFIG_BATCH_WRITE_METHOD, MARKETPLACE_UPGRADE_METHOD, PLUGIN_LIST_METHOD,
    PLUGIN_RECONCILE_METHOD,
};
use crate::config_read::{
    CODEX_CONFIG_FILE_NAME, CodexConfigLayerSource, read_codex_config, read_codex_config_file,
};
use crate::service::home::CodexHomeKind;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

fn managed(service: &CodexService, personal: &Path) -> bool {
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
        .unwrap_or_default();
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

async fn pinned_settings(home: &Path) -> Result<Value, CodexError> {
    let mut settings = config(home).await?;
    let root = home.join(MARKETPLACES);
    tokio::task::spawn_blocking(move || {
        if let Some(markets) = settings
            .get_mut("marketplaces")
            .and_then(Value::as_object_mut)
        {
            for (name, market) in markets {
                let Some(folder) = child(&root, name) else {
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
    })
    .await
    .map_err(|error| CodexError::Transport {
        detail: "Couldn't read Codex's installed marketplaces.".to_owned(),
        cause: Some(Box::new(error)),
    })
}

/// Marketplace revisions count as changes, even where the original branch name stays the same.
pub(super) async fn revision(home: &Path) -> Result<Option<u64>, CodexError> {
    let settings = pinned_settings(home).await?;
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

/// Pins the account's marketplaces before Codex starts its automatic upgrades.
pub(crate) async fn prepare(
    service: &CodexService,
    personal_home: &Path,
) -> Result<(), CodexError> {
    if !managed(service, personal_home) {
        return Ok(());
    }
    let home = &service.home().codex_home;
    let mut account = config(home).await?;
    let before = account.clone();
    let personal = pinned_settings(personal_home).await?;
    follow(&mut account, &personal);
    if before == account {
        return Ok(());
    }
    let path = home.join(CODEX_CONFIG_FILE_NAME);
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(CodexError::Transport {
                detail: "Couldn't read this account's plugin settings.".to_owned(),
                cause: Some(Box::new(error)),
            });
        }
    };
    // A parser error can include the person's configuration.
    let invalid = || CodexError::Transport {
        detail: "Couldn't prepare this account's plugin settings.".to_owned(),
        cause: None,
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
    service.check_personal_home()?;
    write_file_atomically(&path, document.to_string(), 0o600)
        .await
        .map_err(|error| CodexError::Transport {
            detail: "Couldn't save this account's plugin settings.".to_owned(),
            cause: Some(Box::new(error)),
        })
}

async fn update(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    personal: &Value,
) -> Result<(), CodexError> {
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
    if !edits.is_empty() {
        service.check_personal_connection(connection)?;
        connection
            .request(
                CONFIG_BATCH_WRITE_METHOD,
                &json!({
                    "edits":edits,"expectedVersion":version,"reloadUserConfig":true
                }),
            )
            .await?;
    }
    Ok(())
}

async fn upgrade(
    service: &CodexService,
    connection: &CodexAppServerConnection,
) -> Result<(), CodexError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        service.check_personal_connection(connection)?;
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
    personal_home: &Path,
) -> Result<(), CodexError> {
    if !managed(service, personal_home) {
        return Ok(());
    }
    let personal = pinned_settings(personal_home).await?;
    let account = config(&service.home().codex_home).await?;
    if [&personal, &account].iter().all(|settings| {
        settings["plugins"].as_object().is_none_or(|plugins| {
            plugins.keys().all(|name| {
                name.rsplit_once('@')
                    .is_some_and(|(_, market)| market.starts_with(MARKETPLACE_PREFIX))
            })
        }) && settings["marketplaces"]
            .as_object()
            .is_none_or(Map::is_empty)
    }) {
        return Ok(());
    }
    service.check_personal_connection(connection)?;
    update(service, connection, &personal).await?;
    service.check_personal_connection(connection)?;
    let reconciliation: Value = request(connection, PLUGIN_RECONCILE_METHOD, json!({})).await?;
    upgrade(service, connection).await?;
    service.check_personal_connection(connection)?;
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
