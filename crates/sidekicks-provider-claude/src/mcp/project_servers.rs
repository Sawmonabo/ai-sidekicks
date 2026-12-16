//! A Claude Code session's list of the person's own tool servers and its switch of one. The list
//! is Claude Code's own report: the live process's last read, else the read its binding kept, each
//! server's switch then the project's own list in the person's config. A switch is Claude Code's
//! own `mcp_toggle`, the project's for every later session: sent to the live process at once,
//! then written to the person's own config, which every session's start mirrors into its account
//! home; a write that does not land puts the live process back. A switch for a project from
//! outside a session is the same config write alone. In a chat the switch is the chat's own: the
//! daemon keeps it in the chat's record, which each later start of the chat mirrors into its
//! account home, and it reaches the chat's live process as `mcp_toggle`; nothing is written to the
//! person's config. A server's `On for runs`, the daemon's own switch,
//! reaches each live session as the same `mcp_toggle`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use futures::FutureExt as _;
use futures::future::{BoxFuture, join_all};
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::mcp_server::project_servers::{
    ProjectMcpServers, ProjectToolServer, ReportedToolServer, SessionToolServerFolder,
};
use sidekicks_provider::driver::mcp_server::status::SessionSwitchOffs;
use sidekicks_provider::wsl::{GuestHome, prepare_home};
use sidekicks_std::keyed_lock::KeyedLock;

use self::config_switch::{ClaudeConfigSwitch, write_claude_config_switch};
use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeSessionParts;
use crate::mcp::config::{
    ClaudePersonConfigFiles, read_claude_project_switch_offs, resolve_claude_config_project_key,
};
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::ClaudeControlRequest;
use crate::spawn::launch::ClaudeProcessLauncher;

mod config_switch;

/// The list and switch of the person's own servers for every Claude Code session.
pub(crate) struct ClaudeProjectServers {
    sources: Arc<ClaudeSpawnSources>,
    launcher: Arc<ClaudeProcessLauncher>,
    // The session pieces, once composed: before them no session runs a process.
    parts: Arc<OnceLock<Arc<ClaudeSessionParts>>>,
    // One write of a project's switch in the person's config at a time, by the project's key.
    config_writes: KeyedLock<String>,
}

struct ProjectConfig {
    person_config: PathBuf,
    project_key: String,
    guest: Option<Arc<GuestHome>>,
}

