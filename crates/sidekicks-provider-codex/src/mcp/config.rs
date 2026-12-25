//! The read of the person's own Codex MCP config at home and at each attached root.
//! Each server's view comes from Codex's own merge, or from its own
//! layer where another binding takes its place, and its bindings from the layers that declare it,
//! plus the servers of the plugins in the terminal's Codex folder. Private inputs stay inside
//! the read. Each declaration in the inventory keeps only the names of credentials.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::mcp_server::read::{
    McpFailedAccount, McpFailedRoot, McpRootReading, McpServerDeclaration, McpServerPolicy,
    McpSessionConfig,
};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use sidekicks_provider::driver::mcp_server::write::McpServerEntry;
use sidekicks_provider::driver::session_control::SessionToolServer;

use crate::config_read::{CodexConfigRead, read_codex_config};
use crate::mcp::config::attribution::{
    PLUGINS_KEY, attribute_codex_mcp_servers, plugin_switch_origin,
};
use crate::mcp::config::plugins::{CodexPluginServer, server_entries};
use crate::mcp::config::server_entry::CodexServerTransport;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

pub(super) mod attribution;
pub(super) mod compose;
pub(super) mod observe;
pub(crate) mod plugins;
mod project_file;
pub(crate) mod server_entry;
pub(crate) mod tools;
mod write;

/// One attached project root and the folder Codex reads it at on this computer.
#[derive(Clone, Debug)]
pub(crate) struct CodexMcpRoot {
    /// The root, with the distribution it is in.
    pub(crate) root: PlacedPath,
    /// The folder the root's `config/read` is asked for.
    pub(crate) folder: PathBuf,
}

/// The person's Codex MCP config as the read found it.
#[derive(Clone, Debug)]
pub(crate) struct CodexMcpConfigReading {
    /// Each server the config's layers and the installed plugins declare, redacted.
    pub(crate) declarations: Vec<McpServerDeclaration>,
    /// What the read found at each attached root, in the order the roots were given.
    pub(crate) roots: Vec<McpRootReading>,
    /// Session candidates in the order the provider reports their layers.
    pub(super) session_configs: Vec<McpSessionConfig>,
    /// Layer fingerprints for the home and each successfully read project.
    pub(super) config_versions: Vec<PolicyLocation>,
    /// Roots whose configuration or policy could not be read.
    pub(super) failed_roots: Vec<McpFailedRoot>,
    /// Accounts whose policy could not be read.
    pub(super) failed_accounts: Vec<McpFailedAccount>,
    /// Whether an administrator's layer on this computer declares any server.
    pub(crate) is_machine_managed: bool,
    /// Provider-wide policies reported by Codex.
    pub(crate) server_policy: McpServerPolicy,
    /// The transport each declaration's view declares, as Codex compares it with its requirements.
    pub(crate) transports: Vec<(McpServerBindingRef, CodexServerTransport)>,
    /// Whole declarations whose transport would merge with another binding during a probe.
    pub(super) isolated: Vec<(Option<PlacedPath>, McpServerBindingRef, McpServerEntry)>,
    /// Servers declared above the conversation's own flags.
    pub(super) legacy_managed: Vec<McpServerName>,
    /// The names of the servers a session at the person's home folder, in no attached root, never
    /// loads, since the requirements refuse them.
    pub(crate) home_kept_out_server_names: Vec<McpServerName>,
    /// Declarations Codex refuses when the probe sends their entries in its own config.
    pub(crate) refused_when_sent: Vec<McpServerBindingRef>,
    /// The binding each read's place loads under each name its config declares, and whether
    /// Codex's merge there switches it on.
    pub(crate) loaded_servers: Vec<CodexLoadedServer>,
    /// Where each configured plugin switch was set, for a server Codex reports off.
    pub(super) plugin_switch_origins: Vec<PluginSwitchOrigin>,
}

/// A native listing uses the same working folder and layers as its configuration read.
#[derive(Clone, Debug)]
pub(super) struct PolicyLocation {
    /// The attached project or the user's home.
    pub(super) root: Option<PlacedPath>,
    /// The working folder passed to Codex.
    pub(super) folder: PathBuf,
    /// A fingerprint of this folder's layers, excluding their contents.
    pub(super) version: blake3::Hash,
}

/// The config source of a server's switch at one read location.
#[derive(Clone, Debug)]
pub(super) struct PluginSwitchOrigin {
    /// The plugin and its declared server.
    pub(super) binding: McpServerBindingRef,
    /// The folder whose effective config reported the source.
    pub(super) root: Option<PlacedPath>,
    /// Where Codex says the switch was set.
    pub(super) origin: McpOverrideOrigin,
}

/// The binding one place's config loads under one name.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodexLoadedServer {
    /// The root; `None` for the person's home folder.
    pub(crate) root: Option<PlacedPath>,
    /// The binding of the highest layer there that declares the name with a transport.
    pub(crate) binding: McpServerBindingRef,
    /// Whether Codex's merged entry there leaves the server switched on.
    pub(crate) is_switched_on: bool,
}

/// One `config/read` reply and the root it was read at, or `None` for the home folder.
pub(crate) struct CodexRootConfigRead {
    /// The root.
    pub(crate) root: Option<PlacedPath>,
    /// The reply, its layers included.
    pub(crate) read: CodexConfigRead<Map<String, Value>>,
}

