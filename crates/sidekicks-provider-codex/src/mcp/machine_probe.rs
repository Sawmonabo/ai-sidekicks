//! The machine probe: Codex starts the servers the daemon asks after in a throwaway conversation
//! at each place one is loaded, one place at a time, and reports how each started and which tools
//! it lists. The conversation is ephemeral and lives on a connection of its own, so it unloads,
//! and its servers stop, once that connection drops; it runs on the person's own Codex folder, on a
//! service whose unload delay the daemon sets.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_provider::driver::mcp_server::read::{
    McpProbeReading, McpProbeStart, McpProbeTarget, McpServerDeclaration, McpServersReadRequest,
};
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusEmission, McpServerStatusIngestResult,
};
use sidekicks_provider::driver::mcp_server::write::{ENTRY_SWITCH_MEMBER, McpServerEntry};
use tokio::time::Instant;

use crate::app_server_protocol::{
    AskForApproval, MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD, McpServerStatusDetail, SandboxMode,
    THREAD_START_METHOD, ThreadStartParams,
};
use crate::mcp::config::plugins::{CodexPluginServer, prepare_plugin_data};
use crate::mcp::config::server_name_at;
use crate::mcp::config::{CodexMcpConfigReading, CodexMcpRoot};
use crate::mcp::inspection::ListedServer;
use crate::mcp::status_list::{
    ServerScope, StartupReadings, list_codex_mcp_server_status_pages,
    list_codex_mcp_server_statuses, status_page, statuses_by_name,
};
use crate::service::command_line::compose_own_thread_unload;
use crate::service::supervisor::CodexService;
use crate::session::detached_conversation::{CodexDetachedFrames, CodexDetachedReceiver};
use crate::session::errors::CodexError;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::thread::view::read_thread;
use crate::tools::normalize_codex_mcp_server_status_notification;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

/// The servers one throwaway conversation starts, and the folder it starts in.
pub(crate) struct CodexMcpProbeSite {
    /// The folder: an attached root's, or the person's home folder.
    pub(crate) folder: PathBuf,
    /// The servers the probe reads.
    pub(crate) servers: Vec<CodexProbedServer>,
    /// The servers the person's config declares there that the probe does not read, switched off
    /// so they do not start.
    pub(crate) switched_off_names: Vec<McpServerName>,
}

/// One server the probe reads. It derives no `Debug`, since a sent entry holds credential values.
pub(crate) struct CodexProbedServer {
    /// The binding read.
    pub(crate) binding: McpServerBindingRef,
    /// A private or plugin declaration uses a free name when another transport occupies its own.
    pub(crate) wire_name: McpServerName,
    /// How the conversation is told to start it.
    pub(crate) start: CodexProbedServerStart,
    /// Whether Codex's requirements keep it from starting, so no startup notice is waited for and
    /// an entry the probe would send is not sent.
    pub(crate) is_kept_out: bool,
    /// Agent Plugin data needed by an admitted stdio declaration.
    data_folder: Option<PathBuf>,
}

/// How the probe's conversation is told to start one server.
pub(crate) enum CodexProbedServerStart {
    /// Codex loads it by its own config at the root; nothing is sent.
    LoadedByProvider,
    /// Its entry in the person's config is off and is switched on by its name.
    SwitchedOnByName,
    /// Its entry, as Codex's config takes it, credential values included.
    Sent(Map<String, Value>),
}

/// Only those declarations the requested probe names, with each binding's own transport.
pub(crate) fn codex_probe_targets(
    declarations: &[McpServerDeclaration],
    request: &McpServersReadRequest,
) -> Vec<McpProbeTarget> {
    declarations
        .iter()
        .filter_map(codex_probe_target)
        .filter(|target| request.probe.contains(&target.binding))
        .collect()
}

