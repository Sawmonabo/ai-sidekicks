//! Claude Code's precedence over the servers its config, its plugins and an account declare: which
//! server takes another's place at each attached root, and what a root's sessions load by Claude
//! Code's own config.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountServers, McpPluginVerdict, McpProbeReading, McpRootReading, McpServerDeclaration,
    McpServerToolDefaults,
};

use crate::mcp::config::{ClaudeMcpConfigReading, ClaudeMcpServer, is_kept_out_server};

/// The approval mode a server's tools read with no override: Claude Code asks before a tool call
/// none of its permission rules allows, and has no per-server or per-tool approval setting.
const CLAUDE_TOOL_APPROVAL_MODE: McpApprovalMode = McpApprovalMode::Prompt;

/// The servers one account brings: its organization's servers and its connectors, with what the
/// account's own process reported of each connector and each organization server, and each
/// organization server's entry that process loaded, as written.
/// It derives no `Debug`, since an organization entry carries its headers' values.
#[derive(Clone)]
pub(crate) struct ClaudeMcpAccountServers {
    /// The account.
    pub(crate) provider_account_id: ProviderAccountId,
    /// Its organization's servers.
    pub(crate) organization_servers: Vec<ClaudeMcpServer>,
    /// Its connectors.
    pub(crate) connectors: Vec<ClaudeMcpServer>,
    /// What the account's process reported of each connector: its status, error text and tools.
    pub(crate) connector_readings: Vec<McpProbeReading>,
    /// What the account's process reported of each organization server past `pending`: its
    /// status, error text and tools, so only a server it reports nothing settled of is probed.
    pub(crate) organization_readings: Vec<McpProbeReading>,
    /// Each organization server's entry as written in the account's managed settings, by its
    /// name, kept only where the account's process reports it loaded that entry.
    pub(crate) organization_entries: BTreeMap<McpServerName, Map<String, Value>>,
    /// Whether the account's process still reported fewer connectors than its connector list
    /// holds when the read stopped asking; such a read is never kept.
    pub(crate) lacks_listed_connectors: bool,
}

/// The servers one root's sessions would see from each source, which Claude Code ranks in this
/// order, and the names switched off or kept out there.
pub(crate) struct ClaudeMcpRootSources<'servers> {
    /// The organization's servers, above every scope.
    pub(crate) organization: &'servers [ClaudeMcpServer],
    /// The `local` servers.
    pub(crate) local: &'servers [ClaudeMcpServer],
    /// The `project` servers.
    pub(crate) project: &'servers [ClaudeMcpServer],
    /// The `user` servers.
    pub(crate) user: &'servers [ClaudeMcpServer],
    /// The plugins' servers.
    pub(crate) plugin: &'servers [ClaudeMcpServer],
    /// The connectors.
    pub(crate) connector: &'servers [ClaudeMcpServer],
    /// The names Claude Code's per-project switch turns off.
    pub(crate) switched_off_server_names: &'servers [McpServerName],
    /// The names of `project` servers the root refuses.
    pub(crate) kept_out_server_names: &'servers [McpServerName],
}

/// The read's declarations, its roots and each account's servers, after Claude Code's precedence.
#[derive(Debug)]
pub(crate) struct ClaudeMcpRanking {
    /// The `user`, plugin, `local` and `project` declarations.
    pub(crate) declarations: Vec<McpServerDeclaration>,
    /// What each root keeps out and loads by Claude Code's own config.
    pub(crate) roots: Vec<McpRootReading>,
    /// Each account's organization servers and connectors.
    pub(crate) account_servers: Vec<McpAccountServers>,
}

