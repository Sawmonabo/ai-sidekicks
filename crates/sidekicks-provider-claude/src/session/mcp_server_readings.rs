//! A Claude Code process's MCP server readings, reported on the status sink its spawn was bound
//! to. Claude Code pushes no status of its own, so they come from the `system/init` list and from
//! `mcp_status`, asked at a turn's end while a server still starts or reads unknown (servers set
//! up from `--mcp-config` may still be starting as the first turn runs) and on a refresh; never on
//! a timer. The process's end ends its leg once. Each read's whole list of the person's own
//! servers, the driver's in-process servers left out, is what the session lists, and each change
//! of it is kept on the leg's binding for the session to list while no process runs.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::json;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::driver::commands::{McpConnectionId, McpConnectionOrigin};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::mcp_server::project_servers::ReportedToolServer;
use sidekicks_provider::driver::mcp_server::resources::{
    McpPrivateResource, McpResourceAccess, McpResourceTarget, McpServerReach, not_a_session_server,
};
use sidekicks_provider::driver::mcp_server::status::{
    McpBindingLifetime, McpListedTool, McpServerReading, McpServerStatusEmission,
    McpServerStatusIngestResult, McpToolOverrides,
};
use sidekicks_provider::port::tool_server_route::FrontedConnection;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::mcp::config::publication::digest;
use crate::mcp::config::{ClaudeDeclaredEntry, ClaudePersonConfigFiles};
use crate::mcp::loads::ClaudeMcpRestrictions;
use crate::mcp::timeouts::ClaudeMcpTimeouts;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::permission_level::claude_level_of_mode;
use crate::session::state::{ClaudeToolCallThread, LiveClaudeSession};
use crate::session::transport::channel::ClaudeControlGuard;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::mcp_status::{
    ClaudeMcpServerStatusRow, ClaudeMcpStatusReply, ClaudeResourceTransport,
};
use crate::tools::normalize_claude_mcp_status_reply;

mod routes;
mod tool_calls;

pub(crate) use tool_calls::{ClaudeCallbackAtRead, ClaudeMcpCallName, ClaudeMcpGrant};

// Each invalidation has its own identity even before effective settings are available.
type ClaudeMcpDeclarations = Arc<Option<ClaudeMcpRestrictions>>;

/// What an app switch can change in this process, before applying session preferences.
#[derive(PartialEq, Eq)]
pub(crate) enum McpRunSwitch {
    /// No definitive answer from the process yet.
    Pending,
    /// Absent, a different declaration, retired, or already in the desired state.
    Unaffected,
    /// The app excluded this declaration at launch or a previous switch awaits relaunch.
    Relaunch,
    /// A live change needs this same declaration before and after the native request.
    Toggle(McpBindingLifetime),
}

/// What one process's leg holds: the last reading of each server it reported, by name, the
/// person's own servers of the last read in its order, `None` before the first, and whether the
/// leg has ended. Its lock is never held across an await.
#[derive(Debug, Default)]
pub(crate) struct ClaudeMcpServerReadings {
    refresh: Arc<tokio::sync::Mutex<()>>,
    local_server_names: Vec<String>,
    declaration_files: Option<ClaudePersonConfigFiles>,
    invalid_servers: Vec<String>,
    loads: Arc<crate::mcp::loads::ClaudeMcpLoads>,
    bindings: HashMap<McpServerName, McpServerBindingRef>,
    // A failed switch read withholds every reported binding until the next successful read.
    blocked_for_runs: BTreeSet<McpServerName>,
    // A status refresh alone cannot undo a switch that requires a new process.
    // A chat blocks the name. An app switch blocks only the original declaration.
    blocked_until_relaunch: HashMap<McpServerName, Option<McpBindingLifetime>>,
    // Only a complete native status can establish that the process did not load a server.
    confirmed_status: bool,
    // None until a changed configuration has been read again.
    resources: Option<HashMap<McpServerName, Arc<ClaudeResourceRegistration>>>,
    // A config change retires reads of the old declarations even if a later
    // list shows the same names and switches again.
    // None while a settings change awaits the new effective restrictions.
    declarations: ClaudeMcpDeclarations,
    fronted: HashMap<McpServerName, McpServerReach>,
    installed: BTreeSet<String>,
    overrides: Option<McpToolOverrides>,
    lifetimes: HashMap<McpServerName, McpBindingLifetime>,
    tools: HashMap<McpServerName, Vec<McpListedTool>>,
    // An id is local to its issuing thread on this process.
    calls: HashMap<ClaudeToolCallThread, HashMap<String, tool_calls::ClaudeMcpOpening>>,
    last_readings: HashMap<McpServerName, McpServerReading>,
    reported_servers: Option<Vec<ReportedToolServer>>,
    is_ended: bool,
}

