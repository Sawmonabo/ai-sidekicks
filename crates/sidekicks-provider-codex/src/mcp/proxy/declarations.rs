//! Confirm the original declaration before sandbox wrapping, aliases or tool
//! overrides. Repeat the comparison against the same service for new work.

use std::path::Path;

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_provider::driver::mcp_server::read::{
    McpConfiguredServer, McpDeclaredLaunch, McpServerToolDefaults,
};
use sidekicks_provider::driver::mcp_server::status::McpServerRoute;
use sidekicks_provider::driver::mcp_server::write::{ENTRY_SWITCH_MEMBER, McpServerEntry};

use super::{ListedServer, PluginOwner, RoutingPolicy, confirm_plugin};
use crate::config_read::read_codex_config;
use crate::mcp::config::tools::{limit_supplied, write_limits};
use crate::mcp::config::{declared_launch, server_entry};
use crate::mcp::resources::needs_provider;
use crate::mcp::session_table::{CodexLoadedServers, is_kept_by_codex};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

impl RoutingPolicy {
    /// Apply the project's limits before the person's explicit tool settings.
    /// An unverified transport stays off on the native table as well as on the route.
    pub(crate) fn apply_declarations(
        &self,
        loaded: &mut CodexLoadedServers,
        unloaded: &[(McpServerBindingRef, McpServerEntry)],
        servers: &mut Map<String, Value>,
    ) {
        loaded.launch_revisions.clear();
        if self.principal.is_none() && !self.front_config {
            // No daemon registration can inherit the table of a native-only opening.
            return;
        }
        for (name, binding) in &self.selected {
            if matches!(
                binding,
                McpServerBindingRef::Plugin { .. } | McpServerBindingRef::Connector { .. }
            ) || is_kept_by_codex(name.as_str())
                || !loaded.is_active(binding, servers)
            {
                continue;
            }
            let admission = self
                .grants
                .get(name)
                .filter(|grant| grant.binding == *binding)
                .filter(|_| loaded.owns_transport(binding, self.refused.contains(name.as_str())))
                .and_then(|grant| {
                    let supplied = unloaded
                        .iter()
                        .find(|(key, _)| key == binding)
                        .map(|(_, entry)| entry);
                    let overlay = servers.get_mut(name.as_str())?.as_object_mut()?;
                    ordinary_route(grant, loaded, supplied, Some(overlay))
                });
            match admission {
                Some(McpServerRoute::Fronted(revision)) => {
                    loaded.launch_revisions.insert(name.clone(), revision);
                }
                Some(McpServerRoute::Native) => {}
                None => {
                    servers.insert(name.as_str().to_owned(), json!({ENTRY_SWITCH_MEMBER:false}));
                }
            }
        }
    }
}

/// Resolve only the live installation and folder, then check the principal after
/// those reads. Never start another service or open the tool server for this check.
pub(in crate::mcp) async fn current_route(
    service: &CodexService,
    folder: &Path,
    project: Option<PlacedPath>,
    binding: &McpServerBindingRef,
    grant: impl Future<Output = Result<Option<McpConfiguredServer>, String>>,
) -> Result<Option<McpServerRoute>, CodexError> {
    let approved = async {
        grant
            .await
            .map_err(|detail| CodexError::Transport {
                detail,
                cause: None,
            })
            .map(|entry| entry.filter(|row| row.is_enabled && row.binding == *binding))
    };
    match binding {
        McpServerBindingRef::Plugin { .. } => {
            let selected =
                confirm_plugin(service, folder, project, binding, PluginOwner::Codex).await?;
            let Some(grant) = approved.await? else {
                return Ok(None);
            };
            Ok(selected
                .filter(|entry| grant.permits_plugin(&entry.launch))
                .map(|entry| {
                    if entry.can_front() {
                        McpServerRoute::Fronted(entry.launch.revision)
                    } else {
                        McpServerRoute::Native
                    }
                }))
        }
        // Local tool edits take effect on the next run. The current inventory
        // invalidates a changed private command or address immediately.
        McpServerBindingRef::Local { .. } => Ok(approved
            .await?
            .and_then(|entry| entry.declared)
            .map(|launch| McpServerRoute::Fronted(launch.transport))),
        McpServerBindingRef::Connector { .. } => Ok(None),
        McpServerBindingRef::Managed { .. }
        | McpServerBindingRef::User { .. }
        | McpServerBindingRef::Project { .. } => {
            let connection = service.connection()?;
            let read = read_codex_config::<Value>(&connection, Some(folder), true).await?;
            let mut loaded = CodexLoadedServers::of_read(read);
            if !loaded.owns_transport(binding, false) {
                // A policy refusal can allow a lower declaration of the same name.
                if !loaded.owns_transport(binding, true)
                    || ListedServer::get(service, folder, binding.server_name())
                        .await?
                        .requirement()
                        .is_none()
                {
                    return Ok(None);
                }
            }
            if loaded.can_reuse(binding) {
                let home = read_codex_config::<Value>(&connection, None, false).await?;
                loaded = loaded.with_home_approvals(&home.config);
            }
            Ok(approved
                .await?
                .and_then(|grant| ordinary_route(&grant, &loaded, None, None)))
        }
    }
}