/// Applies Claude Code's precedence to `reading` under each of `accounts`, the organization
/// servers and connectors the account read hands in, and names what each root loads by Claude
/// Code's own config: nothing, since sessions start with the person's files left out, unless
/// `has_managed_mcp_file`, where Claude Code loads only the organization's servers. Each plugin's
/// server carries Claude Code's verdict `plugin_verdicts` holds for its plugin's id.
pub(crate) fn rank_claude_mcp_servers(
    reading: &ClaudeMcpConfigReading,
    accounts: &[ClaudeMcpAccountServers],
    has_managed_mcp_file: bool,
    plugin_verdicts: &BTreeMap<String, McpPluginVerdict>,
) -> ClaudeMcpRanking {
    let account_sources: Vec<(&[ClaudeMcpServer], &[ClaudeMcpServer])> = if accounts.is_empty() {
        vec![(&[], &[])]
    } else {
        accounts
            .iter()
            .map(|account| {
                (
                    account.organization_servers.as_slice(),
                    account.connectors.as_slice(),
                )
            })
            .collect()
    };
    let mut superseded: Vec<(&McpServerBindingRef, &PlacedPath)> = Vec::new();
    for root in &reading.roots {
        for (organization, connector) in &account_sources {
            let sources = ClaudeMcpRootSources {
                organization,
                local: &root.local_servers,
                project: &root.project_servers,
                user: &reading.user_servers,
                plugin: &reading.plugin_servers,
                connector,
                switched_off_server_names: &root.switched_off_server_names,
                kept_out_server_names: &root.kept_out_server_names,
            };
            for server in find_superseded_claude_mcp_servers(&sources) {
                let entry = (&server.binding, &root.root);
                if !superseded.contains(&entry) {
                    superseded.push(entry);
                }
            }
        }
    }
    let declare = |server: &ClaudeMcpServer| McpServerDeclaration {
        binding: server.binding.clone(),
        config: server.config.clone(),
        superseded_in: superseded
            .iter()
            .filter(|(binding, _root)| **binding == server.binding)
            .map(|(_binding, root)| McpOverrideOrigin::Placed((*root).clone()))
            .collect(),
        disabled_in: reading
            .roots
            .iter()
            .filter(|root| {
                is_declared_at(&server.binding, &root.root)
                    && is_switched_off(&server.binding, &root.switched_off_server_names)
            })
            .map(|root| McpOverrideOrigin::Placed(root.root.clone()))
            .collect(),
        is_read_only: !is_writable(&server.binding),
        sign_in_settings: server.sign_in_settings.clone(),
        // A project's switch is Claude Code's own; only a switch for every project at once, which
        // Claude Code does not keep, stays the daemon's.
        is_switch_kept_by_daemon: matches!(
            server.binding,
            McpServerBindingRef::User { .. } | McpServerBindingRef::Plugin { .. }
        ),
        tool_defaults: McpServerToolDefaults::with_approval_mode(CLAUDE_TOOL_APPROVAL_MODE),
        organization_managed: server.organization_managed,
        plugin_verdict: server
            .plugin_id
            .as_ref()
            .and_then(|plugin_id| plugin_verdicts.get(plugin_id))
            .cloned(),
    };

    let declarations = reading
        .user_servers
        .iter()
        .chain(&reading.plugin_servers)
        .chain(
            reading
                .roots
                .iter()
                .flat_map(|root| root.local_servers.iter().chain(&root.project_servers)),
        )
        .map(declare)
        .collect();
    let roots = reading
        .roots
        .iter()
        .map(|root| {
            let mut provider_loaded: Vec<McpServerBindingRef> = Vec::new();
            if has_managed_mcp_file {
                let loaded = accounts
                    .iter()
                    .flat_map(|account| &account.organization_servers)
                    .filter(|server| {
                        !is_switched_off(&server.binding, &root.switched_off_server_names)
                    });
                for server in loaded {
                    if !provider_loaded.contains(&server.binding) {
                        provider_loaded.push(server.binding.clone());
                    }
                }
            }
            let mut kept_out_server_names = root.kept_out_server_names.clone();
            if has_managed_mcp_file {
                // Claude Code loads no server of the person's own beside the organization's.
                let declared = reading
                    .user_servers
                    .iter()
                    .chain(&reading.plugin_servers)
                    .chain(&root.local_servers)
                    .chain(&root.project_servers);
                for server in declared {
                    let name = server.binding.server_name();
                    if !kept_out_server_names.contains(name) {
                        kept_out_server_names.push(name.clone());
                    }
                }
            }
            kept_out_server_names.retain(|name| {
                !provider_loaded
                    .iter()
                    .any(|binding| binding.server_name() == name)
            });
            McpRootReading {
                root: root.root.clone(),
                kept_out_server_names,
                provider_loaded,
            }
        })
        .collect();
    let account_servers = accounts
        .iter()
        .map(|account| McpAccountServers {
            provider_account_id: account.provider_account_id.clone(),
            declarations: account
                .organization_servers
                .iter()
                .chain(&account.connectors)
                .map(declare)
                .collect(),
        })
        .collect();
    ClaudeMcpRanking {
        declarations,
        roots,
        account_servers,
    }
}

