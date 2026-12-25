//! A Codex session's own switch of its tool servers, stored first and then carried to its live
//! conversation: Codex takes a changed server table only through a start, resume or fork, so the
//! record takes the set and owes a fork onto it, which runs at once while the session is idle and
//! once its running turn settles otherwise.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerStatus};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{McpLegRequest, McpLiveLeg};
use sidekicks_provider::driver::mcp_server::session_switch::{McpSessionSwitch, SessionMcpServers};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusEmission, McpServerStatusSink,
};
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_std::mutex_lock::lock;

use super::proxy::current_route;
use crate::lifecycle::CodexDriver;
use crate::mcp::session_table::is_run_by_codex_table;
use crate::permission_level::codex_repository_root;
use crate::session::errors::CodexError;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};
use crate::session::slots::CodexSessionSlots;
use crate::session::state::CodexSessionRecord;

/// The switch of a Codex session's own set of tool servers: the stored set first, then the live
/// conversation, which takes it through a fork.
pub(crate) struct CodexSessionServerSwitch {
    /// The binding writes, which keep the set a relaunch reads.
    pub(crate) runtime_bindings: Arc<dyn RuntimeBindingWriter>,
    /// Every session's slot.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// The forks a changed set owes.
    pub(crate) config_forks: Arc<CodexConfigForks>,
}

impl CodexDriver {
    /// A fork may report on a new registration without a corresponding runtime binding.
    pub(crate) fn read_server_leg(&self, leg: McpLegRequest) -> Option<McpLiveLeg> {
        self.sessions
            .views
            .server_leg(&leg)
            .or_else(|| self.agents.find_map(|parts| parts.views.server_leg(&leg)))
    }

    /// Resolve the leg again just before delivery. The record also checks its producer.
    pub(crate) async fn reconnect_server(
        &self,
        mut leg: McpLegRequest,
        observed: Option<McpLiveLeg>,
    ) -> Result<(), DriverError> {
        let session = leg.session;
        let observed = observed.ok_or_else(retired_registration)?;
        let agent = self
            .agents
            .find(|parts| parts.views.server_leg(&leg).is_some());
        let (slots, forks, views) = match &agent {
            Some(parts) => (&parts.slots, &parts.config_forks, &parts.views),
            None => (
                &self.session_servers.slots,
                &self.session_servers.config_forks,
                &self.sessions.views,
            ),
        };
        forks.join(session).await;
        let (inbound, _turn) = slots.require_live_settled(session).await?;
        if views.server_leg(&leg).as_ref() != Some(&observed) {
            return Err(retired_registration().into());
        }
        if !matches!(leg.binding, McpServerBindingRef::Connector { .. }) {
            let selection = leg.selection.take().ok_or_else(retired_registration)?;
            let service = views.service(session).ok_or_else(retired_registration)?;
            if !service.serves_account(&observed.account)
                || selection.binding != leg.binding
                || current_route(
                    &service,
                    std::path::Path::new(observed.folder.path.as_str()),
                    observed.project.clone(),
                    &leg.binding,
                    std::future::ready(Ok(Some(selection))),
                )
                .await?
                .is_none()
                || !service.serves_account(&observed.account)
                || views.server_leg(&leg).as_ref() != Some(&observed)
            {
                return Err(retired_registration().into());
            }
        }
        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::ReconnectServer {
            target: Box::new((leg, observed)),
            reply,
        })
        .await?
        .map_err(DriverError::from)
    }
}

impl CodexSessionServerSwitch {
    // Switches the session's tool servers to `tool_servers`: the set is written to run `run_id`'s
    // stored leg first, then put on the live record, which owes a fork onto it. Answers
    // `AtNextStart` with no live record or once the session closed before the fork, `Applied` once
    // an idle session moved onto the fork, and `AtNextTurn` while a turn holds the fork back or
    // once the fork failed: the set is kept and the fork still owed, its failure reported on its
    // own, so the next turn forks first. Fails as the stored write fails, with nothing applied.
    async fn switch_servers(
        &self,
        session_id: SessionId,
        run_id: RunId,
        tool_servers: Vec<SessionToolServer>,
    ) -> Result<McpSessionSwitch, DriverError> {
        self.runtime_bindings
            .replace_tool_servers(run_id, tool_servers.clone())
            .await
            .map_err(DriverError::Internal)?;
        self.config_forks.join(session_id).await;
        // A session at rest has no conversation to move; its next start or resume reads the set.
        let Ok((inbound, turn)) = self.slots.require_live_settled(session_id).await else {
            return Ok(McpSessionSwitch::AtNextStart);
        };
        // A task that let its record go meanwhile left the session at rest.
        let Ok(switched) =
            call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::SwitchToolServers {
                tool_servers,
                reply,
            })
            .await
        else {
            return Ok(McpSessionSwitch::AtNextStart);
        };
        if switched != McpSessionSwitch::Applied {
            return Ok(switched);
        }
        // The idle session's fork is in flight and waits on the turn held here, so this joins it.
        let fork = self.config_forks.fork(session_id, &inbound);
        drop(turn);
        match fork.await {
            Ok(true) => Ok(McpSessionSwitch::Applied),
            Err(error) if matches!(*error, CodexError::SessionClosed { .. }) => {
                Ok(McpSessionSwitch::AtNextStart)
            }
            // A turn began before the fork ran, whose end runs it; or the fork failed, reported on
            // its own path, and stays owed to the next turn.
            Ok(false) | Err(_) => Ok(McpSessionSwitch::AtNextTurn),
        }
    }
}

