//! Claude Code supplies the installed and available lists. Read manifests for the component
//! names and option schemas it omits. Never deserialize stored answers or server entries.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sidekicks_contracts::plugin::{
    PLUGIN_CATALOG_PAGE_LIMIT_MAX, PluginCarriedItems, PluginMarketplace, PluginOption,
    PluginOptionsResponse, PluginReadResponse, PluginSource, PluginSummary, PluginToken,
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
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::wsl::GuestHome;

use super::accounts::INSTALLED;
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

/// The CLI's projected row and the paths to resolve on the same disk as that CLI.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct FileSelection {
    summary: PluginSummary,
    location: Option<Location>,
    needs_servers: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Location {
    folder: PathBuf,
    marketplace_child: Option<String>,
}

/// Evidence for the host's final revision, with no raw manifests or stored option values.
#[derive(Serialize, Deserialize)]
pub(crate) struct FileReading {
    manifest: [u8; 32],
    description: Option<String>,
    commit: Option<String>,
    options: Vec<PluginOption>,
    items: PluginCarriedItems,
    root: Option<PluginRoot>,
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
    installed_commit: Option<&str>,
) -> Result<PluginSource, DriverError> {
    let commit = entry.source["sha"].as_str().or(installed_commit);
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

fn select_files(
    terminal: &PluginToken,
    entry: &Entry,
    markets: &[Marketplace],
) -> Result<FileSelection, DriverError> {
    let (name, market) = entry
        .id
        .rsplit_once('@')
        .ok_or_else(|| plugin_failure("Claude Code returned an incomplete plugin id."))?;
    let marketplace = markets.iter().find(|candidate| candidate.name == market);
    let installed = entry.install_path.is_some();
    let location = entry
        .read_from_folder
        .clone()
        .or_else(|| entry.install_path.clone())
        .map(|folder| Location {
            folder,
            marketplace_child: None,
        })
        .or_else(|| {
            Some(Location {
                folder: marketplace?.install_location.clone()?,
                marketplace_child: Some(entry.source.as_str()?.to_owned()),
            })
        });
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
        description: entry.description.clone().unwrap_or_default(),
        installed,
        account_scoped: false,
        load_error,
        has_options: entry.has_user_config,
    };
    Ok(FileSelection {
        summary,
        location,
        needs_servers: entry.mcp_servers.is_empty(),
    })
}

impl FileSelection {
    fn loads(&self, entry: &Entry) -> bool {
        self.summary.installed && entry.enabled && self.summary.load_error.is_none()
    }

    fn read(self, registry: &Value) -> Result<FileReading, DriverError> {
        let folder = match self.location {
            Some(location) => {
                UpdateSource::require_native_path(&location.folder).map_err(internal)?;
                match location.marketplace_child {
                    Some(relative) => child(&location.folder, &relative),
                    None => Some(location.folder),
                }
            }
            None => None,
        };
        let manifest = folder
            .as_ref()
            .map_or_default(|folder| metadata(folder, ".claude-plugin/plugin.json"));
        let options = option_schema(&manifest["userConfig"], &BTreeSet::new())?;
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(&folder, &manifest)).map_err(internal)?;
        let mut items = empty_items();
        let root = folder.map(|folder| {
            if self.needs_servers {
                let mut servers = BTreeSet::new();
                read_servers(&folder, &manifest, &mut servers);
                items.mcp_servers = servers.iter().filter_map(|name| item(name, None)).collect();
            }
            items.hooks = read_hooks(&folder, &manifest);
            read_files(&self.summary, &folder, &manifest, &mut items)
        });
        Ok(FileReading {
            manifest: *hash.finalize().as_bytes(),
            description: manifest["description"].as_str().map(str::to_owned),
            commit: registry["plugins"][self.summary.id.as_str()][0]["gitCommitSha"]
                .as_str()
                .map(str::to_owned),
            options,
            items,
            root,
        })
    }
}

/// Read a batch on the disk that owns its paths. An inaccessible root fails the entire read.
pub(crate) async fn read_local(
    config: PathBuf,
    entries: Vec<FileSelection>,
) -> Result<Vec<FileReading>, DriverError> {
    tokio::task::spawn_blocking(move || {
        UpdateSource::require_native_path(&config).map_err(internal)?;
        let registry = metadata(&config, INSTALLED);
        entries
            .into_iter()
            .map(|entry| entry.read(&registry))
            .collect()
    })
    .await
    .map_err(internal)?
}

fn read_entry(
    entry: &Entry,
    choice: &FileSelection,
    markets: &[Marketplace],
    mut files: FileReading,
    guest: Option<&GuestHome>,
) -> Result<Row, DriverError> {
    let mut summary = choice.summary.clone();
    let market = summary.marketplace.as_str();
    let marketplace = markets.iter().find(|candidate| candidate.name == market);
    let source = read_source(entry, marketplace, market, files.commit.as_deref())?;
    // Only the daemon can issue a confirmation bound to both the CLI and the files it loaded.
    summary.revision = plugin_revision((&summary.revision, files.manifest))?;
    if entry.description.is_none() {
        summary.description = files.description.unwrap_or_default();
    }
    summary.has_options |= !files.options.is_empty();
    if !entry.mcp_servers.is_empty() {
        files.items.mcp_servers = entry
            .mcp_servers
            .iter()
            .filter_map(|name| item(name, None))
            .collect();
    }
    let mut root = files.root.filter(|_| choice.loads(entry));
    if let (Some(root), Some(guest)) = (&mut root, guest) {
        // Only the path labels used by the library watch leave the distribution in host spelling.
        for path in std::iter::once(&mut root.folder)
            .chain(&mut root.skills)
            .chain(&mut root.agents)
        {
            *path = guest.host_path(path);
        }
    }
    Ok(Row {
        summary,
        details: PluginReadResponse {
            items: files.items,
            source,
            options: files.options,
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
        let markets: Vec<Marketplace> = commands
            .read(&["plugin", "marketplace", "list", "--json"])
            .await?;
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
    let target = commands.target().await?;
    let mut selected = Vec::<(Entry, FileSelection)>::new();
    let mut seen = BTreeMap::<String, usize>::new();
    for entry in entries {
        if entry.id.ends_with("@skills-dir") || entry.id.ends_with("@inline") {
            continue;
        }
        let index = seen.entry(entry.id.clone()).or_insert(selected.len());
        // Prefer the loading installation across scopes and retain a failed install
        // over the available copy. Claude's list determines this before any disk read.
        if let Some((previous, choice)) = selected.get_mut(*index) {
            if !choice.loads(previous) && entry.install_path.is_some() {
                let candidate = select_files(&target.terminal, &entry, &markets)?;
                if candidate.loads(&entry) || choice.summary.load_error.is_none() {
                    *choice = candidate;
                    *previous = entry;
                }
            }
        } else {
            let choice = select_files(&target.terminal, &entry, &markets)?;
            selected.push((entry, choice));
        }
    }
    let mut rows = Vec::with_capacity(selected.len());
    for batch in selected.chunks(PLUGIN_CATALOG_PAGE_LIMIT_MAX) {
        let requests = batch.iter().map(|(_, choice)| choice.clone()).collect();
        let files = commands.read_files(requests).await?;
        if files.len() != batch.len() {
            return Err(internal(io::Error::from(io::ErrorKind::InvalidData)));
        }
        for ((entry, choice), files) in batch.iter().zip(files) {
            rows.push(read_entry(
                entry,
                choice,
                &markets,
                files,
                guest.as_deref(),
            )?);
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
}
