//! Claude Code supplies the installed and available lists. Read manifests for the component
//! names and option schemas it omits. Never deserialize stored answers or server entries.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sidekicks_contracts::plugin::{
    PluginMarketplace, PluginOption, PluginOptionsResponse, PluginReadResponse, PluginSource,
    PluginSummary, PluginToken,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::mcp_server::read::McpPluginVerdict;
use sidekicks_provider::driver::plugin::inventory::{
    child, empty_items, hook, item, metadata, paths, read_files,
};
use sidekicks_provider::driver::plugin::{
    PluginRoot, PluginTarget, plugin_failure, plugin_revision, plugin_source, require_revision,
    token,
};
use sidekicks_provider::wsl::GuestHome;
use std::sync::Arc;

use super::command::{Commands, argument};
use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::plugin_list::read_plugin_verdict;

#[derive(Deserialize)]
struct Catalog {
    installed: Vec<Entry>,
    available: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
/// The installed fields of a plugin read from Claude Code's list.
pub(crate) struct Entry {
    /// Name and marketplace as accepted on the command line.
    #[serde(alias = "pluginId")]
    pub(crate) id: String,
    /// The settings file this installation belongs to, where reported.
    pub(crate) scope: Option<String>,
    install_path: Option<PathBuf>,
    read_from_folder: Option<PathBuf>,
    description: Option<String>,
    #[serde(default)]
    source: Value,
    #[serde(default)]
    errors: Value,
    /// Whether Claude Code loads this installation.
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    has_user_config: bool,
    #[serde(default, deserialize_with = "read_server_names")]
    mcp_servers: BTreeSet<String>,
}

// Credentials can appear in the server entries. Keep only the names and skip every value.
fn read_server_names<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<String>, D::Error> {
    struct ServerNames;

    impl<'de> Visitor<'de> for ServerNames {
        type Value = BTreeSet<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object of MCP servers")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut names = BTreeSet::new();
            while let Some((name, _)) = map.next_entry::<String, IgnoredAny>()? {
                names.insert(name);
            }
            Ok(names)
        }
    }

    deserializer.deserialize_map(ServerNames)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
/// A marketplace as listed by the person's provider.
pub(crate) struct Marketplace {
    /// The name used by plugin commands.
    pub(crate) name: String,
    install_location: Option<PathBuf>,
    /// The filesystem source of a directory or file marketplace.
    pub(crate) path: Option<PathBuf>,
    /// Claude Code's source kind.
    pub(crate) source: String,
    repo: Option<String>,
    url: Option<String>,
}

#[derive(Deserialize)]
struct Options {
    schema: Value,
    configured: BTreeSet<String>,
}

/// The summary of a plugin and its contents from the same installation.
pub(super) struct Row {
    pub(super) summary: PluginSummary,
    pub(super) details: PluginReadResponse,
    pub(super) root: Option<PluginRoot>,
}

/// Components grouped by installation, alongside all known marketplaces, including empty ones.
pub(super) struct Inventory {
    pub(super) target: PluginTarget,
    pub(super) rows: Vec<Row>,
    pub(super) marketplaces: Vec<PluginMarketplace>,
}

impl Inventory {
    pub(super) fn selected(
        self,
        id: &PluginToken,
        reviewed: &PluginToken,
    ) -> Result<Row, DriverError> {
        let row = self
            .rows
            .into_iter()
            .find(|row| &row.summary.id == id)
            .ok_or_else(|| plugin_failure("Claude Code no longer lists this plugin."))?;
        require_revision(reviewed, &row.summary.revision)?;
        Ok(row)
    }
}

fn option_schema(
    schema: &Value,
    configured: &BTreeSet<String>,
) -> Result<Vec<PluginOption>, DriverError> {
    schema
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| {
            let title = value["title"]
                .as_str()
                .and_then(|title| NonEmptyText::new(title.to_owned()))
                .or_else(|| NonEmptyText::new(name.clone()))
                .ok_or_else(|| plugin_failure("Claude Code returned an option with no name."))?;
            Ok(PluginOption {
                key: token(name)?,
                title,
                description: value["description"].as_str().unwrap_or_default().to_owned(),
                is_sensitive: value["sensitive"] == true,
                is_required: value["required"] == true,
                is_set: configured.contains(name),
            })
        })
        .collect()
}