/// The servers of `sources` that another takes the place of at one root, by Claude Code's order:
/// the organization's servers, then `local`, `project` and `user`, each matched by name against
/// those above it, a `project` server the root keeps out or never approved taking no place; then
/// the plugins' servers and the connectors, each matched by endpoint against an enabled server
/// above it.
pub(crate) fn find_superseded_claude_mcp_servers<'servers>(
    sources: &ClaudeMcpRootSources<'servers>,
) -> Vec<&'servers ClaudeMcpServer> {
    let mut kept: Vec<&ClaudeMcpServer> = Vec::new();
    let mut superseded = Vec::new();
    let named = [
        sources.organization,
        sources.local,
        sources.project,
        sources.user,
    ];
    for server in named.into_iter().flatten() {
        if is_withheld_project_server(server, sources) {
            continue;
        }
        let name = server.binding.server_name();
        if kept.iter().any(|above| above.binding.server_name() == name) {
            superseded.push(server);
        } else {
            kept.push(server);
        }
    }
    for server in [sources.plugin, sources.connector].into_iter().flatten() {
        let is_duplicate = kept.iter().any(|above| {
            is_enabled(above, sources)
                && above.endpoint.is_some()
                && above.endpoint == server.endpoint
        });
        if is_duplicate {
            superseded.push(server);
        } else {
            kept.push(server);
        }
    }
    superseded
}

// Whether a server ranked above another is on at the root, so it can take a plugin's or a
// connector's place.
fn is_enabled(server: &ClaudeMcpServer, sources: &ClaudeMcpRootSources<'_>) -> bool {
    !is_withheld_project_server(server, sources)
        && !is_switched_off(&server.binding, sources.switched_off_server_names)
}

// Whether a `project` server is one the root keeps out, which Claude Code drops before it ranks
// the rest.
fn is_withheld_project_server(
    server: &ClaudeMcpServer,
    sources: &ClaudeMcpRootSources<'_>,
) -> bool {
    let name = server.binding.server_name();
    matches!(server.binding, McpServerBindingRef::Project { .. })
        && is_kept_out_server(sources.kept_out_server_names, name)
}

// Whether Claude Code's per-project switch turns the server off, which records it by the name
// Claude Code reports it under.
fn is_switched_off(binding: &McpServerBindingRef, switched_off: &[McpServerName]) -> bool {
    let name = claude_reported_server_name(binding);
    switched_off.iter().any(|off| off.as_str() == name)
}

/// The name Claude Code reports a binding's server under and records it by: a plugin's as
/// `plugin:<plugin>:<server>`, every other by its own name.
pub(crate) fn claude_reported_server_name(binding: &McpServerBindingRef) -> String {
    match binding {
        McpServerBindingRef::Plugin {
            scope_ref,
            server_name,
            ..
        } => format!("plugin:{}:{}", scope_ref.as_str(), server_name.as_str()),
        McpServerBindingRef::User { server_name, .. }
        | McpServerBindingRef::Project { server_name, .. }
        | McpServerBindingRef::Local { server_name, .. }
        | McpServerBindingRef::Connector { server_name, .. }
        | McpServerBindingRef::Managed { server_name, .. } => server_name.as_str().to_owned(),
    }
}

fn is_writable(binding: &McpServerBindingRef) -> bool {
    match binding {
        McpServerBindingRef::User { .. }
        | McpServerBindingRef::Project { .. }
        | McpServerBindingRef::Local { .. } => true,
        McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => false,
    }
}

// Whether a binding reaches the root's sessions at all: a `project` or `local` one only at its own
// root, every other one everywhere.
fn is_declared_at(binding: &McpServerBindingRef, root: &PlacedPath) -> bool {
    match binding {
        McpServerBindingRef::Project {
            scope_ref, place, ..
        }
        | McpServerBindingRef::Local {
            scope_ref, place, ..
        } => *scope_ref == root.path && *place == root.place,
        McpServerBindingRef::User { .. }
        | McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => true,
    }
}
