//! What Claude Code loaded in each folder and which declarations those names displaced.
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::inventory::{
    McpManagedLayer, McpManagedLayerKind, McpOverrideOrigin,
};
use sidekicks_contracts::mcp::server::policy::{
    McpPolicyKeepOut, McpProviderPolicy, McpProviderPolicyKind,
};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::plugin::PluginToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountRootLoad, McpAccountServers, McpAccountSignIn, McpPluginVerdict, McpProbeReading,
    McpRootReading, McpServerDeclaration, McpServerPolicy, McpServerToolDefaults,
    ProviderMcpServersReading, binding_project,
};

use crate::DESCRIPTOR;
use crate::mcp::config::{ClaudeMcpConfigReading, ClaudeMcpServer, ClaudeProjectSwitches};
use crate::mcp::loads::{ClaudeMcpLoad, ClaudeMcpRestrictions};
use crate::mcp::machine_probe::SERVER_NOT_REPORTED_TEXT;
use crate::mcp::organization::{ClaudeOrganizationServers, LoadedEntry};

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
    /// Its organization's servers, including the source of each loaded entry.
    pub(crate) organization: ClaudeOrganizationServers,
    /// Whether that same process reports a list that can keep servers out.
    pub(crate) restrictions: ClaudeMcpRestrictions,
    /// Its connectors.
    pub(crate) connectors: Vec<ClaudeMcpServer>,
    /// What the account's process reported of each connector: its status, error text and tools.
    pub(crate) connector_readings: Vec<McpProbeReading>,
    /// The account's own report for each organization server.
    pub(crate) organization_readings: Vec<McpProbeReading>,
}

/// The read's declarations, its roots and each account's servers, after Claude Code's precedence.
#[derive(Debug)]
pub(crate) struct ClaudeMcpRanking {
    /// The `user`, plugin, `local` and `project` declarations.
    pub(crate) declarations: Vec<McpServerDeclaration>,
    /// What each root keeps out and loads by Claude Code's own config.
    pub(crate) roots: Vec<McpRootReading>,
    /// What applies to all servers.
    pub(crate) server_policy: McpServerPolicy,
    /// Each account's organization servers and connectors.
    pub(crate) account_servers: Vec<McpAccountServers>,
}

// A scoped package name can itself begin with @. Only the final component names a market.
fn plugin_label(server: &ClaudeMcpServer) -> Option<String> {
    let McpServerBindingRef::Plugin { scope_ref, .. } = &server.binding else {
        return None;
    };
    let name = scope_ref.as_str();
    if name.trim().is_empty() || name.contains(char::is_control) {
        return None;
    }
    let market = server
        .plugin_id
        .as_deref()
        .and_then(|id| id.rsplit_once('@'))
        .filter(|(package, market)| {
            !package.trim().is_empty()
                && !market.is_empty()
                && market
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        })
        .and_then(|(_, market)| PluginToken::new(market.to_owned()).ok());
    Some(match market {
        Some(market) => format!("{name} · {}", market.as_str()),
        None => name.to_owned(),
    })
}

