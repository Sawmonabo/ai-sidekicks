//! The native process applies policy before the daemon can offer a signed-in SDK server.
//! An SDK entry alone is never evidence that Claude Code still admits its underlying server.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::mcp_server::resources::{McpServerReach, not_a_session_server};
use sidekicks_provider::driver::mcp_server::status::{
    FAILURE_TEXT_MAX_CODE_POINTS, McpServerReading, McpServerStatusIngestResult,
    McpServerStatusProducer, McpToolSettings,
};
use sidekicks_provider::port::tool_server_route::FrontedServer;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use crate::lifecycle::ClaudeDriver;
use crate::mcp::loads::ClaudeMcpLoad;
use crate::mcp::organization::{MANAGED_SETTINGS_SOURCE, read_claude_organization_servers};
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeMcpSetServersReply, ClaudeSettingsReply, ClaudeToolServerEntry,
};
use crate::session::transport::mcp_status::{
    ClaudeMcpServerStatus, ClaudeMcpServerStatusConfig, ClaudeMcpServerStatusRow,
    ClaudeMcpStatusReply,
};
use crate::spawn::settings::launch_held::ClaudeHeldPrograms;
use crate::tools::ClaudeAgentTools;

impl LiveClaudeSession {
    /// Keep the deny by name, but report a refusal only for the same provider declaration.
    pub(crate) fn record_program_bindings(
        &self,
        reply: &ClaudeMcpStatusReply,
        held: &mut ClaudeHeldPrograms,
    ) {
        let mut readings = lock(&self.mcp_server_readings);
        if let Some(sources) = reply.address_sources() {
            readings.address_sources = Arc::new(sources);
        }
        let current = reply.servers.as_ref().map(|rows| {
            ClaudeMcpLoad::read(
                &rows.0,
                self.spawn_bound_legs
                    .on_mcp_server_status
                    .as_ref()
                    .and_then(|sink| sink.project_root()),
                Some(self.admitted_provider_account_id()),
                &readings.local_server_names,
                readings.restrictions.clone(),
            )
        });
        // Keep the last known connections too. A missing or partial status list
        // cannot prove Claude Code disconnected a running local program.
        if let Some(load) = &current {
            for name in reply.stdio_server_names() {
                held.entry(name.to_owned()).or_insert_with(|| {
                    load.bindings
                        .get(&McpServerName::new(name.to_owned()).ok()?)
                        .cloned()
                });
            }
        }
        for name in &readings.programs {
            held.entry(name.clone()).or_insert_with(|| {
                readings
                    .bindings
                    .get(&McpServerName::new(name.clone()).ok()?)
                    .cloned()
            });
        }
    }

