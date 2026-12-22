//! The read of the person's own Codex MCP config: one `config/read` per attached root on the
//! person's own Codex folder, each server's view taken from Codex's own merge, or from its own
//! layer where another binding takes its place, and its bindings from the layers that declare it,
//! plus the servers of the plugins in the terminal's Codex folder. Every credential-bearing value is
//! dropped at the read: a declaration keeps names only.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_provider::driver::mcp_server::read::{
    McpRootReading, McpServerDeclaration, McpServerPolicy,
};

use crate::config_read::{CodexConfigRead, read_codex_config};
use crate::mcp::config::attribution::{attribute_codex_mcp_servers, plugin_switch_origin};
use crate::mcp::config::plugins::{CodexPluginServer, read_plugin_server_entries};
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
    /// Whether an administrator's layer on this computer declares any server.
    pub(crate) is_machine_managed: bool,
    /// Provider-wide policies reported by Codex.
    pub(crate) server_policy: McpServerPolicy,
    /// The transport each declaration's view declares, as Codex compares it with its requirements.
    pub(crate) transports: Vec<(McpServerBindingRef, CodexServerTransport)>,
    /// The names of the servers a session at the person's home folder, in no attached root, never
    /// loads, since the requirements refuse them.
    pub(crate) home_kept_out_server_names: Vec<McpServerName>,
    /// The plugins' servers Codex's requirements refuse when the probe sends them as entries of
    /// its own config: those their plugin's list or the top-level list refuses.
    pub(crate) refused_when_sent: Vec<McpServerBindingRef>,
    /// The binding each read's place loads under each name its config declares, and whether
    /// Codex's merge there switches it on.
    pub(crate) loaded_servers: Vec<CodexLoadedServer>,
    /// Where each configured plugin switch was set, for a server Codex reports off.
    pub(super) plugin_switch_origins: Vec<PluginSwitchOrigin>,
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

/// The binding one place's config loads under one name: an attached root's, or the person's home
/// folder's where no root is attached.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodexLoadedServer {
    /// The root; `None` for the person's home folder.
    pub(crate) root: Option<PlacedPath>,
    /// The binding of the highest layer there that declares the name with a transport.
    pub(crate) binding: McpServerBindingRef,
    /// Whether Codex's merged entry there leaves the server switched on.
    pub(crate) is_switched_on: bool,
}

/// One `config/read` reply and the root it was read at; `None` for the read at the person's home
/// folder when no root is attached.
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

/// Reads the person's Codex MCP config over `connection`, a service on the person's own Codex
/// folder: one `config/read` with its layers at each of `roots`, or once at `home` when none is
/// attached, then the servers of the plugins in `plugin_home`, the terminal's Codex folder. Fails as a
/// read fails; a plugin whose files cannot be read is logged and skipped.
pub(crate) async fn read_codex_mcp_config(
    connection: &CodexAppServerConnection,
    home: &Path,
    plugin_home: &Path,
    roots: &[CodexMcpRoot],
) -> Result<(CodexMcpConfigReading, Vec<CodexPluginServer>), CodexError> {
    let mut reads = Vec::with_capacity(roots.len().max(1));
    if roots.is_empty() {
        reads.push(CodexRootConfigRead {
            root: None,
            read: read_codex_config(connection, Some(home), true).await?,
        });
    }
    for root in roots {
        reads.push(CodexRootConfigRead {
            root: Some(root.root.clone()),
            read: read_codex_config(connection, Some(&root.folder), true).await?,
        });
    }
    let mut reading = attribute_codex_mcp_servers(&reads);
    let folders: Vec<_> = roots.iter().map(|root| root.folder.as_path()).collect();
    let servers = read_plugin_server_entries(connection, plugin_home, &folders).await?;
    for server in &servers {
        let binding = &server.declaration.binding;
        for read in &reads {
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

#[cfg(test)]
mod tests;
