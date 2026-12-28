//! Pin only the account's settings copy. Claude Code's own startup installs the declared
//! plugins in that account and its update command follows a changed install record.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::Path;

use serde_json::Value;
use sidekicks_contracts::plugin::{PluginOptionValues, PluginToken};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::inventory::metadata;
use sidekicks_provider::driver::plugin::{plugin_failure, token};
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::bounded_read::read_within_ceiling;

use super::command::{Commands, argument, guest_plugin_folder};
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::distribution::Request;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::session::settings_file::{read_claude_settings_file, read_claude_settings_json};

/// Claude Code's install record relative to the configuration folder.
pub(super) const INSTALLED: &str = "plugins/installed_plugins.json";

/// Carries the terminal revision in the copy of a git marketplace declaration. A plugin with
/// its own remote source has a different commit, which cannot pin its marketplace.
pub(crate) fn pin(settings: &Path, bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    let Some(home) = settings.parent() else {
        return Ok(bytes);
    };
    let Ok(mut document) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(bytes);
    };
    let Some(marketplaces) = document
        .get_mut("extraKnownMarketplaces")
        .and_then(Value::as_object_mut)
    else {
        return Ok(bytes);
    };
    let registered = metadata(home, "plugins/known_marketplaces.json");
    let installed = metadata(home, INSTALLED);
    let mut changed = false;
    for (name, marketplace) in marketplaces {
        if matches!(
            name.as_str(),
            "claude-plugins-official" | "anthropic-plugin-directory"
        ) {
            continue;
        }
        let Some(source) = marketplace.get_mut("source") else {
            continue;
        };
        if !matches!(source["source"].as_str(), Some("git" | "github")) {
            continue;
        }
        let Some(folder) = registered[name.as_str()]["installLocation"].as_str() else {
            continue;
        };
        let folder = Path::new(folder);
        // Keep the declared ref when finding a pin would wake another distribution.
        if UpdateSource::require_native_path(folder).is_err() {
            continue;
        }
        let manifest = metadata(folder, ".claude-plugin/marketplace.json");
        let revision = manifest["plugins"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["source"].is_string())
            .filter_map(|entry| {
                let id = format!("{}@{name}", entry["name"].as_str()?);
                installed["plugins"][id][0]["gitCommitSha"].as_str()
            })
            .find(|commit| {
                commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        if let Some(revision) = revision {
            source["ref"] = revision.into();
            changed = true;
        }
    }
    if changed {
        serde_json::to_vec(&document).map_err(io::Error::other)
    } else {
        Ok(bytes)
    }
}

async fn records(folder: &Path) -> Result<Value, DriverError> {
    let value = read_claude_settings_json(&folder.join(INSTALLED))
        .await
        .map_err(internal)?
        .transpose()
        .map_err(internal)?
        .unwrap_or_default();
    Ok(value)
}

/// Watches and confirmations must read the same terminal on its own disk.
pub(super) async fn revision(
    sources: &ClaudeSpawnSources,
    guest: Option<&GuestHome>,
    expected_native: Option<&Path>,
) -> Result<Option<u64>, DriverError> {
    if let Some(guest) = guest {
        return Request::PluginRevision(guest_plugin_folder(guest))
            .send(&sources.spawner, guest)
            .await;
    }
    let home = sources.plugin_folder();
    if expected_native.is_some_and(|selected| selected != home.as_path()) {
        return Err(plugin_failure(
            "The Claude Code folder changed. Refresh the catalog.",
        ));
    }
    local_revision(&home).await
}

/// Ignore settings unrelated to plugins and timestamps added by a background marketplace read.
/// A path outside the native installation or a failed read leaves the prior revision intact.
pub(crate) async fn local_revision(home: &Path) -> Result<Option<u64>, DriverError> {
    for file in [INSTALLED, CLAUDE_USER_SETTINGS_FILE] {
        read_within_ceiling(&home.join(file), UpdateSource::require_native_path)
            .await
            .map_err(internal)?;
    }
    let installed = records(home).await?;
    let settings = read_claude_settings_file(&home.join(CLAUDE_USER_SETTINGS_FILE))
        .await
        .map_err(internal)?
        .unwrap_or_default();
    let mut state = DefaultHasher::new();
    let mut active = false;
    for key in ["enabledPlugins", "extraKnownMarketplaces", "pluginConfigs"] {
        if let Some(value) = settings.get(key) {
            active = true;
            value.hash(&mut state);
        }
    }
    if let Some(plugins) = installed["plugins"].as_object() {
        for (id, entries) in plugins {
            active = true;
            id.hash(&mut state);
            for entry in entries.as_array().into_iter().flatten() {
                for key in ["installPath", "version", "gitCommitSha"] {
                    entry[key].hash(&mut state);
                }
            }
        }
    }
    Ok(active.then(|| state.finish()))
}

fn installation<'a>(records: &'a Value, id: &str) -> Option<&'a Value> {
    records["plugins"][id]
        .as_array()?
        .iter()
        .find(|entry| entry["scope"] == "user")
}

