//! The live process reports which server a name identifies. Project switches also reach
//! the person's config. Chat and app switches stay in the daemon and the isolated account
//! home. If the home is shared, only a relaunch may change those switches.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use futures::FutureExt as _;
use futures::future::{BoxFuture, join_all};
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::requests::{
    McpLiveApplicationOutcome, McpLiveApplicationResult,
};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::agent_run::AgentRuns;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::mcp_server::project_servers::{
    ProjectMcpServers, ProjectToolServer, ReportedToolServer, SessionToolServerFolder,
};
use sidekicks_provider::driver::mcp_server::status::{McpServerReading, SessionSwitchOffs};
use sidekicks_provider::driver::mcp_server::write::{
    McpConfigSelection, McpServerObserved, McpServerObservedEntry,
};
use sidekicks_provider::wsl::{GuestHome, prepare_home};
use sidekicks_std::keyed_lock::KeyedLock;

use self::config_switch::{ClaudeConfigSwitch, write_claude_config_switch};
use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeSessionParts;
use crate::mcp::config::ClaudePersonConfigFiles;
use crate::mcp::config::publication::{ConfigAccess, ProjectSwitches};
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::ClaudeControlRequest;
use crate::spawn::launch::ClaudeProcessLauncher;

pub(crate) mod config_switch;

/// The list and switch of the person's own servers for every Claude Code session.
pub(crate) struct ClaudeProjectServers {
    sources: Arc<ClaudeSpawnSources>,
    launcher: Arc<ClaudeProcessLauncher>,
    // The session pieces, once composed: before them no session runs a process.
    parts: Arc<OnceLock<Arc<ClaudeSessionParts>>>,
    agents: Arc<AgentRuns<ClaudeSessionParts>>,
    // One write of a project's switch in the person's config at a time, by the project's key.
    config_writes: KeyedLock<String>,
}

struct ProjectConfig {
    person_config: PathBuf,
    switches: ProjectSwitches,
    guest: Option<Arc<GuestHome>>,
}

impl ClaudeProjectServers {
    /// The list and switch over the driver's sources, its launcher and its session pieces.
    pub(crate) fn new(
        sources: Arc<ClaudeSpawnSources>,
        launcher: Arc<ClaudeProcessLauncher>,
        parts: Arc<OnceLock<Arc<ClaudeSessionParts>>>,
        agents: Arc<AgentRuns<ClaudeSessionParts>>,
    ) -> Self {
        Self {
            sources,
            launcher,
            parts,
            agents,
            config_writes: KeyedLock::new(),
        }
    }

    /// Every live lead and independent agent process, once even if several runs share it.
    pub(super) fn live_sessions(&self) -> Vec<Arc<LiveClaudeSession>> {
        let mut sessions = self
            .parts
            .get()
            .map_or_default(|parts| parts.slots().live_sessions());
        for id in self.agents.bound_runs() {
            if let Some(parts) = self.agents.running(id) {
                for live in parts.slots().live_sessions() {
                    if !sessions.iter().any(|known| Arc::ptr_eq(known, &live)) {
                        sessions.push(live);
                    }
                }
            }
        }
        sessions
    }

    // The servers the live process last reported, each on unless Claude Code reported it
    // switched off; else `kept`, each switched as the person's config switches it for the project
    // of `folder`, or in a chat as its record keeps it.
    async fn read_servers(
        &self,
        session_id: SessionId,
        folder: Option<SessionToolServerFolder>,
        kept: Option<Vec<ReportedToolServer>>,
    ) -> Result<Option<Vec<ProjectToolServer>>, DriverError> {
        let reported = self
            .live_session(session_id)
            .and_then(|live| live.reported_tool_servers());
        if let Some(reported) = reported {
            return Ok(Some(
                reported
                    .into_iter()
                    .map(|server| {
                        let enabled = server.status.is_some();
                        list_server(server, enabled)
                    })
                    .collect(),
            ));
        }
        let (Some(kept), Some(folder)) = (kept, folder) else {
            return Ok(None);
        };
        let working_folder = match folder {
            SessionToolServerFolder::Project(working_folder) => working_folder,
            SessionToolServerFolder::Chat(switch_offs) => {
                return Ok(Some(
                    kept.into_iter()
                        .map(|server| {
                            let enabled = !switch_offs.contains(&server.server_name);
                            list_server(server, enabled)
                        })
                        .collect(),
                ));
            }
        };
        let switched_off = self
            .project_config(&working_folder)
            .await?
            .switches
            .disabled;
        Ok(Some(
            kept.into_iter()
                .map(|server| {
                    let enabled = !switched_off
                        .iter()
                        .any(|name| name == server.server_name.as_str());
                    list_server(server, enabled)
                })
                .collect(),
        ))
    }