/// The name `binding` declares a server by where a session at `root`, or at the person's home
/// folder where `root` is `None`, loads it: every binding but a project's or a root's own at
/// another root, and a connector, which Codex's config does not hold.
pub(super) fn server_name_at<'binding>(
    binding: &'binding McpServerBindingRef,
    root: Option<&PlacedPath>,
) -> Option<&'binding McpServerName> {
    match binding {
        McpServerBindingRef::User { server_name, .. }
        | McpServerBindingRef::Managed { server_name, .. }
        | McpServerBindingRef::Plugin { server_name, .. } => Some(server_name),
        McpServerBindingRef::Project {
            scope_ref,
            place,
            server_name,
            ..
        }
        | McpServerBindingRef::Local {
            scope_ref,
            place,
            server_name,
            ..
        } => root
            .is_some_and(|root| *scope_ref == root.path && *place == root.place)
            .then_some(server_name),
        McpServerBindingRef::Connector { .. } => None,
    }
}

/// Reads the person's Codex MCP config at home and each attached root, then the installed plugins.
/// A home or plugin list failure fails the read. A project failure affects that root alone.
pub(crate) async fn read_codex_mcp_config(
    connection: &CodexAppServerConnection,
    home: &Path,
    plugin_home: &Path,
    roots: &[CodexMcpRoot],
) -> Result<(CodexMcpConfigReading, Vec<CodexPluginServer>), CodexError> {
    let mut reads = Vec::with_capacity(roots.len() + 1);
    reads.push(CodexRootConfigRead {
        root: None,
        read: read_codex_config(connection, Some(home), true).await?,
    });
    let mut failed_roots = Vec::new();
    let mut folders = vec![home];
    for root in roots {
        match read_codex_config(connection, Some(&root.folder), true).await {
            Ok(read) => {
                reads.push(CodexRootConfigRead {
                    root: Some(root.root.clone()),
                    read,
                });
                folders.push(root.folder.as_path());
            }
            Err(error) => {
                tracing::warn!(
                    error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                    "Codex could not read this project's MCP configuration"
                );
                failed_roots.push(McpFailedRoot {
                    root: root.root.clone(),
                    cause: None,
                });
            }
        }
    }
    let mut reading = attribute_codex_mcp_servers(&reads);
    reading.failed_roots = failed_roots;
    reading.config_versions = reads
        .iter()
        .map(|read| PolicyLocation {
            root: read.root.clone(),
            folder: read
                .root
                .as_ref()
                .map_or_else(|| home.to_owned(), |root| PathBuf::from(root.path.as_str())),
            version: config_version(&read.read),
        })
        .collect();
    // A catalog request across several folders unions enablement. Preserve each folder's
    // answer and read a shared package just once, omitting conflicting identities.
    let mut installed = BTreeMap::<String, Option<crate::plugins::InstalledServers>>::new();
    let mut by_place = Vec::with_capacity(reads.len());
    let mut catalog = crate::plugins::InstalledCatalog::new(connection);
    for (read, folder) in reads.iter().zip(folders) {
        let mut ids = BTreeSet::new();
        let features = read.read.config.get("features");
        if !features.is_some_and(|value| value["plugins"] == false) {
            let plugins = match catalog.servers(&[folder]).await {
                Ok(plugins) => plugins,
                Err(error) if read.root.is_none() => return Err(error),
                Err(_) => {
                    tracing::warn!("Codex could not list this project’s plugins");
                    Vec::new()
                }
            };
            for plugin in plugins {
                ids.insert(plugin.id.clone());
                installed
                    .entry(plugin.id.clone())
                    .and_modify(|previous| {
                        if previous.as_ref() != Some(&plugin) {
                            *previous = None;
                        }
                    })
                    .or_insert(Some(plugin));
            }
        }
        by_place.push(ids);
    }
    let installed: Vec<_> = installed.into_values().flatten().collect();
    let servers = server_entries(plugin_home, &installed).await.declarations;
    let empty = Map::new();
    for server in &servers {
        let binding = &server.declaration.binding;
        for ((read, config), ids) in reads
            .iter()
            .zip(&mut reading.session_configs)
            .zip(&by_place)
        {
            if !ids.contains(&server.plugin_key) {
                continue;
            }
            let policy = read
                .read
                .config
                .get(PLUGINS_KEY)
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            config.servers.push(SessionToolServer {
                binding: binding.clone(),
                is_enabled: server.is_enabled(policy),
            });
            if let Some(origin) =
                plugin_switch_origin(read, &server.plugin_key, binding.server_name().as_str())
            {
                reading.plugin_switch_origins.push(PluginSwitchOrigin {
                    binding: binding.clone(),
                    root: read.root.clone(),
                    origin,
                });
            }
        }
        if let Some(transport) = server.read_transport() {
            reading
                .transports
                .push((server.declaration.binding.clone(), transport));
        }
        reading.declarations.push(server.declaration.clone());
    }
    Ok((reading, servers))
}

/// Codex changes a layer's version on edits. A trust change can also exclude an unchanged layer.
pub(super) fn config_version<Config>(read: &CodexConfigRead<Config>) -> blake3::Hash {
    let mut fingerprint = blake3::Hasher::new();
    for layer in read.layers.iter().flatten() {
        serde_json::to_writer(
            &mut fingerprint,
            &(
                &layer.name.kind,
                &layer.name.file,
                &layer.name.dot_codex_folder,
                &layer.version,
                &layer.disabled_reason,
            ),
        )
        .expect("layer versions are strings");
    }
    fingerprint.finalize()
}

#[cfg(test)]
mod tests;