/// The conversations the probe of `targets` starts, each at a place one is loaded: a project's or
/// a root's own binding at its root; any other at the first attached root that loads it, else at
/// the person's home folder, where no attached root re-declares its name; a plugin's server, sent
/// whole, at a place where the plugin is enabled. Each starts with that place's merged settings,
/// switched on by name where the merge switches it off. A target no place loads, at a root that
/// is not attached, or a plugin's server no installed plugin declares, is logged and not probed.
pub(crate) fn plan_codex_mcp_probe(
    targets: &[McpProbeTarget],
    reading: &CodexMcpConfigReading,
    roots: &[CodexMcpRoot],
    home: &Path,
    plugin_servers: &[CodexPluginServer],
    private: &[(McpServerBindingRef, McpServerEntry)],
) -> Vec<CodexMcpProbeSite> {
    let mut places: Vec<(PathBuf, Option<&CodexMcpRoot>)> = if roots.is_empty() {
        vec![(home.to_path_buf(), None)]
    } else {
        roots
            .iter()
            .map(|root| (root.folder.clone(), Some(root)))
            .collect()
    };
    let mut servers_by_place: Vec<Vec<CodexProbedServer>> =
        places.iter().map(|_| Vec::new()).collect();
    for target in targets {
        let Some(place_index) = find_probe_place(target, reading, home, &mut places) else {
            continue;
        };
        servers_by_place.resize_with(places.len(), Vec::new);
        let plugin_server = plugin_servers
            .iter()
            .find(|server| server.declaration.binding == target.binding);
        let root = places[place_index].1;
        let isolated = reading.isolated.iter().find(|(place, binding, _)| {
            place.as_ref() == root.map(|root| &root.root) && binding == &target.binding
        });
        let start = match (target.start, isolated) {
            (_, Some((_, _, entry))) => {
                let mut members = entry.members().clone();
                members.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(true));
                CodexProbedServerStart::Sent(members)
            }
            (McpProbeStart::LoadedByProvider | McpProbeStart::SwitchedOnByName, None) => {
                // A place whose read did not find it loaded starts it as its declaration says.
                let is_switched_on = find_loaded_switch(reading, root, &target.binding)
                    .unwrap_or(target.start == McpProbeStart::LoadedByProvider);
                if is_switched_on {
                    CodexProbedServerStart::LoadedByProvider
                } else {
                    CodexProbedServerStart::SwitchedOnByName
                }
            }
            (McpProbeStart::DeclarationSent, None)
                if matches!(target.binding, McpServerBindingRef::Local { .. }) =>
            {
                let Some((_, entry)) = private
                    .iter()
                    .find(|(binding, _)| *binding == target.binding)
                else {
                    continue;
                };
                let mut members = entry.members().clone();
                members.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(true));
                CodexProbedServerStart::Sent(members)
            }
            (McpProbeStart::DeclarationSent, None) => {
                let Some(plugin_server) = plugin_server else {
                    tracing::warn!(
                        server = %target.binding.server_name().as_str(),
                        "no installed codex plugin declares a probe target; it is not probed"
                    );
                    continue;
                };
                let mut entry = plugin_server.compose_codex_entry();
                entry.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(true));
                CodexProbedServerStart::Sent(entry)
            }
        };
        let is_kept_out = match start {
            // Codex judges a sent entry as its config's own, by the top-level list.
            CodexProbedServerStart::Sent(_) => reading.refused_when_sent.contains(&target.binding),
            CodexProbedServerStart::LoadedByProvider | CodexProbedServerStart::SwitchedOnByName => {
                is_kept_out(reading, root, target.binding.server_name())
            }
        };
        // Each whole transport gets a fresh key when Codex would otherwise merge it.
        let mut wire_name = target.binding.server_name().clone();
        if matches!(start, CodexProbedServerStart::Sent(_))
            && (reading.declarations.iter().any(|decl| {
                !matches!(
                    decl.binding,
                    McpServerBindingRef::Local { .. } | McpServerBindingRef::Plugin { .. }
                ) && server_name_at(&decl.binding, root.map(|root| &root.root)) == Some(&wire_name)
            }) || servers_by_place[place_index]
                .iter()
                .any(|server| server.wire_name == wire_name))
        {
            let mut index = 0;
            loop {
                let name = format!("sidekicks_probe_{index}");
                if !reading
                    .declarations
                    .iter()
                    .any(|decl| decl.binding.server_name().as_str() == name)
                    && !servers_by_place[place_index]
                        .iter()
                        .any(|server| server.wire_name.as_str() == name)
                {
                    wire_name = McpServerName::new(name).expect("a probe name fits");
                    break;
                }
                index += 1;
            }
        }
        servers_by_place[place_index].push(CodexProbedServer {
            data_folder: plugin_server.and_then(|server| server.data_folder.clone()),
            wire_name,
            binding: target.binding.clone(),
            start,
            is_kept_out,
        });
    }
    places
        .into_iter()
        .zip(servers_by_place)
        .filter(|(_, servers)| !servers.is_empty())
        .map(|((folder, root), servers)| {
            let mut switched_off_names: Vec<McpServerName> = Vec::new();
            for declaration in &reading.declarations {
                if matches!(
                    declaration.binding,
                    McpServerBindingRef::Plugin { .. } | McpServerBindingRef::Local { .. }
                ) {
                    continue;
                }
                let Some(name) = server_name_at(&declaration.binding, root.map(|root| &root.root))
                else {
                    continue;
                };
                let is_probed = servers.iter().any(|server| &server.wire_name == name);
                if !is_probed && !switched_off_names.contains(name) {
                    switched_off_names.push(name.clone());
                }
            }
            CodexMcpProbeSite {
                folder,
                servers,
                switched_off_names,
            }
        })
        .collect()
}