    /// Installs only the remote entries this very process loaded and left enabled. The provider
    /// keeps its own native rows, including every server with provider-managed credentials.
    pub(super) async fn update_mcp_routes(
        &self,
        reply: &ClaudeMcpStatusReply,
        sink: &McpServerStatusProducer,
        read: &mut McpServerStatusIngestResult,
    ) {
        let Some(rows) = reply.servers.as_ref().map(|list| list.0.as_slice()) else {
            return;
        };
        let agent = ClaudeAgentTools::of(&self.spawn_bound_legs);
        let selected = |name: &McpServerName| {
            agent.as_ref().is_none_or(|tools| {
                tools
                    .server_names()
                    .any(|selected| selected == name.as_str())
            })
        };
        let (bindings, mut omitted) = {
            let readings = lock(&self.mcp_server_readings);
            let mut load = ClaudeMcpLoad::read(
                rows,
                sink.project_root(),
                Some(self.admitted_provider_account_id()),
                &readings.local_server_names,
                readings.restrictions.clone(),
            );
            load.restrictions
                .invalid
                .clone_from(&readings.invalid_servers);
            let bindings = load.bindings.clone();
            let place = self
                .spawn_bound_legs
                .guest
                .as_ref()
                .map(|guest| guest.place.clone());
            let mut omitted = BTreeMap::new();
            if let Some(off) = self.launch_held.sandbox_switch_offs() {
                omitted = readings.loads.omitted_programs(&load, place.clone());
                omitted.retain(|name, binding| {
                    selected(name)
                        && !off.iter().any(|held| held == name.as_str())
                        && !self
                            .launch_held
                            .withheld_users()
                            .iter()
                            .any(|held| held == name.as_str())
                        && !read.emissions.iter().any(|row| row.server_name == *name)
                        && readings
                            .omitted
                            .as_ref()
                            .is_none_or(|known| known.get(name) == Some(&*binding))
                });
            }
            // An app-only launch exclusion says nothing about an organization's policy.
            if load.root.is_some()
                && !self.launch_held.excludes_programs()
                && !self.launch_held.uses_launch_switches()
                && self
                    .spawn_bound_legs
                    .agent_settings
                    .as_ref()
                    .is_none_or(|agent| agent.tool_allowlist.is_none())
            {
                readings.loads.record(load, place);
            }
            (bindings, omitted)
        };
        let mut blocked: BTreeSet<_> = match sink.read_servers_off_for_runs().await {
            Ok(off) => off
                .iter()
                .filter_map(|binding| {
                    let name = McpServerName::new(claude_reported_server_name(binding)).ok()?;
                    bindings
                        .get(&name)
                        .or_else(|| omitted.get(&name))
                        .is_none_or(|current| current == binding)
                        .then_some(name)
                })
                .collect(),
            Err(error) => {
                omitted.clear();
                self.route_failure("the server switches read", &io::Error::other(error));
                bindings
                    .keys()
                    .cloned()
                    .chain(read.emissions.iter().map(|row| row.server_name.clone()))
                    .collect()
            }
        };
        let settings = if bindings.is_empty() {
            Some(McpToolSettings::default())
        } else {
            match sink.read_tool_overrides(bindings.clone()).await {
                Ok(settings) => Some(settings),
                Err(error) => {
                    self.route_failure("the tool settings read", &io::Error::other(error));
                    None
                }
            }
        };
        let (mut lifetimes, overrides) = match settings {
            Some(settings) => (settings.lifetimes, Some(settings.overrides)),
            None => (HashMap::new(), None),
        };
        {
            let mut readings = lock(&self.mcp_server_readings);
            if readings.is_ended {
                return;
            }
            // Report the omission to the status owner only. It must never create a tool
            // route, resource grant, lifetime or provider reconnect target.
            let mut reported = bindings.clone();
            reported.extend(omitted.clone());
            readings
                .disabled_programs
                .retain(|name, original| reported.get(name) == Some(&*original));
            sink.replace_reported_bindings(reported);
            readings.omitted = Some(omitted);
            // A status refresh keeps the same process and its original native connections.
            for (name, lifetime) in &readings.lifetimes {
                if bindings
                    .get(name)
                    .is_some_and(|binding| Some(binding) == readings.bindings.get(name))
                {
                    lifetimes.insert(name.clone(), lifetime.clone());
                    if !lifetime.is_current() {
                        blocked.insert(name.clone());
                    }
                }
            }
            readings.lifetimes.clone_from(&lifetimes);
            readings.bindings.clone_from(&bindings);
            readings.programs = reply.stdio_server_names().map(str::to_owned).collect();
            blocked.extend(readings.blocked_until_relaunch.iter().cloned());
            readings.blocked_for_runs.clone_from(&blocked);
            readings.overrides.clone_from(&overrides);
            readings.tools.clear();
        }
        let Some(servers) = &self.tool_servers else {
            return;
        };
        let managed = self.managed_transports(rows).await;
        let installed = lock(&self.mcp_server_readings).installed.clone();
        let mut eligible = BTreeSet::new();
        let mut offered = Vec::new();
        let mut reaches = HashMap::new();
        let mut changed = BTreeSet::new();
        for row in rows {
            if matches!(row.status, None | Some(ClaudeMcpServerStatus::Disabled)) {
                continue;
            }
            let Some(name) = row
                .name
                .as_ref()
                .and_then(|name| McpServerName::new(name.clone()).ok())
            else {
                continue;
            };
            let Some(binding) = bindings.get(&name) else {
                continue;
            };
            if blocked.contains(&name) || !selected(&name) || self.is_program_excluded(&name) {
                continue;
            }
            eligible.insert(name.as_str().to_owned());
            let reach = if row.origin() == Some(MANAGED_SETTINGS_SOURCE) {
                managed.get(&name).cloned()
            } else {
                row.config.as_ref().and_then(|config| {
                    config.http_reach(
                        self.spawn_bound_legs
                            .guest
                            .as_ref()
                            .map(|guest| guest.place.clone()),
                    )
                })
            };
            let Some(reach) = reach else {
                continue;
            };
            let disabled_tools = overrides
                .as_ref()
                .and_then(|rows| rows.get(&name))
                .into_iter()
                .flatten()
                .filter(|row| row.enabled == Some(false))
                .map(|row| row.tool_name.as_str().to_owned())
                .collect();
            let server = FrontedServer {
                provider_name: name.clone(),
                binding: binding.clone(),
                launch_revision: None,
                adoption_receipt: None,
                lifetime: lifetimes.get(&name).cloned(),
                live_overrides: overrides
                    .as_ref()
                    .map(|rows| rows.get(&name).cloned().unwrap_or_default().into()),
                reach: reach.clone(),
                status: Some(Arc::clone(sink)),
                // An unreadable grant must not expose every tool on the signed-in route.
                enabled_tools: overrides.is_none().then(Vec::new),
                disabled_tools,
            };
            if installed.contains(name.as_str())
                && servers
                    .connection(name.as_str())
                    .is_none_or(|old| !old.matches(&server))
            {
                changed.insert(server.provider_name.as_str().to_owned());
            }
            reaches.insert(name, reach);
            offered.push(server);
        }

        if !changed.is_empty() {
            // The SDK retains the previous route until the name is removed. If Claude Code
            // refuses the change, retire the stale connections on the daemon's side anyway.
            let kept: BTreeSet<_> = installed
                .difference(&changed)
                .filter(|name| eligible.contains(*name))
                .cloned()
                .collect();
            if !self.install_sdk_servers(kept.clone(), read).await {
                offered.retain(|server| kept.contains(server.provider_name.as_str()));
                reaches.retain(|name, _| kept.contains(name.as_str()));
            }
        }
        if let Err(error) = servers.front(offered.clone()).await {
            self.route_failure("the signed-in tool server registration", &error);
            if let Err(error) = servers.front(Vec::new()).await {
                self.route_failure("retiring stale tool server registrations", &error);
            }
            lock(&self.mcp_server_readings).fronted.clear();
            return;
        }
        let names = servers
            .server_names()
            .into_iter()
            .filter(|name| name != DAEMON_TOOL_SERVER_NAME)
            .collect::<BTreeSet<_>>();
        if names != installed || !changed.is_empty() {
            self.install_sdk_servers(names.clone(), read).await;
        }
        let accepted = {
            let mut readings = lock(&self.mcp_server_readings);
            reaches.retain(|name, _| {
                readings.installed.contains(name.as_str()) && names.contains(name.as_str())
            });
            readings.fronted = reaches;
            readings.installed.clone()
        };
        if !names.is_subset(&accepted) {
            offered.retain(|server| accepted.contains(server.provider_name.as_str()));
            if let Err(error) = servers.front(offered).await {
                self.route_failure("the refused tool server cleanup", &error);
            }
        }
        // Removing an SDK name clears that name's tools from Claude Code. Restore them from
        // the admitted native connection only if the server is still switched on.
        for name in installed.difference(&accepted) {
            if !eligible.contains(name) {
                continue;
            }
            let Ok(server) = McpServerName::new(name.clone()) else {
                continue;
            };
            let _permission = hold_claude_permission_sends(self.session_id).await;
            let blocked =
                lock(&self.mcp_server_readings).blocks_access(&server, &self.launch_held, None);
            if !blocked
                && let Err(error) = self
                    .channel
                    .send_control_request(ClaudeControlRequest::McpReconnect {
                        server_name: name.clone(),
                    })
                    .await
            {
                self.route_failure("the native tool server reconnect", &error);
            }
        }
    }