// One native connection per live status row. Retain at most one listing identity, shared by
// simultaneous pickers while the grant and expanded declaration stay the same.
struct ClaudeResourceRegistration {
    transport: ClaudeResourceTransport,
    listing: Mutex<Option<Arc<ClaudeResourceListing>>>,
}

struct ClaudeResourceListing {
    origin: McpConnectionOrigin,
    declaration: ClaudeResourceDeclaration,
    current: ClaudeControlGuard,
}

/// Declaration details the provider may leave out, including a program's environment
/// and the plugin installation whose folders contribute to expansion.
#[derive(PartialEq, Eq)]
pub(crate) struct ClaudeResourceDeclaration {
    entry: [u8; 32],
    plugin: Option<(PathBuf, PathBuf)>,
}

impl ClaudeResourceDeclaration {
    /// Capture the private entry before expansion. A non-object cannot authorize a read.
    pub(crate) fn of(declared: &ClaudeDeclaredEntry) -> Option<Self> {
        Some(Self {
            entry: digest(declared.entry.as_object())?,
            plugin: declared
                .plugin_folders
                .as_ref()
                .map(|folders| (folders.root.clone(), folders.data.clone())),
        })
    }
}

/// The connected row and permission captured before reading any private declaration.
pub(crate) struct ClaudeResourceGrant {
    registration: Arc<ClaudeResourceRegistration>,
    registration_id: RuntimeBindingId,
    current: ClaudeControlGuard,
}

impl ClaudeResourceGrant {
    /// Bind a listing to the expanded server or require the exact grant on a subsequent read.
    /// Only the opaque origin leaves the process.
    pub(crate) fn authorize(
        self,
        reach: &McpServerReach,
        declaration: ClaudeResourceDeclaration,
        selected: Option<&McpConnectionOrigin>,
    ) -> Option<McpResourceAccess> {
        if !(self.current)() {
            return None;
        }
        let mut held = lock(&self.registration.listing);
        if selected.is_some_and(|origin| held.as_ref().is_none_or(|row| row.origin != *origin)) {
            return None;
        }
        if !self.registration.transport.matches(reach) {
            *held = None;
            return None;
        }
        if held.as_ref().is_none_or(|listing| {
            listing.origin.registration_id != self.registration_id
                || listing.declaration != declaration
                || !(listing.current)()
        }) {
            if selected.is_some() {
                *held = None;
                return None;
            }
            *held = Some(Arc::new(ClaudeResourceListing {
                origin: McpConnectionOrigin {
                    connection_id: McpConnectionId::try_from(mint_uuid_v7())
                        .expect("a minted UUID"),
                    registration_id: self.registration_id,
                },
                declaration,
                current: self.current,
            }));
        }
        let listing = held.as_ref()?;
        let active = Arc::downgrade(listing);
        Some(McpResourceAccess::Private(McpPrivateResource {
            origin: listing.origin.clone(),
            current: Arc::new(move || active.upgrade().is_some_and(|listing| (listing.current)())),
        }))
    }
}

impl fmt::Debug for ClaudeResourceRegistration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaudeResourceRegistration")
            .finish_non_exhaustive()
    }
}

impl ClaudeMcpServerReadings {
    // Keep unchanged connected rows through refreshes, never a duplicate or replacement.
    fn update_resources(
        &mut self,
        rows: &[ClaudeMcpServerStatusRow],
        bindings: &HashMap<McpServerName, McpServerBindingRef>,
        reconnected: Option<&BTreeSet<&str>>,
    ) {
        let Some(resources) = &mut self.resources else {
            return;
        };
        let mut previous = if let Some(names) = reconnected {
            resources.retain(|name, _| !names.contains(name.as_str()));
            HashMap::new()
        } else {
            std::mem::take(resources)
        };
        let mut seen = HashSet::new();
        for row in rows {
            let Some(name) = row
                .name
                .as_ref()
                .and_then(|name| McpServerName::new(name.clone()).ok())
            else {
                continue;
            };
            if self.blocked_for_runs.contains(&name)
                || self.fronted.contains_key(&name)
                || !bindings.contains_key(&name)
            {
                continue;
            }
            if !seen.insert(name.clone()) {
                resources.remove(&name);
                continue;
            }
            let Some(transport) = row.resource_transport() else {
                continue;
            };
            let registration = previous
                .remove(&name)
                .filter(|old| {
                    old.transport == transport && self.bindings.get(&name) == bindings.get(&name)
                })
                .unwrap_or_else(|| {
                    Arc::new(ClaudeResourceRegistration {
                        transport,
                        listing: Mutex::default(),
                    })
                });
            resources.insert(name, registration);
        }
    }