/// Probes each of `sites` in turn on `service`, a probe's service on the person's own Codex
/// folder, each in a throwaway conversation on a connection of its own, dropped once its servers
/// are read. Fails as the service cannot be reached, or as Codex refuses a conversation or a read.
pub(crate) async fn probe_codex_mcp_servers(
    service: &CodexService,
    sites: Vec<CodexMcpProbeSite>,
) -> Result<Vec<McpProbeReading>, CodexError> {
    let mut readings = Vec::new();
    for mut site in sites {
        let mut admitted = Vec::new();
        for server in site.servers {
            if !server.is_kept_out
                && matches!(server.binding, McpServerBindingRef::Plugin { .. })
                && let CodexProbedServerStart::Sent(entry) = &server.start
            {
                let name = server.binding.server_name();
                let reported = ListedServer::get(service, &site.folder, name).await;
                if !reported.is_ok_and(|row| row.permits(name.as_str(), entry)) {
                    // Unknown is distinct from an explicit provider refusal.
                    readings.push(read_server(&server, None));
                    continue;
                }
            }
            admitted.push(server);
        }
        if admitted.is_empty() {
            continue;
        }
        site.servers = admitted;
        let (events, frames) = CodexDetachedFrames::new();
        let connection = service.open_detached_connection(events).await?;
        readings.extend(probe_site(service, connection, frames, &site).await?);
    }
    Ok(readings)
}

