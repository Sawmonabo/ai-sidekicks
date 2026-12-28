//! The native process applies policy before the daemon can offer a signed-in SDK server.
//! An SDK entry alone is never evidence that Claude Code still admits its underlying server.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::mcp_server::resources::{
    McpServerReach, McpToolTimeout, not_a_session_server,
};
use sidekicks_provider::driver::mcp_server::status::{
    FAILURE_TEXT_MAX_CODE_POINTS, McpServerReading, McpServerStatusIngestResult,
    McpServerStatusProducer, McpToolSettings,
};
use sidekicks_provider::port::tool_server_route::FrontedServer;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeMcpDeclarations, ClaudeMcpServerReadings};
use crate::lifecycle::ClaudeDriver;
use crate::mcp::loads::{ClaudeMcpLoad, ClaudeMcpRestrictions, report_folder};
use crate::mcp::organization::{MANAGED_SETTINGS_SOURCE, read_claude_organization_servers};
use crate::mcp::precedence::claude_reported_server_name;
use crate::mcp::timeouts::{ClaudeMcpTimeouts, ClaudeTimeoutDeclarations};
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeMcpSetServersReply, ClaudeSettingsReply, ClaudeToolServerEntry,
};
use crate::session::transport::mcp_status::{
    ClaudeMcpServerStatus, ClaudeMcpServerStatusConfig, ClaudeMcpServerStatusRow,
    ClaudeMcpStatusReply,
};
use crate::tools::ClaudeAgentTools;

impl LiveClaudeSession {
    // The SDK route has no transferable spawn credentials. A task on it may
    // continue under the same caller, payer, working folder and permissions.
    fn task_caller(&self) -> blake3::Hash {
        let legs = &self.spawn_bound_legs;
        let level = lock(&self.settings)
            .execution_posture
            .as_ref()
            .map(ExecutionPosture::permission_level);
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(
            &mut hash,
            &(
                self.admitted_provider_account_id(),
                legs.working_directory.as_os_str().as_encoded_bytes(),
                legs.agent.as_ref().map(|agent| agent.agent_id),
                legs.agent_settings
                    .as_ref()
                    .and_then(|settings| settings.tool_allowlist.as_ref()),
                legs.agent_settings
                    .as_ref()
                    .and_then(crate::tools::native_access),
                level,
            ),
        )
        .expect("server caller fields serialize");
        hash.finalize()
    }

    fn mcp_load(
        &self,
        rows: &[ClaudeMcpServerStatusRow],
        sink: &McpServerStatusProducer,
        readings: &ClaudeMcpServerReadings,
        restrictions: &ClaudeMcpRestrictions,
    ) -> ClaudeMcpLoad {
        let project = sink.project_root();
        let legs = &self.spawn_bound_legs;
        let place = legs.guest.as_ref().map(|guest| &guest.place);
        let folder = project
            .as_ref()
            .filter(|project| project.place.as_ref() == place)
            .and_then(|_| report_folder(&legs.working_directory, place));
        let mut load = ClaudeMcpLoad::read(
            rows,
            project.as_ref(),
            folder,
            Some(self.admitted_provider_account_id()),
            &readings.local_server_names,
            restrictions.clone(),
        );
        load.restrictions
            .invalid
            .clone_from(&readings.invalid_servers);
        load
    }