    fn is_current(&self, declarations: &ClaudeMcpDeclarations) -> bool {
        !self.is_ended && Arc::ptr_eq(&self.declarations, declarations)
    }

    fn available(&self, name: &McpServerName) -> bool {
        !self.is_ended && !self.blocked_for_runs.contains(name)
    }

    // An unresolved call can ask the person before the first status. A bridge
    // grant and a resource read both need an actual report.
    fn switched_on(&self, name: &McpServerName) -> Option<bool> {
        let reading = self.last_readings.get(name)?;
        Some(self.available(name) && *reading != McpServerReading::SwitchedOff)
    }

    fn same_binding(
        &self,
        name: &McpServerName,
        binding: Option<&McpServerBindingRef>,
        lifetime: Option<&McpBindingLifetime>,
    ) -> bool {
        self.bindings.get(name) == binding && self.lifetimes.get(name) == lifetime
    }

    /// Keeps the sources of dynamic entries from the command line of this very process.
    pub(crate) fn new(
        local_server_names: Vec<String>,
        declaration_files: Option<ClaudePersonConfigFiles>,
        restrictions: ClaudeMcpRestrictions,
        loads: Arc<crate::mcp::loads::ClaudeMcpLoads>,
    ) -> Self {
        Self {
            local_server_names,
            declaration_files,
            resources: Some(HashMap::new()),
            declarations: Arc::new(Some(restrictions)),
            loads,
            ..Self::default()
        }
    }
}

impl LiveClaudeSession {
    /// Current process settings for private server connections.
    pub(crate) fn mcp_timeouts(&self) -> ClaudeMcpTimeouts {
        lock(&self.mcp_server_readings)
            .declarations
            .as_ref()
            .as_ref()
            .map_or_default(|settings| settings.timeouts)
    }

    /// For a portable picker entry, match the qualified name of the actual
    /// registration, including a plugin prefix and the provider's folding.
    pub(crate) fn allows_tool(&self, name: Option<&str>) -> bool {
        let Some(tools) = crate::tools::ClaudeAgentTools::of(&self.spawn_bound_legs) else {
            return true;
        };
        let Some(name) = name else {
            return false;
        };
        if tools.allows(name) {
            return true;
        }
        if !name.starts_with(sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX)
            || self
                .spawn_bound_legs
                .agent_settings
                .as_ref()
                .and_then(crate::tools::native_access)
                .is_some()
        {
            return false;
        }
        let readings = lock(&self.mcp_server_readings);
        readings.bindings.iter().any(|(reported, binding)| {
            crate::session::rules::is_claude_tool_server_rule(
                name,
                &crate::session::rules::compose_claude_tool_server_name(reported.as_str()),
            ) && tools.allows_binding(&readings.bindings, binding)
                && readings.switched_on(reported) == Some(true)
        })
    }

    /// Check the handler's own qualified tool on this process before capturing
    /// the connection. A short picker name alone cannot select between plugins.
    pub(crate) fn hook_tool(
        &self,
        tools: &crate::tools::BridgeTools<'_>,
        name: &str,
        tool: &str,
    ) -> Option<std::sync::Weak<dyn FrontedConnection>> {
        let grant = self.tool_servers.as_ref()?.connection(name)?;
        if tools.restricted() {
            let readings = lock(&self.mcp_server_readings);
            let reported = crate::tools::server_name(
                &readings.bindings,
                grant.binding(),
                tools.needs_unique_name(),
            )?;
            if reported.as_str() != name
                || readings.switched_on(&reported) != Some(true)
                || !tools.allows_server(grant.binding(), Some(tool))
            {
                return None;
            }
        }
        Some(Arc::downgrade(&grant))
    }

    /// The exact declaration on this leg and whether it is switched on. Switching it
    /// back on still needs the original binding.
    pub(crate) fn mcp_binding(&self, name: &McpServerName) -> Option<(McpServerBindingRef, bool)> {
        let readings = lock(&self.mcp_server_readings);
        let enabled = readings.switched_on(name)?;
        Some((readings.bindings.get(name)?.clone(), enabled))
    }