// A service without this transport can still have a partial project overlay.
// It may narrow filters. Other changes to a supplied identity cannot be merged.
fn partial_limits(
    loaded: &CodexLoadedServers,
    binding: &McpServerBindingRef,
    limits: &mut McpServerToolDefaults,
) -> Option<()> {
    let Some(entry) = loaded.entry(binding.server_name().as_str()) else {
        return Some(());
    };
    let members = entry.members();
    if members.contains_key(server_entry::COMMAND_MEMBER)
        || members.contains_key(server_entry::URL_MEMBER)
    {
        // The other server of this name gets a separate address and no shared fields.
        return Some(());
    }
    limit_supplied(limits, members)
}

// At startup require a concrete entry. A later check of a supplied transport
// relies on the exact inventory revision and the continued absence of a rival.
fn ordinary_route(
    grant: &McpConfiguredServer,
    loaded: &CodexLoadedServers,
    supplied: Option<&McpServerEntry>,
    overlay: Option<&mut Map<String, Value>>,
) -> Option<McpServerRoute> {
    let binding = &grant.binding;
    let principal = grant.declared.as_ref()?;
    let account = loaded.selected_entry(binding);
    let local = matches!(binding, McpServerBindingRef::Local { .. });
    let mut limits = principal.tool_defaults.clone();
    if account.is_none() && !local {
        partial_limits(loaded, binding, &mut limits)?;
    }
    let Some(entry) = account.or(supplied) else {
        if overlay.is_some() {
            return None;
        }
        return Some(McpServerRoute::Fronted(revision(principal, None, &limits)));
    };
    let mut members = entry.members().clone();
    if loaded.can_reuse(binding) {
        loaded.apply_approvals(binding.server_name().as_str(), &mut members);
    }
    if !local && members.get(ENTRY_SWITCH_MEMBER) == Some(&Value::Bool(false)) {
        return None;
    }
    let native = needs_provider(&members);
    let actual = declared_launch(binding, &McpServerEntry::from_members(members), None)?;
    limits.limit_to(&actual.tool_defaults);
    if actual.transport != principal.transport || !actual.tool_defaults.permits_selection(&limits) {
        return None;
    }
    if let Some(overlay) = overlay {
        write_limits(overlay, &limits);
    }
    if native {
        return Some(McpServerRoute::Native);
    }
    if local {
        return Some(McpServerRoute::Fronted(principal.transport));
    }
    Some(McpServerRoute::Fronted(revision(
        principal,
        account.map(|_| &actual),
        &limits,
    )))
}

// Changing between an account-loaded and a supplied transport requires a new
// table, even when the two declarations currently name the same program.
fn revision(
    principal: &McpDeclaredLaunch,
    active: Option<&McpDeclaredLaunch>,
    limits: &McpServerToolDefaults,
) -> blake3::Hash {
    let mut identity = blake3::Hasher::new();
    identity.update(principal.revision.as_bytes());
    if let Some(active) = active {
        identity.update(active.revision.as_bytes());
    }
    serde_json::to_writer(&mut identity, limits).expect("typed tool settings serialize");
    identity.finalize()
}