    // Switches the server in the live process, read back from its report, then in the person's
    // config, read back from the file; a config write that does not land switches the live
    // process back. The project's switch is held across both, so two switches of one project
    // never leave the file and a live process disagreeing.
    async fn switch_server(
        &self,
        session_id: SessionId,
        working_folder: PathBuf,
        server_name: McpServerName,
        enabled: bool,
    ) -> Result<(), DriverError> {
        let ProjectConfig {
            person_config,
            switches,
            guest,
        } = self.project_config(&working_folder).await?;
        let _write = self.config_writes.acquire(switches.key.clone()).await;
        let live = self.live_session(session_id);
        if let Some(live) = &live {
            switch_live_process(live, &server_name, enabled).await?;
        }
        let written = write_claude_config_switch(
            &self.sources,
            &self.launcher,
            ClaudeConfigSwitch {
                guest,
                server_name: server_name.as_str(),
                enabled,
                working_folder: &working_folder,
                person_config: &person_config,
                switches: &switches,
            },
        )
        .await;
        if written.is_err()
            && let Some(live) = &live
            && let Err(error) = switch_live_process(live, &server_name, !enabled).await
        {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "the tool server's switch back after its config write failed",
                &error,
            );
        }
        written
    }

    // Switches the server in the chat's live process, read back from its report; a chat with no
    // process takes the switch from its record at its next start.
    async fn switch_chat_server(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
        enabled: bool,
    ) -> Result<(), DriverError> {
        match self.live_session(session_id) {
            Some(live) if live.launch_held.uses_launch_switches() => {
                // A live toggle writes its home. A chat may never change the person's file.
                if !enabled {
                    live.block_mcp_server(server_name).await;
                }
                live.launch_held.require_relaunch_before_next_turn();
                Ok(())
            }
            Some(live) => switch_live_process(&live, &server_name, enabled).await,
            None => Ok(()),
        }
    }

    // Carries `binding`'s run switch to each live session: off in each that runs it, on in each
    // whose own list, the project's in the person's config or a chat's, does not hold it off.
    async fn switch_live_sessions_for_runs(
        &self,
        binding: McpServerBindingRef,
        enabled: bool,
    ) -> Vec<McpLiveApplicationResult> {
        // A name past the bound of every reported name runs in no session.
        let Ok(server_name) = McpServerName::new(claude_reported_server_name(&binding)) else {
            return Vec::new();
        };
        let live_sessions = self.live_sessions();
        join_all(
            live_sessions
                .iter()
                .map(|live| self.switch_session_for_runs(live, &binding, &server_name, enabled)),
        )
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    // Report only sessions using this exact binding. A launch exclusion can hide its row.
    async fn switch_session_for_runs(
        &self,
        live: &LiveClaudeSession,
        binding: &McpServerBindingRef,
        name: &McpServerName,
        enabled: bool,
    ) -> Option<McpLiveApplicationResult> {
        let sink = live.spawn_bound_legs.on_mcp_server_status.as_ref()?;
        let binding_id = sink.binding_id()?;
        let current = live.mcp_binding(name);
        let launch_only = live.launch_held.uses_launch_switches();
        match &current {
            Some((source, on)) if source != binding || *on == enabled => return None,
            Some(_) => {}
            None if live.launch_held.withheld(binding) => {
                if !enabled {
                    return None;
                }
            }
            None => {
                // Before a report, keep the launch safeguard without claiming a match.
                if launch_only {
                    defer_run_switch(live, binding, name, enabled).await;
                }
                return None;
            }
        }
        let result = |failure: Option<RefusalCode>| McpLiveApplicationResult {
            session_id: live.session_id,
            binding_id: binding_id.clone(),
            outcome: if failure.is_some() {
                McpLiveApplicationOutcome::Failed
            } else {
                McpLiveApplicationOutcome::Applied
            },
            error_code: failure.map(|code| code.as_str().to_owned()),
            detail: None,
        };
        if enabled {
            match self.is_held_off_by_session(live, name).await {
                Some(true) => return None,
                Some(false) => {}
                None => {
                    live.launch_held.require_relaunch_before_next_turn();
                    return Some(result(Some(RefusalCode::McpServerConfigUnreadable)));
                }
            }
            if sink.binding_id().as_ref() != Some(&binding_id) || live.mcp_binding(name) != current
            {
                return None;
            }
        }
        if !launch_only && current.is_some() {
            match switch_live_process(live, name, enabled).await {
                Ok(())
                    if sink.binding_id().as_ref() == Some(&binding_id)
                        && live
                            .mcp_binding(name)
                            .is_some_and(|(source, on)| &source == binding && on == enabled) =>
                {
                    return Some(result(None));
                }
                Ok(()) => {}
                Err(error) => record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the tool server's switch for runs",
                    &error,
                ),
            }
        }
        defer_run_switch(live, binding, name, enabled).await;
        Some(result(Some(RefusalCode::ProviderUnavailable)))
    }

    // Whether `live`'s own list holds `server_name` off: its project's in the person's config, a
    // chat's in its record. A list that cannot be read is recorded and holds it off, so nothing
    // comes back on by itself.
    async fn is_held_off_by_session(
        &self,
        live: &LiveClaudeSession,
        server_name: &McpServerName,
    ) -> Option<bool> {
        let sink = live.spawn_bound_legs.on_mcp_server_status.as_ref()?;
        match sink.read_switch_offs().await {
            SessionSwitchOffs::Chat(switch_offs) => Some(switch_offs.contains(server_name)),
            SessionSwitchOffs::Unread => None,
            SessionSwitchOffs::Project => {
                let working_folder = sidekicks_platforms::wsl::host_path(
                    live.spawn_bound_legs
                        .guest
                        .as_ref()
                        .map(|guest| &guest.place),
                    &live.spawn_bound_legs.working_directory,
                );
                let read = self
                    .project_config(&working_folder)
                    .await
                    .map(|config| config.switches.disabled);
                match read {
                    Ok(names) => Some(names.iter().any(|name| name == server_name.as_str())),
                    Err(error) => {
                        record_unheard_claude_failure(
                            DriverDiagnosticKind::ToolServerConfigUnread,
                            live.session_id,
                            "the project's switch-offs for the tool server's switch for runs",
                            &error,
                        );
                        None
                    }
                }
            }
        }
    }

    // Switches `binding`'s server in the person's config alone, read back from the file.
    async fn switch_config_server(
        &self,
        binding: McpServerBindingRef,
        working_folder: PathBuf,
        selection: McpConfigSelection,
        enabled: bool,
    ) -> Result<(), DriverError> {
        let ProjectConfig {
            person_config,
            switches,
            guest,
        } = self.project_config(&working_folder).await?;
        if switches.selection() != selection {
            return Err(refuse_switch(None, None));
        }
        let server_name = claude_reported_server_name(&binding);
        let _write = self.config_writes.acquire(switches.key.clone()).await;
        write_claude_config_switch(
            &self.sources,
            &self.launcher,
            ClaudeConfigSwitch {
                guest,
                server_name: &server_name,
                enabled,
                working_folder: &working_folder,
                person_config: &person_config,
                switches: &switches,
            },
        )
        .await
    }

    fn live_session(&self, session_id: SessionId) -> Option<Arc<LiveClaudeSession>> {
        self.parts.get()?.slots().live_session(session_id)
    }

    // The person's config file and the project's key in it for `working_folder`.
    async fn project_config(&self, working_folder: &Path) -> Result<ProjectConfig, DriverError> {
        let guest = match sidekicks_platforms::distribution_of(working_folder) {
            Some(location) => {
                let distro = DistroName::new(location.distro).ok_or_else(|| {
                    DriverError::Internal(Box::new(std::io::Error::other(
                        "invalid WSL distribution name",
                    )))
                })?;
                let guest = prepare_home(
                    &self.sources.spawner,
                    &WslPlace { distro },
                    &DESCRIPTOR,
                    None,
                )
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
                Some(Arc::new(guest))
            }
            None => None,
        };
        let person = ClaudePersonConfigFiles::for_process(&self.sources, guest.as_deref(), None)
            .await
            .map_err(crate::lifecycle::internal)?;
        let switches = ConfigAccess {
            sources: &self.sources,
            guest: guest.as_deref(),
            person: &person,
        }
        .switches(working_folder, None, None)
        .await
        .map_err(crate::lifecycle::internal)?;
        Ok(ProjectConfig {
            person_config: person.person_config,
            switches,
            guest,
        })
    }
}