/// Joins the declared names with the outcomes that the provider reported for each folder.
pub(crate) fn rank_claude_mcp_servers(
    reading: &ClaudeMcpConfigReading,
    accounts: &[ClaudeMcpAccountServers],
    managed_file: Option<&Map<String, Value>>,
    plugin_verdicts: &BTreeMap<String, McpPluginVerdict>,
    reports: &[Arc<ClaudeMcpLoad>],
) -> ClaudeMcpRanking {
    let has_managed_mcp_file = managed_file.is_some();
    let mut server_policy = McpServerPolicy::default();
    if has_managed_mcp_file {
        server_policy.provider_policies.push(McpProviderPolicy {
            provider: DESCRIPTOR.provider_id(),
            policy: McpProviderPolicyKind::ManagedMcpFile,
            origin: Some(McpOverrideOrigin::ManagedLayer(McpManagedLayer {
                managed_layer: McpManagedLayerKind::AdministratorFile,
                provider_account_id: None,
                disabled_reason: None,
            })),
        });
    }
    let declare = |server: &ClaudeMcpServer| McpServerDeclaration {
        binding: server.binding.clone(),
        config: server.config.clone(),
        superseded_in: Vec::new(),
        disabled_in: Vec::new(),
        kept_out_by: Vec::new(),
        unreported_text: None,
        account_sign_in: None,
        description: server.description.clone(),
        display_name: None,
        plugin_label: plugin_label(server),
        is_read_only: !is_writable(&server.binding)
            || matches!(server.config, McpServerConfigView::Unknown { .. }),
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

    let mut declarations: Vec<_> = reading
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
    for report in reports {
        for server in &report.inherited {
            if report.account.is_some()
                && !matches!(
                    server.binding,
                    McpServerBindingRef::Project { .. } | McpServerBindingRef::Local { .. }
                )
            {
                continue;
            }
            if !declarations
                .iter()
                .any(|known| known.binding == server.binding)
            {
                let mut inherited = declare(server);
                inherited.is_read_only = true;
                declarations.push(inherited);
            }
        }
    }
    for declaration in &mut declarations {
        mark_reports(declaration, reports, None, has_managed_mcp_file);
    }
    let roots = reading
        .roots
        .iter()
        .map(|root| {
            let report = reports.iter().find(|report| {
                report.account.is_none() && report.root.as_ref() == Some(&root.root)
            });
            let mut kept_out_server_names = Vec::new();
            let mut provider_loaded = Vec::new();
            if let Some(report) = report {
                kept_out_server_names.extend(
                    report
                        .restrictions
                        .rejected
                        .iter()
                        .filter(|name| !report.bindings.contains_key(*name))
                        .cloned(),
                );
                // Switching a server back on must restore the same declaration.
                provider_loaded.extend(report.bindings.values().cloned());
            } else {
                // A live session may already have reported a project winner before the
                // first explicit refresh. Account-only rows belong to that session alone.
                for report in reports
                    .iter()
                    .filter(|report| report.root.as_ref() == Some(&root.root))
                {
                    for binding in report.bindings.values() {
                        if matches!(
                            binding,
                            McpServerBindingRef::Project { .. } | McpServerBindingRef::Local { .. }
                        ) && is_declared_at(binding, &root.root)
                            && !provider_loaded
                                .iter()
                                .any(|known| known.server_name() == binding.server_name())
                        {
                            provider_loaded.push(binding.clone());
                        }
                    }
                }
            }
            McpRootReading {
                root: root.root.clone(),
                kept_out_server_names,
                provider_loaded,
            }
        })
        .collect();
    let account_servers = accounts
        .iter()
        .map(|account| {
            let declarations = account
                .organization
                .servers
                .iter()
                .chain(&account.connectors)
                .map(|server| {
                    let mut declaration = declare(server);
                    if matches!(server.binding, McpServerBindingRef::Managed { .. }) {
                        let entry = account
                            .organization
                            .loaded_entry(server.binding.server_name(), managed_file);
                        let loaded = entry.is_some();
                        declaration.account_sign_in = Some(McpAccountSignIn::Managed {
                            account: account.provider_account_id.clone(),
                            loaded,
                            may_have_remote_grant: entry
                                .as_ref()
                                .is_some_and(LoadedEntry::may_have_remote_grant),
                            revision: entry.and_then(|entry| entry.revision()),
                            verified_guest_roots: Vec::new(),
                        });
                        if !loaded && account.restrictions.has_list {
                            declaration.kept_out_by.push(exclusion(
                                None,
                                Some(account.provider_account_id.clone()),
                                &account.restrictions,
                            ));
                        } else if !loaded {
                            declaration.unreported_text = Some(SERVER_NOT_REPORTED_TEXT.to_owned());
                        }
                    }
                    mark_reports(
                        &mut declaration,
                        reports,
                        Some(&account.provider_account_id),
                        has_managed_mcp_file,
                    );
                    declaration
                })
                .collect();
            McpAccountServers {
                provider_account_id: account.provider_account_id.clone(),
                declarations: Some(declarations),
                root_loads: account_root_loads(&account.provider_account_id, reports),
            }
        })
        .collect();
    ClaudeMcpRanking {
        declarations,
        roots,
        server_policy,
        account_servers,
    }
}

/// A managed binding has one inventory identity. A distribution can use it only
/// where the same account's effective load confirms the complete declaration.
pub(super) fn verify_guest_roots(
    accounts: &mut [McpAccountServers],
    reports: &[Arc<ClaudeMcpLoad>],
    file: Option<&Map<String, Value>>,
) {
    for servers in accounts {
        servers
            .root_loads
            .extend(account_root_loads(&servers.provider_account_id, reports));
        for declaration in servers.declarations.iter_mut().flatten() {
            let Some(McpAccountSignIn::Managed {
                account,
                revision: Some(revision),
                verified_guest_roots,
                ..
            }) = &mut declaration.account_sign_in
            else {
                continue;
            };
            for report in reports {
                if report.account.as_ref() == Some(&*account)
                    && let Some(root) = &report.root
                    && report.managed_revision(&declaration.binding, file) == Some(*revision)
                {
                    verified_guest_roots.push(root.clone());
                }
            }
        }
    }
}

fn account_root_loads(
    account: &ProviderAccountId,
    reports: &[Arc<ClaudeMcpLoad>],
) -> HashMap<PlacedPath, McpAccountRootLoad> {
    reports
        .iter()
        .filter(|report| report.account.as_ref() == Some(account))
        .filter_map(|report| {
            let root = report.root.as_ref()?;
            Some((
                root.clone(),
                McpAccountRootLoad {
                    bindings: report.bindings.clone(),
                    disabled: report.disabled.clone(),
                    rejected_projects: report.restrictions.rejected.clone(),
                },
            ))
        })
        .collect()
}

fn exclusion(
    project_root: Option<PlacedPath>,
    provider_account_id: Option<ProviderAccountId>,
    restrictions: &ClaudeMcpRestrictions,
) -> McpPolicyKeepOut {
    McpPolicyKeepOut {
        project_root,
        origin: restrictions.has_organization_policy.then(|| {
            McpOverrideOrigin::ManagedLayer(McpManagedLayer {
                managed_layer: McpManagedLayerKind::OrganizationCloud,
                provider_account_id: provider_account_id.clone(),
                disabled_reason: None,
            })
        }),
        provider_account_id,
        policy: None,
    }
}

fn mark_reports(
    declaration: &mut McpServerDeclaration,
    reports: &[Arc<ClaudeMcpLoad>],
    account: Option<&ProviderAccountId>,
    has_managed_mcp_file: bool,
) {
    let binding = &declaration.binding;
    let Ok(name) = McpServerName::new(claude_reported_server_name(binding)) else {
        return;
    };
    let is_rooted = matches!(
        binding,
        McpServerBindingRef::Local { .. } | McpServerBindingRef::Project { .. }
    );
    let is_personal = is_rooted || matches!(binding, McpServerBindingRef::User { .. });
    let mut whole_home = None;
    let mut admitted_in_folder = false;
    for report in reports {
        if account.is_some() && report.account.as_ref() != account
            || account.is_none() && !is_personal && report.account.is_some()
            || account.is_none() && report.account.is_some() && !is_rooted && report.root.is_some()
            || report
                .root
                .as_ref()
                .map_or(is_rooted, |root| !is_declared_at(binding, root))
        {
            continue;
        }
        let winner = report.bindings.get(&name);
        if matches!(binding, McpServerBindingRef::Managed { .. })
            && account.is_some()
            && report.root.is_some()
            && winner.is_none()
            && report.restrictions.has_list
        {
            declaration.kept_out_by.push(exclusion(
                report.root.clone(),
                report.account.clone(),
                &report.restrictions,
            ));
            continue;
        }
        let rejected = matches!(binding, McpServerBindingRef::Project { .. })
            && report.restrictions.rejected.contains(&name);
        if let Some(root) = &report.root
            && (account.is_some() || report.account.is_none())
        {
            let origin = McpOverrideOrigin::Placed(root.clone());
            let superseded = winner.is_some_and(|winner| winner != binding);
            if superseded && !declaration.superseded_in.contains(&origin) {
                declaration.superseded_in.push(origin.clone());
            }
            // Rejection belongs to the project copy even if a different scope won.
            // A status switch belongs only to the server the provider reported.
            if (rejected || (!superseded && report.disabled.contains(&name)))
                && !declaration.disabled_in.contains(&origin)
            {
                declaration.disabled_in.push(origin);
            }
            admitted_in_folder |= !rejected && winner == Some(binding);
        }
        if has_managed_mcp_file || winner.is_some() || rejected {
            continue;
        }
        if matches!(binding, McpServerBindingRef::Plugin { .. })
            && report.root.is_none()
            && declaration.plugin_verdict.is_none()
        {
            declaration.unreported_text = Some(SERVER_NOT_REPORTED_TEXT.to_owned());
        }
        if !is_personal {
            continue;
        }
        if report.account.is_some() {
            if report
                .restrictions
                .invalid
                .iter()
                .any(|invalid| invalid == name.as_str())
            {
                continue;
            }
            // An account's omission has meaning only beside a successful personal load at
            // the same location. A live session is the sole source for a project.
            if !reports.iter().any(|own| {
                own.account.is_none()
                    && own.root == report.root
                    && own.bindings.get(&name) == Some(binding)
                    && !own.disabled.contains(&name)
            }) {
                continue;
            }
            if !report.restrictions.has_list && !report.restrictions.has_organization_policy {
                continue;
            }
            declaration.kept_out_by.push(exclusion(
                report.root.clone(),
                report.account.clone(),
                &report.restrictions,
            ));
        } else if report.restrictions.has_list {
            let marker = exclusion(report.root.clone(), None, &report.restrictions);
            if report.root.is_none() {
                whole_home = Some(marker);
            } else {
                declaration.kept_out_by.push(marker);
            }
        } else if is_rooted == report.root.is_some() {
            declaration.unreported_text = Some(SERVER_NOT_REPORTED_TEXT.to_owned());
        }
    }
    if let Some(marker) = whole_home
        && !admitted_in_folder
    {
        declaration.kept_out_by = vec![marker];
    }
}

/// Apply the person's current choices to every account, including servers not yet reported.
/// A status belongs to one winner, but a project switch follows the reported name.
pub(super) fn apply_project_switches(
    reading: &mut ProviderMcpServersReading,
    switches: &[(PlacedPath, ClaudeProjectSwitches)],
) {
    if switches.is_empty() {
        return;
    }
    let account_servers = reading
        .account_servers
        .iter_mut()
        .flat_map(|account| account.declarations.iter_mut().flatten());
    let mut by_name: HashMap<String, Vec<&mut McpServerDeclaration>> = HashMap::new();
    for row in reading.declarations.iter_mut().chain(account_servers) {
        by_name
            .entry(claude_reported_server_name(&row.binding))
            .or_default()
            .push(row);
    }
    for (root, choices) in switches {
        for (project_only, names) in [(false, &choices.disabled), (true, &choices.rejected)] {
            for name in names {
                for row in by_name.get_mut(name).into_iter().flatten() {
                    // A call can run in a different checkout of the same environment.
                    if (project_only && !matches!(row.binding, McpServerBindingRef::Project { .. }))
                        || binding_project(&row.binding)
                            .is_some_and(|(_, place)| place != root.place.as_ref())
                    {
                        continue;
                    }
                    let origin = McpOverrideOrigin::Placed(root.clone());
                    if !row.disabled_in.contains(&origin) {
                        row.disabled_in.push(origin);
                    }
                }
            }
        }
    }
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

/// A project or local binding belongs only to its own root. Other scopes reach every root.
pub(super) fn is_declared_at(binding: &McpServerBindingRef, root: &PlacedPath) -> bool {
    binding_project(binding)
        .is_none_or(|(path, place)| path == root.path.as_str() && place == root.place.as_ref())
}