impl SessionMcpServers for CodexSessionServerSwitch {
    // Each start, resume and fork switches each server the set switches on by name over Codex's
    // own `enabled = false`, so the switch's fork alone clears it.
    fn switch(
        &self,
        session_id: SessionId,
        run_id: RunId,
        tool_servers: Vec<SessionToolServer>,
    ) -> BoxFuture<'_, Result<McpSessionSwitch, DriverError>> {
        self.switch_servers(session_id, run_id, tool_servers)
            .boxed()
    }
}

/// Puts `tool_servers` on `record`, which every resume and fork composes its table from, and owes
/// the fork onto it through `config_forks`. Answers `Applied` when the session is idle, the fork
/// then running, for the caller to wait on; `AtNextTurn` while a turn runs, starts or still ends,
/// the fork running once it settles, and while the service is coming back, the fork only marked
/// owed, as the resume carries the set. Called on the session's task.
pub(crate) fn switch_codex_session_servers(
    record: &mut CodexSessionRecord,
    config_forks: &Arc<CodexConfigForks>,
    tool_servers: Vec<SessionToolServer>,
) -> McpSessionSwitch {
    record.thread_settings.tool_servers = tool_servers;
    if record.service.is_coming_back() {
        if !record.is_turn_in_flight(None)
            && let Some(proxy) = record.mcp_proxy()
        {
            proxy.withdraw_disabled(&record.thread_settings.tool_servers);
        }
        record.is_config_fork_owed = true;
        return McpSessionSwitch::AtNextTurn;
    }
    let is_turn_in_flight = record.is_turn_in_flight(None);
    config_forks.owe(record);
    if is_turn_in_flight {
        McpSessionSwitch::AtNextTurn
    } else {
        McpSessionSwitch::Applied
    }
}

/// Reports to `record`'s status leg each server a startup was heard for on its conversation that
/// the record's table no longer runs, as switched off: a fork that stays on the leg runs the new
/// table, and its conversation sends no startup for a server it does not run.
pub(crate) fn report_codex_servers_switched_off(record: &CodexSessionRecord) {
    let Some(producer) = &record.on_mcp_server_status else {
        return;
    };
    let settings = &record.thread_settings;
    let repository_root = codex_repository_root(&settings.profile_folders);
    for server_name in record.mcp_server_startups.server_names() {
        // An accepted table can narrow the saved switches. Keep the latter as
        // intent for the next start, never as evidence that the server started.
        let active = if let Some(proxy) = record.mcp_proxy() {
            lock(&proxy.bindings).contains_key(server_name)
                || is_run_by_codex_table(&[], repository_root, server_name.as_str())
        } else {
            is_run_by_codex_table(
                &settings.tool_servers,
                repository_root,
                server_name.as_str(),
            )
        };
        if !active {
            producer.report_status(McpServerStatusEmission {
                server_name: server_name.clone(),
                reading: McpServerReading::SwitchedOff,
                failure_text: None,
                tools: None,
            });
        }
    }
}

fn retired_registration() -> CodexError {
    CodexError::Transport {
        detail: "The session no longer uses this tool server.".to_owned(),
        cause: None,
    }
}

/// Start reconnecting a server only if the card still names this conversation's live binding.
pub(crate) fn reconnect(
    record: &mut CodexSessionRecord,
    config_forks: &Arc<CodexConfigForks>,
    leg: &McpLegRequest,
    observed: &McpLiveLeg,
) -> Result<(), CodexError> {
    let binding = &leg.binding;
    let Some((proxy, producer)) = record
        .mcp_proxy()
        .zip(record.on_mcp_server_status.as_ref())
        .filter(|(proxy, producer)| {
            producer.binding_id().as_ref() == Some(&leg.registration)
                && proxy.generation() == observed.generation
                && proxy.project_root() == observed.project
                && record.provider_account_id == observed.account
                && record.service.serves_account(&observed.account)
                && record.thread_settings.working_directory
                    == std::path::Path::new(observed.folder.path.as_str())
                && proxy.admits(binding)
        })
    else {
        return Err(retired_registration());
    };
    let server_name = binding.server_name().clone();
    lock(&proxy.reconnecting).insert(server_name.clone());
    producer.report_status(McpServerStatusEmission {
        server_name,
        reading: McpServerReading::Observed(McpServerStatus::Starting),
        failure_text: None,
        tools: None,
    });
    if record.service.is_coming_back() {
        if !record.is_turn_in_flight(None)
            && let Some(proxy) = record.mcp_proxy()
        {
            proxy.withdraw_disabled(&record.thread_settings.tool_servers);
        }
        record.is_config_fork_owed = true;
    } else {
        config_forks.owe(record);
    }
    Ok(())
}

/// A failed config fork has no fresh server startup notifications, so settle its pending rows.
pub(crate) fn report_failed_reconnects(record: &CodexSessionRecord, error: &CodexError) {
    let Some((proxy, producer)) = record.mcp_proxy().zip(record.on_mcp_server_status.as_ref())
    else {
        return;
    };
    let pending = std::mem::take(&mut *lock(&proxy.reconnecting));
    for server_name in pending {
        producer.report_status(McpServerStatusEmission {
            server_name,
            reading: McpServerReading::Observed(McpServerStatus::Failed),
            failure_text: Some(sidekicks_ipc::redaction::sanitize_failure_reason(
                &sidekicks_provider::driver::mcp_server::write::provider_words_without_values(
                    &error.to_string(),
                ),
                FAILURE_TEXT_MAX_CODE_POINTS,
            )),
            tools: None,
        });
    }
}