impl ProjectMcpServers for ClaudeProjectServers {
    fn read(
        &self,
        session_id: SessionId,
        folder: Option<SessionToolServerFolder>,
        kept: Option<Vec<ReportedToolServer>>,
    ) -> BoxFuture<'_, Result<Option<Vec<ProjectToolServer>>, DriverError>> {
        self.read_servers(session_id, folder, kept).boxed()
    }

    fn switch(
        &self,
        session_id: SessionId,
        folder: SessionToolServerFolder,
        server_name: McpServerName,
        enabled: bool,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        match folder {
            SessionToolServerFolder::Project(working_folder) => self
                .switch_server(session_id, working_folder, server_name, enabled)
                .boxed(),
            SessionToolServerFolder::Chat(_) => self
                .switch_chat_server(session_id, server_name, enabled)
                .boxed(),
        }
    }

    fn observe_config_switch(
        &self,
        binding: McpServerBindingRef,
        working_folder: PathBuf,
    ) -> BoxFuture<'_, Result<McpServerObserved, DriverError>> {
        async move {
            let switches = self.project_config(&working_folder).await?.switches;
            let name = claude_reported_server_name(&binding);
            Ok(McpServerObserved {
                entry: McpServerObservedEntry::Switch(!switches.disabled.contains(&name)),
                selection: Some(switches.selection()),
                unconfirmed_reload: None,
                config_version: None,
                config_files: Vec::new(),
            })
        }
        .boxed()
    }

    fn switch_in_config(
        &self,
        binding: McpServerBindingRef,
        working_folder: PathBuf,
        selection: McpConfigSelection,
        enabled: bool,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.switch_config_server(binding, working_folder, selection, enabled)
            .boxed()
    }

    fn reported_server_name(&self, binding: &McpServerBindingRef) -> String {
        claude_reported_server_name(binding)
    }

    fn switch_for_runs(
        &self,
        binding: McpServerBindingRef,
        enabled: bool,
    ) -> BoxFuture<'_, Vec<McpLiveApplicationResult>> {
        self.switch_live_sessions_for_runs(binding, enabled).boxed()
    }
}