    // A managed status masks the address. Only the same process's effective settings may fill it.
    async fn managed_transports(
        &self,
        rows: &[ClaudeMcpServerStatusRow],
    ) -> BTreeMap<McpServerName, McpServerReach> {
        if !rows
            .iter()
            .any(|row| row.origin() == Some(MANAGED_SETTINGS_SOURCE))
        {
            return BTreeMap::new();
        }
        let answer = match self
            .channel
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                self.route_failure("the managed server settings read", &error);
                return BTreeMap::new();
            }
        };
        let settings = ClaudeSettingsReply::read(answer.response.as_deref());
        read_claude_organization_servers(rows, settings.effective.as_ref())
            .entries
            .into_iter()
            .filter_map(|(name, entry)| {
                let config = ClaudeMcpServerStatusConfig::read_managed(Value::Object(entry))?;
                let distribution = self
                    .spawn_bound_legs
                    .guest
                    .as_ref()
                    .map(|guest| guest.place.clone());
                Some((name, config.http_reach(distribution)?))
            })
            .collect()
    }

    async fn install_sdk_servers(
        &self,
        mut names: BTreeSet<String>,
        read: &mut McpServerStatusIngestResult,
    ) -> bool {
        let servers = names
            .iter()
            .map(String::as_str)
            .chain([DAEMON_TOOL_SERVER_NAME])
            .map(|name| {
                (
                    name.to_owned(),
                    ClaudeToolServerEntry::Sdk {
                        name: name.to_owned(),
                    },
                )
            })
            .collect();
        let answer = match self
            .channel
            .send_control_request(ClaudeControlRequest::McpSetServers { servers })
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                self.route_failure("the signed-in tool server setup", &error);
                let refused = match &error {
                    ClaudeSessionError::ControlRequestRefused { provider_error, .. } => Some(
                        sanitize_failure_reason(provider_error, FAILURE_TEXT_MAX_CODE_POINTS),
                    ),
                    _ => None,
                };
                let installed = &lock(&self.mcp_server_readings).installed;
                for row in &mut read.emissions {
                    let name = row.server_name.as_str();
                    if names.contains(name) && !installed.contains(name) {
                        row.reading = McpServerReading::Observed(McpServerStatus::Failed);
                        row.failure_text.clone_from(&refused);
                        row.tools = None;
                    }
                }
                return false;
            }
        };
        let Some(reply) = ClaudeMcpSetServersReply::read(answer.response.as_deref()) else {
            self.route_failure(
                "the signed-in tool server setup",
                &io::Error::other("Claude Code returned no server registration report."),
            );
            return false;
        };
        for (name, error) in reply.errors {
            names.remove(&name);
            let reason = error
                .as_str()
                .map(|text| sanitize_failure_reason(text, FAILURE_TEXT_MAX_CODE_POINTS));
            if let Some(row) = read
                .emissions
                .iter_mut()
                .find(|row| row.server_name.as_str() == name)
            {
                row.reading = McpServerReading::Observed(McpServerStatus::Failed);
                row.failure_text = reason;
                row.tools = None;
            }
        }
        lock(&self.mcp_server_readings).installed = names;
        true
    }

    fn route_failure(&self, step: &str, error: &(dyn std::error::Error + 'static)) {
        record_unheard_claude_failure(
            DriverDiagnosticKind::ProcessReportFailed,
            self.session_id,
            step,
            error,
        );
    }
}