    /// Resolve by the process's actual declaration. A projected app block alone cannot
    /// prove that the provider has switched off its connection.
    pub(crate) fn run_switch(
        &self,
        name: &McpServerName,
        binding: &McpServerBindingRef,
        enabled: bool,
    ) -> McpRunSwitch {
        if self
            .spawn_bound_legs
            .on_mcp_server_status
            .as_ref()
            .is_some_and(|sink| !sink.permits_binding(binding))
        {
            return McpRunSwitch::Unaffected;
        }
        let readings = lock(&self.mcp_server_readings);
        if readings.is_ended {
            return McpRunSwitch::Unaffected;
        }
        if !readings.confirmed_status {
            return McpRunSwitch::Pending;
        }
        let Some(source) = readings.bindings.get(name) else {
            return if readings.last_readings.contains_key(name) {
                McpRunSwitch::Pending
            } else if enabled && self.launch_held.withheld(binding) {
                McpRunSwitch::Relaunch
            } else {
                McpRunSwitch::Unaffected
            };
        };
        if source != binding {
            return McpRunSwitch::Unaffected;
        }
        let Some(lifetime) = readings.lifetimes.get(name) else {
            return McpRunSwitch::Pending;
        };
        if !lifetime.is_current() {
            return McpRunSwitch::Unaffected;
        }
        let on = match readings.last_readings.get(name) {
            None | Some(McpServerReading::Observed(McpServerStatus::Unknown)) => {
                return McpRunSwitch::Pending;
            }
            Some(McpServerReading::SwitchedOff) => false,
            Some(McpServerReading::Observed(_)) => true,
        };
        if readings.blocked_until_relaunch.contains_key(name) {
            return if enabled {
                McpRunSwitch::Relaunch
            } else {
                McpRunSwitch::Unaffected
            };
        }
        if on == enabled {
            return if enabled && !readings.available(name) {
                McpRunSwitch::Pending
            } else {
                McpRunSwitch::Unaffected
            };
        }
        McpRunSwitch::Toggle(lifetime.clone())
    }

    /// Confirm the provider answer still belongs to the leg that took the switch.
    pub(crate) fn confirmed_run_switch(
        &self,
        name: &McpServerName,
        binding: &McpServerBindingRef,
        lifetime: &McpBindingLifetime,
        enabled: bool,
    ) -> bool {
        let readings = lock(&self.mcp_server_readings);
        readings.confirmed_status
            && !readings.is_ended
            && lifetime.is_current()
            && readings.same_binding(name, Some(binding), Some(lifetime))
            && readings.switched_on(name) == Some(enabled)
    }

    /// A config read cannot turn a remote connection into permission to launch a program.
    /// Retain the process, payer, level and declaration that actually reported this server.
    pub(crate) fn resource_grant(
        self: &Arc<Self>,
        name: &McpServerName,
        binding: &McpServerBindingRef,
    ) -> Option<ClaudeResourceGrant> {
        let registration_id = self
            .spawn_bound_legs
            .on_mcp_server_status
            .as_ref()?
            .binding_id()?;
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
        let (lifetime, registration) = {
            let readings = lock(&self.mcp_server_readings);
            (
                readings.lifetimes.get(&name)?.clone(),
                Arc::clone(readings.resources.as_ref()?.get(&name)?),
            )
        };
        let original = Arc::downgrade(&registration);
        let owner = registration_id.clone();
        let current = move || {
            let Some(live) = live.upgrade() else {
                return false;
            };
            if !matches!(payer.has_changed(), Ok(false))
                || !matches!(changes.has_changed(), Ok(false))
                || !lifetime.is_current()
                || live
                    .spawn_bound_legs
                    .on_mcp_server_status
                    .as_ref()
                    .and_then(|sink| sink.binding_id())
                    .as_ref()
                    != Some(&owner)
                || lock(&live.settings)
                    .execution_posture
                    .as_ref()
                    .is_none_or(|posture| posture.permission_level() != level)
            {
                return false;
            }
            let readings = lock(&live.mcp_server_readings);
            readings.available(&name)
                && !readings.fronted.contains_key(&name)
                && readings
                    .resources
                    .as_ref()
                    .and_then(|resources| resources.get(&name))
                    .is_some_and(|active| original.ptr_eq(&Arc::downgrade(active)))
                && readings.last_readings.get(&name)
                    == Some(&McpServerReading::Observed(McpServerStatus::Connected))
                && readings.same_binding(&name, Some(&binding), Some(&lifetime))
        };
        current().then(|| ClaudeResourceGrant {
            registration,
            registration_id,
            current: Arc::new(current),
        })
    }