impl ClaudeProjectServers {
    /// The list and switch over the driver's sources, its launcher and its session pieces.
    pub(crate) fn new(
        sources: Arc<ClaudeSpawnSources>,
        launcher: Arc<ClaudeProcessLauncher>,
        parts: Arc<OnceLock<Arc<ClaudeSessionParts>>>,
    ) -> Self {
        Self {
            sources,
            launcher,
            parts,
            config_writes: KeyedLock::new(),
        }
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
        let ProjectConfig {
            person_config,
            project_key,
            ..
        } = self.project_config(&working_folder).await?;
        let switched_off = read_claude_project_switch_offs(&person_config, &project_key)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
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
            project_key,
            guest,
        } = self.project_config(&working_folder).await?;
        let _write = self.config_writes.acquire(project_key.clone()).await;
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
                project_key: &project_key,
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
            Some(live) => switch_live_process(&live, &server_name, enabled).await,
            None => Ok(()),
        }
    }

    // Carries `binding`'s run switch to each live session: off in each that runs it, on in each
    // whose own list, the project's in the person's config or a chat's, does not hold it off.
    async fn switch_live_sessions_for_runs(&self, binding: McpServerBindingRef, enabled: bool) {
        // A name past the bound of every reported name runs in no session.
        let Ok(server_name) = McpServerName::new(claude_reported_server_name(&binding)) else {
            return;
        };
        let live_sessions = self
            .parts
            .get()
            .map_or_default(|parts| parts.slots().live_sessions());
        join_all(live_sessions.iter().map(|live| async {
            let Some(reported) = live.reported_tool_servers() else {
                // Nothing failed: a process that has not reported its servers yet takes the switch
                // at its next start, from the mirror.
                tracing::info!(
                    session_id = %live.session_id,
                    server_name = server_name.as_str(),
                    "a tool server's switch for runs waits for the process's next start, as it has \
                     not reported its tool servers yet"
                );
                return;
            };
            let is_switched_other_way = reported.iter().any(|server| {
                server.server_name == server_name && server.status.is_some() != enabled
            });
            if !is_switched_other_way
                || (enabled && self.is_held_off_by_session(live, &server_name).await)
            {
                return;
            }
            if let Err(error) = switch_live_process(live, &server_name, enabled).await {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the tool server's switch for runs",
                    &error,
                );
            }
        }))
        .await;
    }

    // Whether `live`'s own list holds `server_name` off: its project's in the person's config, a
    // chat's in its record. A list that cannot be read is recorded and holds it off, so nothing
    // comes back on by itself.
    async fn is_held_off_by_session(
        &self,
        live: &LiveClaudeSession,
        server_name: &McpServerName,
    ) -> bool {
        let Some(sink) = &live.spawn_bound_legs.on_mcp_server_status else {
            return false;
        };
        match sink.read_switch_offs().await {
            SessionSwitchOffs::Chat(switch_offs) => switch_offs.contains(server_name),
            SessionSwitchOffs::Unread => true,
            SessionSwitchOffs::Project => {
                let working_folder = sidekicks_platforms::wsl::host_path(
                    live.spawn_bound_legs
                        .guest
                        .as_ref()
                        .map(|guest| &guest.place),
                    &live.spawn_bound_legs.working_directory,
                );
                let read = match self.project_config(&working_folder).await {
                    Ok(ProjectConfig {
                        person_config,
                        project_key,
                        ..
                    }) => read_claude_project_switch_offs(&person_config, &project_key)
                        .await
                        .map_err(|error| DriverError::Internal(Box::new(error))),
                    Err(error) => Err(error),
                };
                match read {
                    Ok(names) => names.iter().any(|name| name == server_name.as_str()),
                    Err(error) => {
                        record_unheard_claude_failure(
                            DriverDiagnosticKind::ToolServerConfigUnread,
                            live.session_id,
                            "the project's switch-offs for the tool server's switch for runs",
                            &error,
                        );
                        true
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
        enabled: bool,
    ) -> Result<(), DriverError> {
        let ProjectConfig {
            person_config,
            project_key,
            guest,
        } = self.project_config(&working_folder).await?;
        let server_name = claude_reported_server_name(&binding);
        let _write = self.config_writes.acquire(project_key.clone()).await;
        write_claude_config_switch(
            &self.sources,
            &self.launcher,
            ClaudeConfigSwitch {
                guest,
                server_name: &server_name,
                enabled,
                working_folder: &working_folder,
                person_config: &person_config,
                project_key: &project_key,
            },
        )
        .await
    }

    fn live_session(&self, session_id: SessionId) -> Option<Arc<LiveClaudeSession>> {
        self.parts.get()?.slots().live_session(session_id)
    }

    // The person's config file and the project's key in it for `working_folder`.
    async fn project_config(&self, working_folder: &Path) -> Result<ProjectConfig, DriverError> {
        let project_key = resolve_claude_config_project_key(&working_folder.to_string_lossy())
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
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
        let person = ClaudePersonConfigFiles::for_process(&self.sources, guest.as_deref()).await;
        Ok(ProjectConfig {
            person_config: person.person_config,
            project_key,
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

    fn switch_in_config(
        &self,
        binding: McpServerBindingRef,
        working_folder: PathBuf,
        enabled: bool,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.switch_config_server(binding, working_folder, enabled)
            .boxed()
    }

    fn reported_server_name(&self, binding: &McpServerBindingRef) -> String {
        claude_reported_server_name(binding)
    }

    fn switch_for_runs(&self, binding: McpServerBindingRef, enabled: bool) -> BoxFuture<'_, ()> {
        self.switch_live_sessions_for_runs(binding, enabled).boxed()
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
    live.read_mcp_status().await;
    let is_switched = live.reported_tool_servers().is_some_and(|servers| {
        servers
            .iter()
            .any(|server| server.server_name == *server_name && server.status.is_some() == enabled)
    });
    if is_switched {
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
        status: if enabled {
            server.status.unwrap_or(McpServerStatus::Unknown)
        } else {
            McpServerStatus::Unknown
        },
        reason: server.reason.filter(|_| enabled),
        enabled,
    }
}