impl ClaudeDriver {
    /// Reopens only the requested conversation's current binding and reports the fresh result.
    pub(crate) async fn reconnect_server(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
        binding: McpServerBindingRef,
    ) -> Result<(), DriverError> {
        let parts = self
            .agents
            .for_binding(&binding_id)
            .map_or_else(|| self.parts().cloned(), Ok)?;
        let live = parts.run_start.live_session(session_id)?;
        let server_name = claude_reported_server_name(&binding);
        let missing = || DriverError::from(not_a_session_server(binding.server_name()));
        let name = McpServerName::new(server_name.clone()).map_err(|_| missing())?;
        let permission = hold_claude_permission_sends(session_id).await;
        let blocked = lock(&live.mcp_server_readings).blocks_access(&name, &live.launch_held, None);
        if live
            .spawn_bound_legs
            .on_mcp_server_status
            .as_ref()
            .and_then(|sink| sink.binding_id())
            .as_ref()
            != Some(&binding_id)
            || blocked
            || live
                .mcp_binding(&name)
                .is_none_or(|(current, enabled)| current != binding || !enabled)
        {
            return Err(missing());
        }
        let answer = live
            .channel
            .send_control_request(ClaudeControlRequest::McpReconnect { server_name })
            .await;
        drop(permission);
        live.read_mcp_status().await;
        answer.map(|_| ()).map_err(|error| {
            if let ClaudeSessionError::ControlRequestRefused { provider_error, .. } = &error {
                let reason = sanitize_failure_reason(provider_error, FAILURE_TEXT_MAX_CODE_POINTS);
                return DriverError::from(sidekicks_ipc::domain_error::DomainError::new(
                    reason,
                    sidekicks_contracts::jsonrpc::refusal::RefusalCode::ProviderUnavailable,
                ));
            }
            DriverError::from(error)
        })
    }
}