    /// Blocks calls immediately when a committed switch cannot reach the live process.
    pub(crate) async fn block_mcp_server(
        &self,
        name: McpServerName,
        lifetime: Option<McpBindingLifetime>,
    ) {
        {
            let mut readings = lock(&self.mcp_server_readings);
            if let Some(original) = &lifetime
                && (!original.is_current() || readings.lifetimes.get(&name) != Some(original))
            {
                return;
            }
            readings.blocked_for_runs.insert(name.clone());
            readings.blocked_until_relaunch.insert(name, lifetime);
        }
        self.read_mcp_status().await;
    }

    /// Keep the exact registration on this process. A retired registration cannot
    /// turn a shared listing into permission to open a private connection.
    pub(crate) fn fronted_resource(
        &self,
        name: &McpServerName,
        binding: &McpServerBindingRef,
    ) -> Result<Option<McpResourceTarget>, DriverError> {
        let readings = lock(&self.mcp_server_readings);
        let Some(reach) = readings.fronted.get(name) else {
            return Ok(None);
        };
        let registration = self
            .fronted_connection(&readings, name)
            .filter(|_| readings.bindings.get(name) == Some(binding))
            .ok_or_else(|| DriverError::from(not_a_session_server(name)))?;
        Ok(Some(McpResourceTarget {
            binding: binding.clone(),
            reach: reach.clone(),
            access: McpResourceAccess::Shared(registration),
        }))
    }

    fn fronted_status(
        &self,
        readings: &ClaudeMcpServerReadings,
        name: &McpServerName,
    ) -> Option<McpServerStatusEmission> {
        Some(self.fronted_connection(readings, name)?.status())
    }

    fn fronted_connection(
        &self,
        readings: &ClaudeMcpServerReadings,
        name: &McpServerName,
    ) -> Option<Arc<dyn FrontedConnection>> {
        if !readings.available(name)
            || !readings.installed.contains(name.as_str())
            || !readings.fronted.contains_key(name)
        {
            return None;
        }
        self.tool_servers.as_ref()?.connection(name.as_str())
    }