// Block calls until the replacement process starts. Never block a different declaration
// that took this name during the provider read.
async fn defer_run_switch(
    live: &LiveClaudeSession,
    binding: &McpServerBindingRef,
    name: &McpServerName,
    enabled: bool,
) {
    live.launch_held.require_relaunch_before_next_turn();
    if !enabled
        && live
            .mcp_binding(name)
            .is_none_or(|(source, _)| &source == binding)
    {
        live.block_mcp_server(name.clone()).await;
    }
}

// Sends `mcp_toggle` to `live` and reads its servers again, so its list shows the switch. Fails
// with `provider.unavailable` where the read does not show the server switched, its cause Claude
// Code's words where it refused the request.
async fn switch_live_process(
    live: &LiveClaudeSession,
    server_name: &McpServerName,
    enabled: bool,
) -> Result<(), DriverError> {
    let answer = live
        .channel
        .send_control_request(ClaudeControlRequest::McpToggle {
            server_name: server_name.as_str().to_owned(),
            enabled,
        })
        .await;
    let read = live.read_mcp_status().await;
    let mut rows = read
        .emissions
        .iter()
        .filter(|row| row.server_name == *server_name);
    // The connection itself can fail even though the switch took effect.
    let switched = match rows.next().map(|row| row.reading) {
        None | Some(McpServerReading::Observed(McpServerStatus::Unknown)) => false,
        Some(McpServerReading::SwitchedOff) => !enabled,
        Some(McpServerReading::Observed(_)) => enabled,
    };
    if switched && rows.next().is_none() {
        return Ok(());
    }
    let error = answer.err();
    let words = match &error {
        Some(ClaudeSessionError::ControlRequestRefused { provider_error, .. }) => {
            Some(provider_error.clone())
        }
        _ => None,
    };
    Err(refuse_switch(words.as_deref(), error))
}

// The refusal of a switch that did not land: `provider.unavailable`, its `cause` Claude Code's own
// `words` where it gave any, any credential they quote masked, which the switch's row shows; none
// of the daemon's own words stand in for them. `error`, where there is one, is kept as its source.
fn refuse_switch(words: Option<&str>, error: Option<ClaudeSessionError>) -> DriverError {
    let mut detail = Map::from_iter([(
        "providerId".to_owned(),
        Value::from(DESCRIPTOR.provider_id().as_str()),
    )]);
    if let Some(words) = words.and_then(read_provider_words) {
        detail.insert("cause".to_owned(), Value::from(words.as_str()));
    }
    let refusal = DomainError::new(
        "Claude Code did not switch the tool server",
        RefusalCode::ProviderUnavailable,
    )
    .with_detail(Value::Object(detail));
    DriverError::from(match error {
        Some(error) => refusal.with_source(error),
        None => refusal,
    })
}

// One row of the list: `server` as reported, on where `enabled`, a server switched off reading
// `unknown` with no reason.
fn list_server(server: ReportedToolServer, enabled: bool) -> ProjectToolServer {
    ProjectToolServer {
        server_name: server.server_name,
        binding: server.binding,
        status: if enabled {
            server.status.unwrap_or(McpServerStatus::Unknown)
        } else {
            McpServerStatus::Unknown
        },
        reason: server.reason.filter(|_| enabled),
        enabled,
    }
}
