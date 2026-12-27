//! A Claude Code process's MCP server readings, reported on the status sink its spawn was bound
//! to. Claude Code pushes no status of its own, so they come from the `system/init` list and from
//! `mcp_status`, asked at a turn's end while a server still starts or reads unknown (servers set
//! up from `--mcp-config` may still be starting as the first turn runs) and on a refresh; never on
//! a timer. The process's end ends its leg once. Each read's whole list of the person's own
//! servers, the driver's in-process servers left out, is what the session lists, and each change
//! of it is kept on the leg's binding for the session to list while no process runs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::mcp_server::project_servers::ReportedToolServer;
use sidekicks_provider::driver::mcp_server::resources::McpServerReach;
use sidekicks_provider::driver::mcp_server::status::{
    McpBindingLifetime, McpListedTool, McpServerReading, McpServerStatusEmission,
    McpServerStatusIngestResult, McpToolOverrides, sandbox_start_failure,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::permission_level::claude_level_of_mode;
use crate::session::state::{ClaudeToolCallThread, LiveClaudeSession};
use crate::session::transport::channel::ClaudeControlGuard;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::spawn::settings::launch_held::{ClaudeHeldPrograms, ClaudeLaunchHeld};
use crate::tools::normalize_claude_mcp_status_reply;

mod routes;
mod tool_calls;

pub(crate) use tool_calls::{ClaudeCallbackAtRead, ClaudeMcpCallName};

/// What one process's leg holds: the last reading of each server it reported, by name, the
/// person's own servers of the last read in its order, `None` before the first, and whether the
/// leg has ended. Its lock is never held across an await.
#[derive(Debug, Default)]
pub(crate) struct ClaudeMcpServerReadings {
    refresh: Arc<tokio::sync::Mutex<()>>,
    local_server_names: Vec<String>,
    invalid_servers: Vec<String>,
    restrictions: crate::mcp::loads::ClaudeMcpRestrictions,
    loads: Arc<crate::mcp::loads::ClaudeMcpLoads>,
    bindings: HashMap<McpServerName, McpServerBindingRef>,
    // A failed switch read withholds every reported binding until the next successful read.
    blocked_for_runs: BTreeSet<McpServerName>,
    // A status refresh alone cannot undo a switch that requires a new process.
    blocked_until_relaunch: BTreeSet<McpServerName>,
    programs: BTreeSet<String>,
    // Only addresses this process reported. A pending mode change can
    // supersede an ordinary refresh while its status request is in flight.
    address_sources: Arc<BTreeMap<String, Option<String>>>,
    // Only private copies inherit this launch policy. A settings refresh leaves
    // the reported tools and binding lifetimes untouched.
    resource_suspended: Arc<AtomicBool>,
    fronted: HashMap<McpServerName, McpServerReach>,
    installed: BTreeSet<String>,
    overrides: Option<McpToolOverrides>,
    lifetimes: HashMap<McpServerName, McpBindingLifetime>,
    tools: HashMap<McpServerName, Vec<McpListedTool>>,
    // An id is local to its issuing thread on this process.
    calls: HashMap<ClaudeToolCallThread, HashMap<String, tool_calls::ClaudeMcpOpening>>,
    // The last native report is independent of the sandbox. Reapply a changed permission
    // level to this census without waiting for another provider request.
    native: Vec<McpServerStatusEmission>,
    // Only verified omissions, never a source of launch authority.
    omitted: Option<BTreeMap<McpServerName, McpServerBindingRef>>,
    disabled_programs: HashMap<McpServerName, McpServerBindingRef>,
    reported_servers: Option<Vec<ReportedToolServer>>,
    is_ended: bool,
}

/// Only an acknowledged change may admit fresh resource readers. Earlier
/// acknowledgements and abandoned sends cannot reopen a later change.
pub(crate) struct ClaudeResourceChange(Arc<AtomicBool>);

impl ClaudeResourceChange {
    /// The process confirmed the settings for this permission turn.
    pub(crate) fn resume(self) {
        self.0.store(false, Ordering::Release);
    }
}

fn excluded_program(name: &McpServerName) -> McpServerStatusEmission {
    McpServerStatusEmission {
        server_name: name.clone(),
        reading: McpServerReading::Observed(McpServerStatus::Failed),
        failure_text: Some(sandbox_start_failure(
            "Claude Code’s sandbox doesn’t cover local tool servers",
        )),
        tools: None,
    }
}

impl ClaudeMcpServerReadings {
    fn native_reading(&self, name: &str) -> Option<McpServerReading> {
        self.native
            .iter()
            .find(|row| row.server_name.as_str() == name)
            .map(|row| row.reading)
    }

    fn excluded(&self, name: &McpServerName, launch: &ClaudeLaunchHeld) -> bool {
        self.disabled_programs.contains_key(name)
            || self
                .omitted
                .as_ref()
                .is_some_and(|omitted| omitted.contains_key(name))
            || launch.excludes_programs() && self.programs.contains(name.as_str())
            || launch
                .held_programs()
                .is_some_and(|held| held.contains_key(name.as_str()))
    }

    // An unknown transport cannot be used or enabled during a pending move.
    // It is not evidence that this process runs a particular server.
    fn blocks_access(
        &self,
        name: &McpServerName,
        launch: &ClaudeLaunchHeld,
        source: Option<&str>,
    ) -> bool {
        if self.excluded(name, launch) {
            return true;
        }
        if launch.held_programs().is_none() || source == Some("sdk") {
            // The call owner separately requires a current in-process route.
            return false;
        }
        self.address_sources
            .get(name.as_str())
            .is_none_or(|origin| {
                source
                    .zip(origin.as_deref())
                    .is_some_and(|(sent, observed)| sent != observed)
            })
    }

    /// Keeps the sources of dynamic entries from the command line of this very process.
    pub(crate) fn new(
        local_server_names: Vec<String>,
        restrictions: crate::mcp::loads::ClaudeMcpRestrictions,
        loads: Arc<crate::mcp::loads::ClaudeMcpLoads>,
    ) -> Self {
        Self {
            local_server_names,
            restrictions,
            loads,
            ..Self::default()
        }
    }
}

impl LiveClaudeSession {
    /// The exact declaration on this leg and whether it is switched on. Switching it
    /// back on still needs the original binding.
    pub(crate) fn mcp_binding(&self, name: &McpServerName) -> Option<(McpServerBindingRef, bool)> {
        let readings = lock(&self.mcp_server_readings);
        if readings.is_ended {
            return None;
        }
        let enabled = readings.native_reading(name.as_str())? != McpServerReading::SwitchedOff
            && !readings.blocked_for_runs.contains(name)
            && !readings.excluded(name, &self.launch_held);
        Some((readings.bindings.get(name)?.clone(), enabled))
    }

    /// An omitted or held program cannot reconnect even if its old process still runs.
    pub(crate) fn is_program_excluded(&self, name: &McpServerName) -> bool {
        lock(&self.mcp_server_readings).excluded(name, &self.launch_held)
    }

    /// Publish the effective list immediately after the provider accepts the new rules.
    pub(crate) fn keep_out_programs(&self, programs: Option<ClaudeHeldPrograms>) {
        let mut readings = lock(&self.mcp_server_readings);
        self.launch_held
            .set_stdio_servers_kept_out_in_place(programs);
        if readings.reported_servers.is_some() {
            self.publish_servers(&mut readings);
        }
    }

    /// There is no native switch to send for an omitted program. Never start a new
    /// unprotected copy of an existing one. The saved switch governs the next process.
    pub(crate) fn switch_excluded_program(&self, name: &McpServerName, enabled: bool) -> bool {
        let mut readings = lock(&self.mcp_server_readings);
        if readings.is_ended || !readings.blocks_access(name, &self.launch_held, None) {
            return false;
        }
        if enabled {
            readings.disabled_programs.remove(name);
        } else {
            let Some(binding) = readings
                .bindings
                .get(name)
                .or_else(|| readings.omitted.as_ref()?.get(name))
                .cloned()
            else {
                return false;
            };
            readings.disabled_programs.insert(name.clone(), binding);
        }
        self.publish_servers(&mut readings);
        drop(readings);
        if !self.launch_held.waiting_for_programs() {
            self.launch_held.require_relaunch_before_next_turn();
        }
        true
    }

    /// Revoke outstanding resource launches before waiting for a permission
    /// send, including when this process has no prefix channel.
    pub(crate) fn invalidate_resource_programs(&self) -> ClaudeResourceChange {
        let suspended = Arc::new(AtomicBool::new(true));
        lock(&self.mcp_server_readings).resource_suspended = Arc::clone(&suspended);
        ClaudeResourceChange(suspended)
    }

    /// A config read cannot turn a remote connection into permission to launch a program.
    /// Retain the process, payer, level and declaration that actually reported this server.
    pub(crate) fn resource_program_grant(
        self: &Arc<Self>,
        name: &McpServerName,
        binding: &McpServerBindingRef,
    ) -> Option<(PermissionLevel, ClaudeControlGuard)> {
        let payer = self.account.watch_admission()?;
        let (mode, changes) = self.permission_mode.callback_mode()?;
        let level = lock(&self.settings)
            .execution_posture
            .as_ref()?
            .permission_level();
        if claude_level_of_mode(mode)
            .0
            .is_some_and(|reported| reported != level)
        {
            return None;
        }
        let name = name.clone();
        let binding = binding.clone();
        let live = Arc::downgrade(self);
        let (lifetime, policy) = {
            let readings = lock(&self.mcp_server_readings);
            if readings.resource_suspended.load(Ordering::Acquire) {
                return None;
            }
            (
                readings.lifetimes.get(&name)?.clone(),
                Arc::clone(&readings.resource_suspended),
            )
        };
        let current = move || {
            let Some(live) = live.upgrade() else {
                return false;
            };
            if !matches!(payer.has_changed(), Ok(false))
                || !matches!(changes.has_changed(), Ok(false))
                || !lifetime.is_current()
                || lock(&live.settings)
                    .execution_posture
                    .as_ref()
                    .is_none_or(|posture| posture.permission_level() != level)
            {
                return false;
            }
            let readings = lock(&live.mcp_server_readings);
            !readings.is_ended
                && Arc::ptr_eq(&readings.resource_suspended, &policy)
                && readings.programs.contains(name.as_str())
                && !readings.excluded(&name, &live.launch_held)
                && readings.native_reading(name.as_str())
                    == Some(McpServerReading::Observed(McpServerStatus::Connected))
                && !readings.blocked_for_runs.contains(&name)
                && readings.lifetimes.get(&name) == Some(&lifetime)
                && readings.bindings.get(&name) == Some(&binding)
        };
        current().then(|| (level, Arc::new(current) as ClaudeControlGuard))
    }

    /// Blocks calls immediately when a committed switch cannot reach the live process.
    pub(crate) async fn block_mcp_server(&self, name: McpServerName) {
        {
            let mut readings = lock(&self.mcp_server_readings);
            readings.blocked_for_runs.insert(name.clone());
            readings.blocked_until_relaunch.insert(name);
        }
        self.read_mcp_status().await;
    }

    /// How the daemon's authenticated connection reaches this server.
    pub(crate) fn fronted_reach(&self, name: &McpServerName) -> Option<McpServerReach> {
        lock(&self.mcp_server_readings).fronted.get(name).cloned()
    }

    fn fronted_status(
        &self,
        readings: &ClaudeMcpServerReadings,
        name: &McpServerName,
    ) -> Option<McpServerStatusEmission> {
        if readings.blocked_for_runs.contains(name)
            || !readings.installed.contains(name.as_str())
            || !readings.fronted.contains_key(name)
        {
            return None;
        }
        Some(
            self.tool_servers
                .as_ref()?
                .connection(name.as_str())?
                .status(),
        )
    }

    /// Reports one read of the process's servers on its leg, `wire_type` naming the frame or
    /// answer it came from: each emission reaches the status sink, each rejection is recorded, and
    /// the readings replace the last ones. Nothing is reported once the leg has ended, or for a
    /// process whose spawn was bound to no sink.
    pub(crate) fn report_mcp_servers(&self, read: &McpServerStatusIngestResult, wire_type: &str) {
        for rejection in &read.rejections {
            emit_driver_diagnostic(&DriverDiagnosticRecord {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: Some(self.admitted_provider_account_id()),
                kind: DriverDiagnosticKind::McpServerStatusRejected,
                raw_wire_type: Some(wire_type.to_owned()),
                disposition_reason: rejection.reason.clone(),
                details: [("sessionId".to_owned(), json!(self.session_id))]
                    .into_iter()
                    .collect(),
            });
        }
        if self.spawn_bound_legs.on_mcp_server_status.is_none() {
            return;
        }
        let mut readings = lock(&self.mcp_server_readings);
        if readings.is_ended {
            return;
        }
        let mut seen = BTreeSet::new();
        readings.native.clear();
        for native in &read.emissions {
            let name = &native.server_name;
            if name.as_str() == DAEMON_TOOL_SERVER_NAME || !seen.insert(name) {
                continue;
            }
            let mut row = native.clone();
            if let Some(tools) = row.tools.take() {
                readings.tools.insert(name.clone(), tools);
            } else if wire_type == "mcp_status" {
                readings.tools.remove(name);
            }
            readings.native.push(row);
        }
        self.publish_servers(&mut readings);
    }

    // Called with the leg held. A saved report and the status owner must see the same
    // disposition, even when Claude Code leaves a pre-switch process connected.
    fn publish_servers(&self, readings: &mut ClaudeMcpServerReadings) {
        let Some(sink) = &self.spawn_bound_legs.on_mcp_server_status else {
            return;
        };
        if readings.is_ended {
            return;
        }
        let held = self.launch_held.held_programs();
        let excludes_programs = self.launch_held.excludes_programs();
        let native = readings.native.iter().map(|row| {
            let name = &row.server_name;
            let binding = readings.bindings.get(name);
            let mut emission = row.clone();
            emission.tools = readings.tools.get(name).cloned();
            if row.reading != McpServerReading::SwitchedOff {
                if let Some(fronted) = self.fronted_status(readings, name) {
                    emission = fronted;
                } else if excludes_programs
                    && readings.programs.contains(name.as_str())
                    && matches!(
                        row.reading,
                        McpServerReading::Observed(
                            McpServerStatus::Connected | McpServerStatus::Starting
                        )
                    )
                {
                    let original = held.as_ref().and_then(|held| held.get(name.as_str()));
                    if binding.is_some()
                        && original.is_none_or(|original| original.as_ref() == binding)
                    {
                        emission = excluded_program(name);
                    } else {
                        // A new declaration under an old name is not the program we refused.
                        emission.reading = McpServerReading::Observed(McpServerStatus::Unknown);
                        emission.tools = None;
                    }
                }
            }
            (emission, binding)
        });
        let omitted = readings
            .omitted
            .iter()
            .flat_map(|rows| rows.iter())
            .filter(|(name, _)| readings.native_reading(name.as_str()).is_none())
            .map(|(name, binding)| (excluded_program(name), Some(binding)));
        let reported: Vec<_> = native
            .chain(omitted)
            .map(|(mut emission, binding)| {
                let name = &emission.server_name;
                if readings.blocked_for_runs.contains(name)
                    || readings.disabled_programs.contains_key(name)
                {
                    emission.reading = McpServerReading::SwitchedOff;
                    emission.failure_text = None;
                    emission.tools = None;
                }
                sink.report_status(emission.clone());
                let status = match emission.reading {
                    McpServerReading::Observed(status) => Some(status),
                    McpServerReading::SwitchedOff => None,
                };
                let is_not_working = matches!(
                    status,
                    Some(McpServerStatus::Failed | McpServerStatus::NeedsAuth)
                );
                ReportedToolServer {
                    server_name: emission.server_name.clone(),
                    binding: binding.cloned(),
                    status,
                    reason: emission
                        .failure_text
                        .clone()
                        .filter(|_| is_not_working)
                        .and_then(ComposedText::new),
                }
            })
            .collect();
        if readings.reported_servers.as_ref() != Some(&reported) {
            sink.keep_reported_servers(reported.clone());
            readings.reported_servers = Some(reported);
        }
    }

    /// The person's own servers the process's last read listed, in its order; `None` before its
    /// first read, once its leg ended, and for a process whose spawn was bound to no sink.
    pub(crate) fn reported_tool_servers(&self) -> Option<Vec<ReportedToolServer>> {
        let readings = lock(&self.mcp_server_readings);
        if readings.is_ended {
            return None;
        }
        let mut reported = readings.reported_servers.clone()?;
        for server in &mut reported {
            if readings
                .blocked_until_relaunch
                .contains(&server.server_name)
            {
                server.status = None;
                server.reason = None;
            } else if server.status.is_some()
                && let Some(emission) = self.fronted_status(&readings, &server.server_name)
            {
                server.status = match emission.reading {
                    McpServerReading::Observed(status) => Some(status),
                    McpServerReading::SwitchedOff => None,
                };
                server.reason = emission.failure_text.and_then(ComposedText::new);
            }
        }
        Some(reported)
    }

    /// Whether a turn's end asks for the servers' status: while the leg is live and any server it
    /// reported last read starting or unknown.
    pub(crate) fn is_any_mcp_server_unsettled(&self) -> bool {
        let readings = lock(&self.mcp_server_readings);
        self.spawn_bound_legs.on_mcp_server_status.is_some()
            && !readings.is_ended
            && readings.reported_servers.iter().flatten().any(|row| {
                matches!(
                    row.status,
                    Some(McpServerStatus::Starting | McpServerStatus::Unknown)
                )
            })
    }

    /// A settings change can withdraw a grant before the fresh readings reach the session.
    pub(crate) fn invalidate_mcp_settings(&self) {
        lock(&self.mcp_server_readings).overrides = None;
    }

    /// Refreshes the effective restrictions before interpreting a status change.
    pub(crate) async fn refresh_mcp_settings(&self) {
        if self.spawn_bound_legs.on_mcp_server_status.is_none() {
            return;
        }
        self.invalidate_mcp_settings();
        match self
            .channel
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await
        {
            Ok(answer) => {
                let settings = crate::session::transport::control::ClaudeSettingsReply::read(
                    answer.response.as_deref(),
                );
                lock(&self.mcp_server_readings).restrictions =
                    crate::mcp::loads::ClaudeMcpRestrictions::read(&settings);
            }
            Err(error) => {
                lock(&self.mcp_server_readings).restrictions =
                    crate::mcp::loads::ClaudeMcpRestrictions::default();
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    self.session_id,
                    "the effective MCP server settings read",
                    &error,
                );
            }
        }
        self.read_mcp_status().await;
    }

    /// Reads the status of each MCP server the process holds with `mcp_status` and reports it on
    /// the process's leg; the refresh of a live leg calls it too. A process whose spawn was bound
    /// to no sink, or whose leg ended, is not asked; a refused or unanswered read is recorded and
    /// changes no reading.
    pub(crate) async fn read_mcp_status(&self) {
        let Some(sink) = self.spawn_bound_legs.on_mcp_server_status.as_ref() else {
            return;
        };
        let refresh = Arc::clone(&lock(&self.mcp_server_readings).refresh);
        let _turn = refresh.lock().await;
        let previous = {
            let readings = lock(&self.mcp_server_readings);
            if readings.is_ended {
                return;
            }
            Arc::clone(&readings.address_sources)
        };
        let answer = match self
            .channel
            .send_control_request(ClaudeControlRequest::McpStatus {})
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    self.session_id,
                    "the MCP server status read",
                    &error,
                );
                return;
            }
        };
        let mut reply = ClaudeMcpStatusReply::read(answer.response.as_deref());
        if let Some(sources) = reply.address_sources() {
            let mut readings = lock(&self.mcp_server_readings);
            if Arc::ptr_eq(&previous, &readings.address_sources) && !readings.is_ended {
                readings.address_sources = Arc::new(sources);
            }
        }
        if let Some(rows) = &mut reply.servers {
            rows.0.retain(|row| !row.is_sdk());
        }
        if let Some(channel) = &self.spawn_bound_legs.command_channel {
            channel.explain_program_failures(self.channel.as_ref(), &mut reply);
        }
        if let Some(mut read) = normalize_claude_mcp_status_reply(&reply) {
            self.update_mcp_routes(&reply, sink, &mut read).await;
            self.report_mcp_servers(&read, "mcp_status");
        }
    }

    /// Ends the process's leg on its status sink, once, as the process ends; a read answered
    /// after it reports nothing.
    pub(crate) fn end_mcp_server_leg(&self) {
        let Some(sink) = &self.spawn_bound_legs.on_mcp_server_status else {
            return;
        };
        let mut readings = lock(&self.mcp_server_readings);
        if std::mem::replace(&mut readings.is_ended, true) {
            return;
        }
        readings.native.clear();
        readings.omitted = None;
        readings.fronted.clear();
        readings.calls.clear();
        readings.reported_servers = None;
        sink.end_leg();
    }
}