/// The probe target of `declaration`: a plugin's server sent whole, since only the daemon's plugin
/// home declares it; an entry its own config switches off switched on by name; every other loaded
/// by Codex's own config. `None` for a connector, which Codex does not declare.
fn codex_probe_target(declaration: &McpServerDeclaration) -> Option<McpProbeTarget> {
    let start = match &declaration.binding {
        McpServerBindingRef::Connector { .. } => return None,
        McpServerBindingRef::Plugin { .. } | McpServerBindingRef::Local { .. } => {
            McpProbeStart::DeclarationSent
        }
        McpServerBindingRef::User { .. }
        | McpServerBindingRef::Project { .. }
        | McpServerBindingRef::Managed { .. } => {
            let enabled = match &declaration.config {
                McpServerConfigView::Stdio { enabled, .. }
                | McpServerConfigView::Http { enabled, .. }
                | McpServerConfigView::Sse { enabled, .. } => *enabled,
                // Codex has no websocket server form, so the probe never starts one.
                McpServerConfigView::Ws { .. } | McpServerConfigView::Unknown { .. } => {
                    return None;
                }
            };
            if enabled == Some(false) {
                McpProbeStart::SwitchedOnByName
            } else {
                McpProbeStart::LoadedByProvider
            }
        }
    };
    Some(McpProbeTarget {
        binding: declaration.binding.clone(),
        start,
    })
}

// The index in `places` of the place `target` is probed at, the person's home folder added where
// it is the one place left; `None`, logged, where no place loads it.
fn find_probe_place(
    target: &McpProbeTarget,
    reading: &CodexMcpConfigReading,
    home: &Path,
    places: &mut Vec<(PathBuf, Option<&CodexMcpRoot>)>,
) -> Option<usize> {
    let binding = &target.binding;
    let found = match binding {
        McpServerBindingRef::Project {
            scope_ref, place, ..
        }
        | McpServerBindingRef::Local {
            scope_ref, place, ..
        } => places.iter().position(|(_, root)| {
            root.is_some_and(|root| root.root.path == *scope_ref && root.root.place == *place)
        }),
        McpServerBindingRef::Connector { .. } => None,
        McpServerBindingRef::Plugin { .. } => {
            let enabled = |root| {
                reading.session_configs.iter().any(|config| {
                    config.root.as_ref() == root
                        && config
                            .servers
                            .iter()
                            .any(|server| server.binding == *binding && server.is_enabled)
                })
            };
            places
                .iter()
                .position(|(_, root)| enabled(root.map(|root| &root.root)))
                .or_else(|| {
                    enabled(None).then(|| {
                        places.push((home.to_path_buf(), None));
                        places.len() - 1
                    })
                })
        }
        McpServerBindingRef::User { .. } | McpServerBindingRef::Managed { .. } => places
            .iter()
            .position(|(_, root)| {
                let root = root.map(|root| &root.root);
                reading
                    .loaded_servers
                    .iter()
                    .any(|loaded| loaded.root.as_ref() == root && loaded.binding == *binding)
            })
            .or_else(|| {
                // An administrator's declaration of the name loads over the person's everywhere.
                let is_taken_by_administrator = reading.loaded_servers.iter().any(|loaded| {
                    loaded.binding != *binding
                        && loaded.binding.server_name() == binding.server_name()
                        && matches!(loaded.binding, McpServerBindingRef::Managed { .. })
                });
                let has_home = places.iter().any(|(_, root)| root.is_none());
                (!is_taken_by_administrator && !has_home).then(|| {
                    places.push((home.to_path_buf(), None));
                    places.len() - 1
                })
            }),
    };
    if found.is_none() {
        tracing::warn!(
            server = %binding.server_name().as_str(),
            "no attached root or home folder loads a codex probe target; it is not probed"
        );
    }
    found
}

// Starts `site`'s conversation over `connection` to `service`, marked the driver's own there so its
// frames reach no session, waits for its servers to start, reads each, and drops the connection,
// which unloads the conversation at once. Fails as a request fails.
async fn probe_site(
    service: &CodexService,
    connection: CodexAppServerConnection,
    mut frames: CodexDetachedReceiver,
    site: &CodexMcpProbeSite,
) -> Result<Vec<McpProbeReading>, CodexError> {
    for server in &site.servers {
        if !server.is_kept_out && matches!(server.start, CodexProbedServerStart::Sent(_)) {
            prepare_plugin_data(server.data_folder.as_deref()).await?;
        }
    }
    let thread_id = start_probe_thread(
        service,
        &connection,
        &site.folder,
        compose_probe_overrides(site),
    )
    .await?;
    let mut statuses = wait_for_startups(&connection, &mut frames, &thread_id, site).await?;
    let readings = site
        .servers
        .iter()
        .map(|server| read_server(server, statuses.remove(&server.wire_name)))
        .collect();
    Ok(readings)
}