/// Reads the names of configured options only. The CLI's starting inputs are ignored.
pub(super) async fn options(
    commands: &Commands<'_>,
    id: &PluginToken,
) -> Result<PluginOptionsResponse, DriverError> {
    let reply: Options = commands
        .read(&["plugin", "configure", argument(id)?, "--json"])
        .await?;
    Ok(PluginOptionsResponse {
        options: option_schema(&reply.schema, &reply.configured)?,
    })
}

fn read_source(
    entry: &Entry,
    marketplace: Option<&Marketplace>,
    name: &str,
    registry: &Value,
) -> Result<PluginSource, DriverError> {
    let commit = entry.source["sha"]
        .as_str()
        .or_else(|| registry["plugins"][&entry.id][0]["gitCommitSha"].as_str());
    let repository = entry.source["repo"]
        .as_str()
        .or_else(|| entry.source["url"].as_str())
        .or_else(|| {
            marketplace.and_then(|market| market.repo.as_deref().or(market.url.as_deref()))
        });
    plugin_source(name, repository, commit)
}

fn read_servers(folder: &Path, manifest: &Value, servers: &mut BTreeSet<String>) {
    let mut names = |value: &Value| {
        let definitions = value.get("mcpServers").unwrap_or(value);
        if let Some(entries) = definitions.as_object() {
            servers.extend(entries.keys().cloned());
        }
    };
    names(&manifest["mcpServers"]);
    for path in paths(&manifest["mcpServers"], ".mcp.json") {
        names(&metadata(folder, path));
    }
}

fn read_hooks(folder: &Path, manifest: &Value) -> Vec<sidekicks_contracts::plugin::PluginItem> {
    let mut items = Vec::new();
    let mut triggers = |value: &Value| {
        if let Some(events) = value.get("hooks").unwrap_or(value).as_object() {
            for (name, groups) in events {
                let count = groups
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|group| group["hooks"].as_array().map_or(1, Vec::len))
                    .sum::<usize>()
                    .max(1);
                items.extend(std::iter::repeat_n(hook(name), count).flatten());
            }
        }
    };
    triggers(&manifest["hooks"]);
    for path in paths(&manifest["hooks"], "hooks/hooks.json") {
        triggers(&metadata(folder, path));
    }
    items
}

fn read_entry(
    terminal: &PluginToken,
    entry: Entry,
    markets: &[Marketplace],
    registry: &Value,
) -> Result<Row, DriverError> {
    let (name, market) = entry
        .id
        .rsplit_once('@')
        .ok_or_else(|| plugin_failure("Claude Code returned an incomplete plugin id."))?;
    let marketplace = markets.iter().find(|candidate| candidate.name == market);
    let installed = entry.install_path.is_some();
    let folder = entry
        .read_from_folder
        .clone()
        .or_else(|| entry.install_path.clone())
        .or_else(|| {
            let folder = marketplace?.install_location.as_deref()?;
            child(folder, entry.source.as_str()?)
        });
    let manifest = folder
        .as_ref()
        .map_or_default(|folder| metadata(folder, ".claude-plugin/plugin.json"));
    let options = option_schema(&manifest["userConfig"], &BTreeSet::new())?;
    let load_error = read_plugin_verdict(&entry.errors).and_then(|verdict| match verdict {
        McpPluginVerdict::NotLoaded { reason } => {
            read_provider_words(&reason).and_then(|words| NonEmptyText::new(words.into_string()))
        }
        McpPluginVerdict::Unread => {
            NonEmptyText::new("Claude Code couldn't load this plugin.".to_owned())
        }
    });
    // An installed row is also available through the installed-only path. Its
    // revision must not depend on metadata supplied only by --available.
    let revision = plugin_revision((
        terminal,
        &entry.id,
        &entry.scope,
        &folder,
        &manifest,
        if installed {
            None
        } else {
            Some((&entry.source, marketplace))
        },
    ))?;
    let summary = PluginSummary {
        revision,
        provider: DESCRIPTOR.provider_id(),
        id: token(&entry.id)?,
        name: token(name)?,
        marketplace: token(market)?,
        display_name: NonEmptyText::new(name.to_owned())
            .ok_or_else(|| plugin_failure("Claude Code returned an empty plugin name."))?,
        description: entry
            .description
            .clone()
            .or_else(|| manifest["description"].as_str().map(str::to_owned))
            .unwrap_or_default(),
        installed,
        account_scoped: false,
        load_error,
        has_options: entry.has_user_config || !options.is_empty(),
    };
    let source = read_source(&entry, marketplace, market, registry)?;
    let mut items = empty_items();
    let mut servers = entry.mcp_servers;
    let root = folder
        .map(|folder| {
            if servers.is_empty() {
                read_servers(&folder, &manifest, &mut servers);
            }
            items.hooks = read_hooks(&folder, &manifest);
            read_files(&summary, &folder, &manifest, &mut items)
        })
        .filter(|_| installed && entry.enabled && summary.load_error.is_none());
    items.mcp_servers = servers.iter().filter_map(|name| item(name, None)).collect();
    Ok(Row {
        summary,
        details: PluginReadResponse {
            items,
            source,
            options,
            has_apps: false,
        },
        root,
    })
}