async fn apply(
    driver: &ClaudeDriver,
    account: &RegisteredAccount,
    guest: Option<&GuestHome>,
    terminal: &Value,
    enabled: &BTreeSet<String>,
    configured: Option<&(PluginToken, PluginOptionValues)>,
) -> Result<(), DriverError> {
    let Some(copy) = Commands::prepare_account(driver, account, guest).await? else {
        return Ok(());
    };
    let current = records(&copy.folder).await?;
    let mut missing = false;
    let mut updates = Vec::new();
    for id in enabled {
        if let Some(held) = installation(&current, id) {
            if let Some(source) = installation(terminal, id)
                && (held["version"] != source["version"]
                    || held["gitCommitSha"] != source["gitCommitSha"])
            {
                updates.push(token(id)?);
            }
        } else {
            missing = true;
        }
    }
    let removed = current["plugins"]
        .as_object()
        .into_iter()
        .flat_map(|plugins| plugins.keys())
        .filter(|id| {
            installation(&current, id).is_some()
                && !enabled.contains(*id)
                && installation(terminal, id).is_none()
        })
        .map(|id| token(id))
        .collect::<Result<Vec<_>, _>>()?;
    if !missing && updates.is_empty() && removed.is_empty() && configured.is_none() {
        return Ok(());
    }
    let commands = Commands::account(driver, copy).await?;
    if missing {
        commands.warm(driver, account).await?;
    }
    if !updates.is_empty() {
        let markets = updates
            .iter()
            .filter_map(|id| id.as_str().rsplit_once('@').map(|(_, market)| market))
            .collect::<BTreeSet<_>>();
        for name in markets {
            let name = token(name)?;
            commands
                .change(&[
                    "plugin",
                    "marketplace",
                    "update",
                    argument(&name)?,
                    "--json",
                ])
                .await?;
        }
        for id in updates {
            commands
                .change(&["plugin", "update", argument(&id)?, "--json"])
                .await?;
        }
    }
    for id in removed {
        commands
            .change(&[
                "plugin",
                "uninstall",
                argument(&id)?,
                "--keep-data",
                "--json",
            ])
            .await?;
    }
    if let Some((id, values)) = configured {
        commands.configure(id, values).await?;
    }
    Ok(())
}

/// Applies changes in each account separately, even if one account has a broken marketplace.
pub(super) async fn follow(
    driver: &ClaudeDriver,
    accounts: Vec<RegisteredAccount>,
    guest: Option<&GuestHome>,
    configured: Option<(PluginToken, PluginOptionValues)>,
) -> Result<(), DriverError> {
    if accounts.is_empty() {
        return Ok(());
    }
    let folder = driver.plugin_home(guest);
    let terminal = records(&folder).await?;
    let settings = read_claude_settings_file(&folder.join(CLAUDE_USER_SETTINGS_FILE))
        .await
        .map_err(internal)?;
    let enabled = settings
        .as_ref()
        .and_then(|settings| settings.get("enabledPlugins"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.as_bool() == Some(true))
        .map(|(id, _)| id.clone())
        .collect();
    let mut first_failure = None;
    for account in accounts {
        if let Err(error) = apply(
            driver,
            &account,
            guest,
            &terminal,
            &enabled,
            configured.as_ref(),
        )
        .await
        {
            tracing::warn!(%error,"Couldn't refresh Claude Code plugins for an account");
            first_failure.get_or_insert(error);
        }
    }
    first_failure.map_or(Ok(()), Err)
}