/// Starts an ephemeral conversation without sending a turn. The caller holds the detached
/// connection until the probe or sign-in ends. Fails if Codex cannot start the conversation.
pub(super) async fn start_probe_thread(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    folder: &Path,
    config: Map<String, Value>,
) -> Result<String, CodexError> {
    let claim = service.begin_thread_claim();
    let reply = connection
        .request(
            THREAD_START_METHOD,
            &ThreadStartParams {
                cwd: Some(folder.to_string_lossy().into_owned()),
                ephemeral: Some(true),
                sandbox: Some(SandboxMode::ReadOnly),
                approval_policy: Some(AskForApproval::Never),
                config: Some(config),
                ..ThreadStartParams::default()
            },
        )
        .await?;
    let thread_id = read_thread(&reply, THREAD_START_METHOD)?.id;
    claim.mark_own(thread_id.clone());
    Ok(thread_id)
}

// The probe sends selected plugin servers as standalone entries, so Codex need not load
// the rest of the plugins. A single server table preserves names containing dots.
fn compose_probe_overrides(site: &CodexMcpProbeSite) -> Map<String, Value> {
    let mut servers: Map<String, Value> = site
        .switched_off_names
        .iter()
        .map(|name| {
            (
                name.as_str().to_owned(),
                json!({ ENTRY_SWITCH_MEMBER: false }),
            )
        })
        .collect();
    for server in &site.servers {
        let entry = match &server.start {
            CodexProbedServerStart::LoadedByProvider => continue,
            CodexProbedServerStart::SwitchedOnByName => json!({ ENTRY_SWITCH_MEMBER: true }),
            CodexProbedServerStart::Sent(_) if server.is_kept_out => continue,
            CodexProbedServerStart::Sent(entry) => Value::Object(entry.clone()),
        };
        servers.insert(server.wire_name.as_str().to_owned(), entry);
    }
    Map::from_iter([
        (MCP_SERVERS_KEY.to_owned(), Value::Object(servers)),
        ("features.plugins".to_owned(), Value::Bool(false)),
        compose_own_thread_unload(),
    ])
}