/// Uses the available list only while browsing, never as part of an installation refresh.
pub(super) async fn read(
    commands: &Commands<'_>,
    browse: bool,
    guest: Option<Arc<GuestHome>>,
) -> Result<Inventory, DriverError> {
    let (entries, markets) = if browse {
        let catalog: Catalog = commands
            .read(&["plugin", "list", "--json", "--available"])
            .await?;
        let mut markets: Vec<Marketplace> = commands
            .read(&["plugin", "marketplace", "list", "--json"])
            .await?;
        if let Some(guest) = &guest {
            for market in &mut markets {
                if let Some(folder) = market.install_location.as_mut() {
                    *folder = guest.host_path(folder);
                }
            }
        }
        (
            catalog
                .installed
                .into_iter()
                .chain(catalog.available)
                .collect::<Vec<_>>(),
            markets,
        )
    } else {
        (
            commands.read(&["plugin", "list", "--json"]).await?,
            Vec::new(),
        )
    };
    let folder = commands.folder.clone();
    let target = commands.target().await?;
    tokio::task::spawn_blocking(move || {
        let registry = metadata(&folder, "plugins/installed_plugins.json");
        let mut seen = BTreeMap::<String, usize>::new();
        let mut rows = Vec::<Row>::new();
        for mut entry in entries {
            if entry.id.ends_with("@skills-dir") || entry.id.ends_with("@inline") {
                continue;
            }
            if let Some(guest) = &guest {
                for path in [&mut entry.install_path, &mut entry.read_from_folder]
                    .into_iter()
                    .flatten()
                {
                    *path = guest.host_path(path);
                }
            }
            let index = seen.entry(entry.id.clone()).or_insert(rows.len());
            if let Some(previous) = rows.get_mut(*index) {
                // The same installed id can be listed in several scopes. Keep the loading
                // installation when one exists, and keep a failure over an available copy.
                if previous.root.is_none() && entry.install_path.is_some() {
                    let candidate = read_entry(&target.terminal, entry, &markets, &registry)?;
                    if candidate.root.is_some() || previous.summary.load_error.is_none() {
                        *previous = candidate;
                    }
                }
            } else {
                rows.push(read_entry(&target.terminal, entry, &markets, &registry)?);
            }
        }
        let marketplaces = markets
            .into_iter()
            .map(|market| {
                Ok(PluginMarketplace {
                    revision: plugin_revision((&target.terminal, &market))?,
                    name: token(&market.name)?,
                    removable: market.source != "claudeai"
                        && !matches!(
                            market.name.as_str(),
                            "claude-plugins-official" | "anthropic-plugin-directory"
                        ),
                })
            })
            .collect::<Result<_, DriverError>>()?;
        Ok(Inventory {
            target,
            rows,
            marketplaces,
        })
    })
    .await
    .map_err(internal)?
}