    /// Reports one read of the process's servers on its leg, `wire_type` naming the frame or
    /// answer it came from: each emission reaches the status sink, each rejection is recorded, and
    /// the readings replace the last ones. Nothing is reported once the leg has ended, or for a
    /// process whose spawn was bound to no sink.
    pub(crate) fn report_mcp_servers(
        &self,
        read: &McpServerStatusIngestResult,
        wire_type: &str,
        declarations: Option<&ClaudeMcpDeclarations>,
    ) {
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
        let Some(sink) = &self.spawn_bound_legs.on_mcp_server_status else {
            return;
        };
        // Held while the sink takes the readings, so an end between the check and a report never
        // lets a reading through after the leg ended; the sink returns at once.
        let mut readings = lock(&self.mcp_server_readings);
        if readings.is_ended || declarations.is_some_and(|current| !readings.is_current(current)) {
            return;
        }
        readings.confirmed_status = declarations.is_some();
        readings.last_readings.clear();
        let mut reported = Vec::new();
        for native in &read.emissions {
            let name = &native.server_name;
            if name.as_str() == DAEMON_TOOL_SERVER_NAME || readings.last_readings.contains_key(name)
            {
                continue;
            }
            let emission = if native.reading == McpServerReading::SwitchedOff {
                native.clone()
            } else {
                self.fronted_status(&readings, name)
                    .unwrap_or_else(|| native.clone())
            };
            readings
                .last_readings
                .insert(name.clone(), emission.reading);
            if let Some(tools) = &emission.tools {
                readings.tools.insert(name.clone(), tools.clone());
            } else if wire_type == "mcp_status" {
                readings.tools.remove(name);
            }
            let (status, reason) = reported_status(&emission);
            reported.push(ReportedToolServer {
                server_name: name.clone(),
                binding: readings.bindings.get(name).cloned(),
                status,
                reason,
            });
            sink.report_status(emission);
        }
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
                .contains_key(&server.server_name)
            {
                server.status = None;
                server.reason = None;
            } else if let Some(emission) = self.fronted_status(&readings, &server.server_name) {
                (server.status, server.reason) = reported_status(&emission);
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
            && readings.last_readings.values().any(|reading| {
                matches!(
                    reading,
                    McpServerReading::Observed(
                        McpServerStatus::Starting | McpServerStatus::Unknown
                    )
                )
            })
    }

    /// A settings change can withdraw a grant before the fresh readings reach the session.
    /// A missing status answer leaves overrides unresolved until the next confirmed list.
    /// That fallback to asking the person is not a stored approval preference.
    pub(crate) fn invalidate_mcp_settings(&self) -> ClaudeMcpDeclarations {
        let mut readings = lock(&self.mcp_server_readings);
        readings.overrides = None;
        readings.resources = None;
        readings.confirmed_status = false;
        readings.declarations = Arc::default();
        Arc::clone(&readings.declarations)
    }

    /// Refreshes the effective restrictions before interpreting a status change.
    pub(crate) async fn refresh_mcp_settings(&self) {
        if self.spawn_bound_legs.on_mcp_server_status.is_none() {
            return;
        }
        let declarations = self.invalidate_mcp_settings();
        match self
            .channel
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await
        {
            Ok(answer) => {
                let settings = crate::session::transport::control::ClaudeSettingsReply::read(
                    answer.response.as_deref(),
                );
                let mut readings = lock(&self.mcp_server_readings);
                if !readings.is_current(&declarations) {
                    return;
                }
                readings.declarations = Arc::new(Some(ClaudeMcpRestrictions::read(&settings)));
                if settings.effective.is_some() {
                    // Only the next status can confirm a transport under these settings.
                    readings.resources = Some(HashMap::new());
                }
            }
            Err(error) => {
                let mut readings = lock(&self.mcp_server_readings);
                if !readings.is_current(&declarations) {
                    return;
                }
                readings.declarations = Arc::new(Some(ClaudeMcpRestrictions::default()));
                drop(readings);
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
    pub(crate) async fn read_mcp_status(&self) -> McpServerStatusIngestResult {
        let Some(sink) = self.spawn_bound_legs.on_mcp_server_status.as_ref() else {
            return McpServerStatusIngestResult::default();
        };
        let refresh = Arc::clone(&lock(&self.mcp_server_readings).refresh);
        let _turn = refresh.lock().await;
        let declarations = {
            let readings = lock(&self.mcp_server_readings);
            if readings.is_ended {
                return McpServerStatusIngestResult::default();
            }
            Arc::clone(&readings.declarations)
        };
        let Some((reply, mut read)) = self.native_mcp_status(None).await else {
            return McpServerStatusIngestResult::default();
        };
        // A switch needs this request's own answer, never the previous display row.
        // Only confirmed settings may replace bindings, tools and approvals.
        if declarations.is_some() {
            self.update_mcp_routes(&reply, sink, &mut read, &declarations)
                .await;
            self.report_mcp_servers(&read, "mcp_status", Some(&declarations));
        }
        if lock(&self.mcp_server_readings).is_current(&declarations) {
            read
        } else {
            McpServerStatusIngestResult::default()
        }
    }

    async fn native_mcp_status(
        &self,
        selected: Option<&BTreeSet<&str>>,
    ) -> Option<(ClaudeMcpStatusReply, McpServerStatusIngestResult)> {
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
                return None;
            }
        };
        let mut reply = ClaudeMcpStatusReply::read(answer.response.as_deref());
        if let Some(rows) = &mut reply.servers {
            rows.0.retain(|row| {
                !row.is_sdk()
                    && selected.is_none_or(|names| {
                        row.name.as_deref().is_some_and(|name| names.contains(name))
                    })
            });
        }
        let read = normalize_claude_mcp_status_reply(&reply)?;
        Some((reply, read))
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
        readings.last_readings.clear();
        readings.fronted.clear();
        readings.calls.clear();
        readings.reported_servers = None;
        sink.end_leg();
    }
}

fn reported_status(
    emission: &McpServerStatusEmission,
) -> (Option<McpServerStatus>, Option<ComposedText>) {
    match emission.reading {
        McpServerReading::SwitchedOff => (None, None),
        McpServerReading::Observed(
            status @ (McpServerStatus::Failed | McpServerStatus::NeedsAuth),
        ) => (
            Some(status),
            emission.failure_text.clone().and_then(ComposedText::new),
        ),
        McpServerReading::Observed(status) => (Some(status), None),
    }
}