    /// Installs only the remote entries this very process loaded and left enabled. The provider
    /// keeps its own native rows, including every server with provider-managed credentials.
    pub(super) async fn update_mcp_routes(
        &self,
        reply: &ClaudeMcpStatusReply,
        sink: &McpServerStatusProducer,
        read: &mut McpServerStatusIngestResult,
        declarations: &ClaudeMcpDeclarations,
    ) {
        let Some(rows) = reply.servers.as_ref().map(|list| list.0.as_slice()) else {
            return;
        };
        let Some(restrictions) = declarations.as_ref() else {
            return;
        };
        let bindings = {
            let readings = lock(&self.mcp_server_readings);
            if !readings.is_current(declarations) {
                return;
            }
            let load = self.mcp_load(rows, sink, &readings, restrictions);
            let bindings = load.bindings.clone();
            // An app-only launch exclusion says nothing about an organization's policy.
            if load.root.is_some()
                && !self.launch_held.uses_launch_switches()
                && ClaudeAgentTools::of(&self.spawn_bound_legs).is_none()
            {
                readings.loads.record(
                    load,
                    self.spawn_bound_legs
                        .guest
                        .as_ref()
                        .map(|guest| guest.place.clone()),
                );
            }
            bindings
        };
        let mut blocked: BTreeSet<_> = match sink.read_servers_off_for_runs().await {
            Ok(off) => off
                .iter()
                .filter_map(|binding| {
                    let name = McpServerName::new(claude_reported_server_name(binding)).ok()?;
                    bindings
                        .get(&name)
                        .is_none_or(|current| current == binding)
                        .then_some(name)
                })
                .collect(),
            Err(error) => {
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
            if !readings.is_current(declarations) {
                return;
            }
            sink.replace_reported_bindings(bindings.clone());
            // A status refresh keeps the same process and its original native connections.
            for (name, binding) in &bindings {
                if readings.bindings.get(name) == Some(binding)
                    && let Some(lifetime) = readings.lifetimes.get(name)
                {
                    lifetimes.insert(name.clone(), lifetime.clone());
                }
                if !sink.permits_binding(binding)
                    || lifetimes
                        .get(name)
                        .is_some_and(|lifetime| !lifetime.is_current())
                {
                    blocked.insert(name.clone());
                }
            }
            // Until report_mcp_servers publishes this answer, the previous statuses
            // cannot describe the declarations below.
            readings.confirmed_status = false;
            readings.lifetimes.clone_from(&lifetimes);
            readings.blocked_until_relaunch.retain(|name, original| {
                original
                    .as_ref()
                    .is_none_or(|lifetime| lifetimes.get(name) == Some(lifetime))
            });
            blocked.extend(readings.blocked_until_relaunch.keys().cloned());
            readings.blocked_for_runs.clone_from(&blocked);
            readings.update_resources(rows, &bindings, None);
            readings.bindings.clone_from(&bindings);
            readings.overrides.clone_from(&overrides);
            readings.tools.clear();
        }
        let Some(servers) = &self.tool_servers else {
            return;
        };
        let legs = &self.spawn_bound_legs;
        let timeouts = restrictions
            .timeouts
            .with_environment(&legs.spawn_environment, legs.path_rules());
        let managed = self.managed_transports(rows, timeouts).await;
        let agent = ClaudeAgentTools::of(&self.spawn_bound_legs);
        let (installed, files) = {
            let readings = lock(&self.mcp_server_readings);
            if !readings.is_current(declarations) {
                return;
            }
            (
                readings.installed.clone(),
                readings.declaration_files.clone(),
            )
        };
        let mut entries = ClaudeTimeoutDeclarations::new(legs, files.as_ref());
        let mut eligible = BTreeSet::new();
        let mut offered = Vec::new();
        let caller = self.task_caller();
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
            if blocked.contains(&name)
                || agent
                    .as_ref()
                    .is_some_and(|tools| !tools.allows_binding(&bindings, binding))
            {
                continue;
            }
            eligible.insert(name.as_str().to_owned());
            let reach = if row.origin() == Some(MANAGED_SETTINGS_SOURCE) {
                managed.get(&name).cloned()
            } else {
                let Some(config) = &row.config else { continue };
                let timeout = if let Some(url) = config.timeout_lookup_url() {
                    match entries.read(binding, url).await {
                        Ok(timeout) => timeout,
                        Err(error) => {
                            self.route_failure("the server timeout read", &error);
                            None
                        }
                    }
                } else {
                    None
                };
                config.http_reach(
                    legs.guest.as_ref().map(|guest| guest.place.clone()),
                    timeouts,
                    timeout,
                )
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
                in_process_caller: Some(caller),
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

        drop(entries);
        if !lock(&self.mcp_server_readings).is_current(declarations) {
            return;
        }
        if !changed.is_empty() {
            // The SDK retains the previous route until the name is removed. If Claude Code
            // refuses the change, retire the stale connections on the daemon's side anyway.
            let kept: BTreeSet<_> = installed
                .difference(&changed)
                .filter(|name| eligible.contains(*name))
                .cloned()
                .collect();
            if !self.install_sdk_servers(kept.clone(), &reaches, read).await {
                offered.retain(|server| kept.contains(server.provider_name.as_str()));
                reaches.retain(|name, _| kept.contains(name.as_str()));
            }
        }
        if !lock(&self.mcp_server_readings).is_current(declarations) {
            return;
        }
        if let Err(error) = servers.front(offered.clone()).await {
            self.route_failure("the signed-in tool server registration", &error);
            if let Err(error) = servers.front(Vec::new()).await {
                self.route_failure("retiring stale tool server registrations", &error);
            }
            lock(&self.mcp_server_readings).fronted.clear();
            return;
        }
        if !lock(&self.mcp_server_readings).is_current(declarations) {
            return;
        }
        let names = servers
            .server_names()
            .into_iter()
            .filter(|name| name != DAEMON_TOOL_SERVER_NAME)
            .collect::<BTreeSet<_>>();
        if names != installed || !changed.is_empty() {
            self.install_sdk_servers(names.clone(), &reaches, read)
                .await;
        }
        let accepted = {
            let mut readings = lock(&self.mcp_server_readings);
            if !readings.is_current(declarations) {
                return;
            }
            reaches.retain(|name, _| {
                readings.installed.contains(name.as_str()) && names.contains(name.as_str())
            });
            if let Some(resources) = &mut readings.resources {
                resources.retain(|name, _| !reaches.contains_key(name));
            }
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
        let mut reconnected = BTreeSet::new();
        for name in installed.difference(&accepted) {
            if !eligible.contains(name) {
                continue;
            }
            if !lock(&self.mcp_server_readings).is_current(declarations) {
                return;
            }
            reconnected.insert(name.as_str());
            if let Err(error) = self
                .channel
                .send_control_request(ClaudeControlRequest::McpReconnect {
                    server_name: name.clone(),
                })
                .await
            {
                self.route_failure("the native tool server reconnect", &error);
            }
        }
        if !reconnected.is_empty() && lock(&self.mcp_server_readings).is_current(declarations) {
            self.read_reconnected(&reconnected, sink, read, declarations)
                .await;
        }
    }

    // A reconnect can change the native tool list even on a refused connection.
    // Read it once for the batch, without reinstalling SDK routes or replacing
    // other servers' registration errors with their native status.
    async fn read_reconnected(
        &self,
        names: &BTreeSet<&str>,
        sink: &McpServerStatusProducer,
        read: &mut McpServerStatusIngestResult,
        declarations: &ClaudeMcpDeclarations,
    ) {
        let Some((answer, mut current)) = self.native_mcp_status(Some(names)).await else {
            return;
        };
        let (Some(rows), Some(restrictions)) = (answer.servers, declarations.as_ref()) else {
            return;
        };
        let mut readings = lock(&self.mcp_server_readings);
        if !readings.is_current(declarations) {
            return;
        }
        let load = self.mcp_load(&rows.0, sink, &readings, restrictions);
        readings.update_resources(&rows.0, &load.bindings, Some(names));
        // Do not inherit a grant from a different or missing native declaration.
        let mut refreshed = HashMap::new();
        for row in current.emissions {
            refreshed
                .entry(row.server_name.clone())
                .and_modify(|prior| *prior = None)
                .or_insert(Some(row));
        }
        let before = readings.bindings.len();
        read.emissions.retain_mut(|row| {
            let name = &row.server_name;
            if !names.contains(name.as_str()) {
                return true;
            }
            if let Some(binding) = load.bindings.get(name)
                && readings.bindings.get(name) == Some(binding)
                && let Some(Some(replacement)) = refreshed.remove(name)
            {
                *row = replacement;
                return true;
            }
            readings.bindings.remove(name);
            readings.lifetimes.remove(name);
            if let Some(overrides) = &mut readings.overrides {
                overrides.remove(name);
            }
            false
        });
        if readings.bindings.len() != before {
            read.emissions.retain(|row| {
                !names.contains(row.server_name.as_str())
                    || readings.bindings.contains_key(&row.server_name)
            });
            sink.replace_reported_bindings(readings.bindings.clone());
        }
        read.rejections.append(&mut current.rejections);
    }

    // A managed status masks the address. Only the same process's effective settings may fill it.
    async fn managed_transports(
        &self,
        rows: &[ClaudeMcpServerStatusRow],
        timeouts: ClaudeMcpTimeouts,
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
                Some((name, config.http_reach(distribution, timeouts, None)?))
            })
            .collect()
    }

    async fn install_sdk_servers(
        &self,
        mut names: BTreeSet<String>,
        reaches: &HashMap<McpServerName, McpServerReach>,
        read: &mut McpServerStatusIngestResult,
    ) -> bool {
        let servers = names
            .iter()
            .map(String::as_str)
            .chain([DAEMON_TOOL_SERVER_NAME])
            .map(|name| {
                let timeout = McpServerName::new(name.to_owned())
                    .ok()
                    .and_then(|key| reaches.get(&key))
                    .and_then(|reach| match reach {
                        McpServerReach::Address {
                            tool_timeout: McpToolTimeout::WallClock { limit, .. },
                            ..
                        } => u64::try_from(limit.as_millis()).ok(),
                        McpServerReach::Address {
                            tool_timeout: McpToolTimeout::Active(_),
                            ..
                        }
                        | McpServerReach::Stdio { .. } => None,
                    });
                (
                    name.to_owned(),
                    ClaudeToolServerEntry::Sdk {
                        name: name.to_owned(),
                        timeout,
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
                let refused = if let ClaudeSessionError::ControlRequestRefused {
                    provider_error,
                    ..
                } = &error
                {
                    Some(sanitize_failure_reason(
                        provider_error,
                        FAILURE_TEXT_MAX_CODE_POINTS,
                    ))
                } else {
                    None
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
        let missing = || not_a_session_server(binding.server_name());
        let refresh = Arc::clone(&lock(&live.mcp_server_readings).refresh);
        let status = refresh.lock().await;
        let name = McpServerName::new(server_name.clone())
            .map_err(|error| missing().with_source(error))?;
        if live
            .spawn_bound_legs
            .on_mcp_server_status
            .as_ref()
            .and_then(|sink| sink.binding_id())
            .as_ref()
            != Some(&binding_id)
            || live
                .mcp_binding(&name)
                .is_none_or(|(current, enabled)| current != binding || !enabled)
        {
            return Err(missing().into());
        }
        // Reconnecting replaces the native connection even if the command stays identical.
        if let Some(resources) = &mut lock(&live.mcp_server_readings).resources {
            resources.remove(&name);
        }
        let answer = live
            .channel
            .send_control_request(ClaudeControlRequest::McpReconnect { server_name })
            .await;
        drop(status);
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