// A dormant server reports notStarted and sends no startup notice until its first caller.
// Only a server still starting after the first read needs a notice and a fresh tool list.
async fn wait_for_startups(
    connection: &CodexAppServerConnection,
    frames: &mut CodexDetachedReceiver,
    thread_id: &str,
    site: &CodexMcpProbeSite,
) -> Result<HashMap<McpServerName, McpServerStatusEmission>, CodexError> {
    let wanted: HashSet<_> = site
        .servers
        .iter()
        .filter(|server| !server.is_kept_out)
        .map(|server| server.wire_name.as_str())
        .collect();
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let mut statuses = Vec::new();
    let mut pending = HashSet::new();
    list_codex_mcp_server_status_pages(
        connection,
        Some(thread_id),
        None,
        McpServerStatusDetail::ToolsAndAuthOnly,
        |rows| {
            let (_, entries) = status_page(rows);
            for (scope, row, emission) in entries {
                if !wanted.contains(emission.server_name.as_str()) {
                    continue;
                }
                let key = (emission.server_name.clone(), scope);
                if key.1 != ServerScope::Unknown
                    && row
                        .and_then(|row| row.get("runtimeStatus"))
                        .and_then(Value::as_str)
                        == Some("starting")
                {
                    pending.insert(key.clone());
                }
                statuses.push((key, emission));
            }
        },
    )
    .await?;
    // Bound the wait for a missing report. Codex applies each server's own timeout.
    let deadline = Instant::now() + CODEX_REQUEST_TIMEOUT;
    let mut settled = HashMap::new();
    while !pending.is_empty() {
        let Ok(Some((method, params))) = tokio::time::timeout_at(deadline, frames.recv()).await
        else {
            frames.check()?;
            break;
        };
        if method != MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD {
            continue;
        }
        let Ok(notice) = serde_json::from_str::<Value>(params.get()) else {
            continue;
        };
        if notice.get("threadId").and_then(Value::as_str) != Some(thread_id) {
            continue;
        }
        let result = normalize_codex_mcp_server_status_notification(&notice);
        log_rejections(&result);
        for emission in result.emissions {
            let key = (emission.server_name.clone(), ServerScope::read(&notice));
            if emission.reading != McpServerReading::Observed(McpServerStatus::Starting)
                && pending.remove(&key)
            {
                settled.insert(key, emission);
            }
        }
    }
    if !settled.is_empty() {
        let listed = list_codex_mcp_server_statuses(connection, thread_id, &[]).await?;
        for (scope, mut row) in listed.rows {
            let key = (row.server_name.clone(), scope);
            if let Some(notice) = settled.get_mut(&key) {
                if row.reading == McpServerReading::Observed(McpServerStatus::Starting) {
                    row.reading = notice.reading;
                }
                if row.reading == notice.reading {
                    row.failure_text = notice.failure_text.take();
                }
                *notice = row;
            }
        }
    }
    let rows = statuses.into_iter().map(|(key, row)| {
        let updated = settled.remove(&key).unwrap_or(row);
        (key.1, updated)
    });
    Ok(statuses_by_name(rows, &StartupReadings::new()))
}

fn read_server(
    server: &CodexProbedServer,
    listed: Option<McpServerStatusEmission>,
) -> McpProbeReading {
    let (reading, failure_text, tools) = if server.is_kept_out {
        (McpServerReading::SwitchedOff, None, Vec::new())
    } else if let Some(emission) = listed {
        (
            emission.reading,
            emission.failure_text,
            emission.tools.unwrap_or_default(),
        )
    } else {
        tracing::warn!(
            server = %server.wire_name.as_str(),
            "codex listed no status for a probed mcp server; its status is unknown"
        );
        (
            McpServerReading::Observed(McpServerStatus::Unknown),
            None,
            Vec::new(),
        )
    };
    McpProbeReading {
        binding: server.binding.clone(),
        managed_account: None,
        reading,
        failure_text,
        tools,
    }
}

fn log_rejections(result: &McpServerStatusIngestResult) {
    for rejection in &result.rejections {
        tracing::warn!(
            reason = %rejection.reason,
            "a codex mcp server status from the probe was refused"
        );
    }
}

// Whether the merge at `root`, or at the person's home folder where `root` is `None`, switches
// `binding` on, where that place's read found it loaded there.
fn find_loaded_switch(
    reading: &CodexMcpConfigReading,
    root: Option<&CodexMcpRoot>,
    binding: &McpServerBindingRef,
) -> Option<bool> {
    let root = root.map(|root| &root.root);
    reading
        .loaded_servers
        .iter()
        .find(|loaded| loaded.root.as_ref() == root && loaded.binding == *binding)
        .map(|loaded| loaded.is_switched_on)
}

// Whether Codex's requirements keep `name` from starting at `root`, or at the person's home folder
// where `root` is `None`, as the reading keeps it out there.
fn is_kept_out(
    reading: &CodexMcpConfigReading,
    root: Option<&CodexMcpRoot>,
    name: &McpServerName,
) -> bool {
    match root {
        Some(root) => reading
            .roots
            .iter()
            .find(|read| read.root == root.root)
            .is_some_and(|read| read.kept_out_server_names.contains(name)),
        None => reading.home_kept_out_server_names.contains(name),
    }
}

#[cfg(test)]
mod tests;
