//! Session control requests that must run on the task that owns the live conversation.

use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::agent_run::AgentPayerChanged;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, ProviderSessionHandle, SelectedModel,
};
use sidekicks_provider::port::running_command_publisher::RunningCommandStart;
use sidekicks_provider::spawned_version::to_binding_version_carriers;

use super::CodexSessionIntake;
use crate::compaction::turn::CodexCompaction;
use crate::delivery::frames::turns::codex_compaction_wait_key;
use crate::mcp::live_switch::switch_codex_session_servers;
use crate::session::calls::CodexSessionTask;
use crate::session::controls::{move_codex_permission_level, prepare_codex_agent};
use crate::session::errors::CodexError;
use crate::session::establishment::continuation::settle_owed_codex_continuation;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::lifecycle_call::{
    CodexAgentOpening, CodexConversationReading, CodexLifecycleCall, CodexRunningCommandReading,
};
use crate::session::recovery::in_place_resume::{
    CodexInPlaceResumeCall, resume_codex_session_in_place,
};
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::tool_servers::recovery::live_route;

impl CodexSessionIntake {
    /// Applies each driver call in order with this session’s frames.
    pub(super) async fn handle_lifecycle(&mut self, call: CodexLifecycleCall) {
        let Some(record) = self.record.as_mut() else {
            // A dropped reply tells the caller the record is gone.
            return;
        };
        let parts = Arc::clone(&self.parts);
        match call {
            CodexLifecycleCall::HookHeld { thread_id, turn_id } => {
                parts.run_control.confirm_pause(
                    record,
                    &thread_id,
                    &turn_id,
                    &*parts.delivery.dependencies.effects,
                );
            }
            CodexLifecycleCall::AnswerUsage {
                admission,
                answer,
                reply,
            } => {
                let outcome = if admission.begin() {
                    record.answer_usage(&parts, &answer).await
                } else {
                    Ok(false)
                };
                let _unheard = reply.send(outcome);
            }
            CodexLifecycleCall::ApplyUsage {
                admission,
                read,
                thread,
                reply,
            } => {
                let result = if !admission.begin() || thread != record.thread_id {
                    Ok(())
                } else {
                    read.apply(record, &parts).await
                };
                let _unheard = reply.send(result);
            }
            CodexLifecycleCall::LoginRestored {
                refresh_tools,
                account,
                connection,
            } => {
                // Another login may already be pending. Keep the replacement owed on
                // the original connection and let the fork verify its payer.
                if record.provider_account_id == account
                    && record.inbound.held_binding().is_none()
                    && record.service.is_current_connection(&connection)
                {
                    parts.publish_login(record).await;
                    if refresh_tools {
                        self.refresh_account_tools(false);
                    }
                }
            }
            CodexLifecycleCall::ReopenAgent { connection, reply } => {
                if parts.independent_agent.is_none() || !record.service.has_primary(&connection) {
                    let _stale = reply.send(true);
                    return;
                }
                let Some(resume) = CodexInPlaceResumeCall::for_agent(record, &parts.establishment)
                else {
                    let _unbound = reply.send(false);
                    return;
                };
                let mut task = CodexSessionTask {
                    record,
                    routing: &mut self.routing,
                    waiters: &mut self.waiters,
                    context_readings: &self.context_readings,
                };
                let (outcome, routed) = Box::pin(resume_codex_session_in_place(
                    &mut task,
                    &parts.calls,
                    resume,
                ))
                .await;
                self.apply(routed).await;
                let _unheard = reply.send(
                    outcome.is_service_lost
                        || matches!(outcome.result, DriverResumeResult::Resumed { .. }),
                );
            }
            CodexLifecycleCall::PrepareAgent {
                admission,
                account,
                selected,
                posture,
                handle,
                reply,
            } => {
                if !admission.begin() {
                    let _unheard = reply.send(Err(CodexError::SessionTurnInFlight {
                        session_id: self.session_id,
                    }));
                    return;
                }
                let prepared = self
                    .prepare_agent(&account, &selected, posture, handle)
                    .await;
                let _unheard = reply.send(prepared);
            }
            CodexLifecycleCall::BeginClose { reply } => {
                self.routing.gate().signal_intended_close();
                let _unheard = reply.send(read_held_runs(record));
            }
            CodexLifecycleCall::ReleaseIdle { reply } => {
                if record.is_move_held()
                    || !read_held_runs(record).is_empty()
                    || parts.holds_session(self.session_id)
                {
                    let _unheard = reply.send(None);
                    return;
                }
                let service = Arc::clone(&record.service);
                let threads = service
                    .threads_of(&self.session_id)
                    .into_iter()
                    .filter(|id| service.registered_on(&record.inbound, id))
                    .collect();
                self.let_go(crate::run::turn_end_waiters::CodexRecordExit::Transfer)
                    .await;
                let _unheard = reply.send(Some((service, threads)));
            }
            CodexLifecycleCall::LetGo { exit, reply } => {
                self.let_go(exit).await;
                let _unheard = reply.send(());
            }
            CodexLifecycleCall::ToggleDaybreak { reply } => {
                let answer = crate::daybreak::toggle(record).await;
                parts.publish_session(record);
                let _unheard = reply.send(answer);
            }
            CodexLifecycleCall::MoveLevel {
                admission,
                params,
                reply,
            } => {
                if !admission.begin() {
                    let _unheard = reply.send(Err(CodexError::SessionTurnInFlight {
                        session_id: self.session_id,
                    }));
                    return;
                }
                let mut task = CodexSessionTask {
                    record,
                    routing: &mut self.routing,
                    waiters: &mut self.waiters,
                    context_readings: &self.context_readings,
                };
                let moved = move_codex_permission_level(&mut task, &parts, &params).await;
                let _unheard = match moved {
                    Ok(routed) => {
                        self.apply(routed).await;
                        reply.send(Ok(()))
                    }
                    Err(error) => reply.send(Err(error)),
                };
            }
            CodexLifecycleCall::ReconnectServer { target, reply } => {
                let (leg, observed) = *target;
                let _unheard = reply.send(crate::mcp::live_switch::reconnect(
                    record,
                    &parts.config_forks,
                    &leg,
                    &observed,
                ));
            }
            CodexLifecycleCall::SwitchToolServers {
                tool_servers,
                reply,
            } => {
                let switched =
                    switch_codex_session_servers(record, &parts.config_forks, tool_servers);
                let _unheard = reply.send(switched);
            }
            CodexLifecycleCall::SettleOwedContinuation { run_id, reply } => {
                let engine = parts.self_started.engine.as_ref();
                settle_owed_codex_continuation(&parts.calls, engine, record, run_id).await;
                let _unheard = reply.send(());
            }
            CodexLifecycleCall::MoveMemory {
                switch,
                retry,
                reply,
            } => {
                if retry || record.thread_settings.auto_memory != Some(switch) {
                    record.thread_settings.auto_memory = Some(switch);
                    parts.config_forks.owe(record);
                    parts.publish_session(record);
                }
                let _unheard = reply.send(());
            }
            CodexLifecycleCall::MoveCompaction { setting, reply } => {
                if record.thread_settings.compaction.config.limit_unknown {
                    let refusal = DomainError::new(
                        "Codex hasn’t reported this project’s compaction limit.",
                        RefusalCode::SessionChangeRefused,
                    );
                    let _unheard = reply.send(Err(CodexError::Driver(refusal.into())));
                    return;
                }
                if record.thread_settings.compaction.percent != setting {
                    record.thread_settings.compaction.percent = setting;
                    parts.config_forks.owe(record);
                }
                let _unheard = reply.send(Ok(()));
            }
            CodexLifecycleCall::MoveMode { params, reply } => {
                let _unheard = reply.send(record.move_session_mode(&params).await);
            }
            CodexLifecycleCall::AskSideQuestion {
                params,
                stop,
                reply,
            } => {
                let services = &parts.calls.forks.services;
                let asked = parts
                    .side_questions
                    .ask(record, services, &params, stop)
                    .await;
                let _unheard = reply.send(asked);
            }
            CodexLifecycleCall::BeginCompaction {
                compaction_id,
                reply,
            } => {
                // The turn check, the conversation's reading and the mark are made together; a
                // goal's run waiting for the next turn Codex starts counts as a turn in flight.
                let begun = if record.is_turn_in_flight(None)
                    || parts.run_routes.has_goal_turn_claim(record.session_id)
                {
                    None
                } else {
                    let reading = read_conversation(record);
                    if reading.connection.is_ok() {
                        record.delivery.compaction = Some(CodexCompaction::Requested {
                            compaction_id,
                            given_back_failure: None,
                            running_given_back_turn: None,
                        });
                    }
                    Some(reading)
                };
                let _unheard = reply.send(begun);
            }
            CodexLifecycleCall::WithdrawCompaction {
                compaction_id,
                withdrawal,
                reply,
            } => {
                let withdrawn = parts
                    .delivery
                    .withdraw_compaction(record, compaction_id, withdrawal)
                    .await;
                let _unheard = reply.send(withdrawn);
            }
            CodexLifecycleCall::ReadConversation { reply } => {
                let _unheard = reply.send(read_conversation(record));
            }
            CodexLifecycleCall::RefreshCommand { item_id } => {
                if let Some(sets) = parts.ports.command_output.port() {
                    refresh_command(record, &item_id, sets);
                }
            }
            CodexLifecycleCall::ReadRunningCommand { start, reply } => {
                let item = start.command_id.as_str();
                if let Some(sets) = parts.ports.command_output.port() {
                    refresh_command(record, item, sets);
                }
                let reading = record
                    .delivery
                    .running_command_by_item_id
                    .get(item)
                    .and_then(|command| {
                        let held = command.start.as_ref()?;
                        if !start.identifies(held) {
                            return None;
                        }
                        let service = command.service.upgrade()?;
                        service
                            .registered_on(&record.inbound, &command.thread_id)
                            .then(|| CodexRunningCommandReading {
                                connection: service.connection(),
                                thread_id: command.thread_id.clone(),
                                terminal_process_id: command.terminal_process_id.clone(),
                                executor_process_id: held.process_id.clone(),
                            })
                    });
                let _unheard = reply.send(reading);
            }
        }
    }

    // Keep the payer and the exact connection through the setting reads, any permission
    // move and the resulting binding. Leaving full access already forks onto fresh settings.
    async fn prepare_agent(
        &mut self,
        account: &ProviderAccountId,
        selected: &SelectedModel,
        posture: ExecutionPosture,
        mut handle: Box<ProviderSessionHandle>,
    ) -> Result<CodexAgentOpening, CodexError> {
        let session_id = self.session_id;
        let unavailable = || CodexError::Driver(session_process_unavailable(session_id).into());
        let record = self.record.as_mut().ok_or_else(unavailable)?;
        let parts = &self.parts;
        if parts.independent_agent != Some(record.lead_agent_id) {
            return Err(unavailable());
        }
        if record.is_turn_in_flight(None) {
            return Err(CodexError::SessionTurnInFlight { session_id });
        }
        let service = Arc::clone(&record.service);
        let payer = match service.dependencies().switching.lease_opening(&service) {
            Ok(lease) => lease,
            Err(landing) => return Ok(CodexAgentOpening::Changing(landing)),
        };
        if account != &record.provider_account_id {
            // A first-request refusal can restore the previous payer after the queue
            // read its leg. Retry only when that payer is already visible in storage.
            let leg = parts
                .engine
                .read_session_leg(
                    session_id,
                    crate::DESCRIPTOR.provider_id(),
                    parts.independent_agent,
                )
                .await
                .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?;
            if leg.is_some_and(|leg| {
                leg.spawn_config.provider_account_id == record.provider_account_id
            }) {
                return Err(CodexError::Driver(AgentPayerChanged.into()));
            }
            return Err(unavailable());
        }
        let connection = service.connection()?;
        let call = CodexCall::new(&service, account, &connection)?;
        service.check_personal_home()?;
        let version = service.version_reading().ok_or_else(unavailable)?;
        let mut task = CodexSessionTask {
            record,
            routing: &mut self.routing,
            waiters: &mut self.waiters,
            context_readings: &self.context_readings,
        };
        let routed = prepare_codex_agent(&mut task, parts, call, selected, posture).await?;
        self.apply(routed).await;
        call.check()?;
        let record = self.record.as_ref().ok_or_else(unavailable)?;
        handle.resume_handle.clone_from(&record.thread_id);
        handle.spawned_version = to_binding_version_carriers(&version);
        live_route(
            record,
            &record.thread_id,
            record.daemon_tool_servers.as_ref(),
        )
        .apply(&mut handle.runtime_metadata);
        Ok(CodexAgentOpening::Ready(handle, payer))
    }
}

// Codex can emit item/started before an approval creates the process. Join
// that later arrival on the same serial queue that accepted and ends the item.
fn refresh_command(record: &mut CodexSessionRecord, item_id: &str, sets: &RunningCommandSets) {
    let Some(command) = record.delivery.running_command_by_item_id.get_mut(item_id) else {
        return;
    };
    let Some(start) = command.start.as_mut() else {
        return;
    };
    let Some(relayed) = command
        .service
        .upgrade()
        .filter(|service| service.registered_on(&record.inbound, &command.thread_id))
        .and_then(|service| service.exec_relay())
        .and_then(|relay| relay.relayed_command(record.session_id, &start.command_id))
        .filter(|relay| {
            relay.owns_turn(&command.thread_id, &command.turn_id, start.run_id)
                && start.process_id.as_ref() != Some(&relay.executor_process_id)
        })
    else {
        return;
    };
    if sets.attach_command_process(
        &RunningCommandStart::from(&*start),
        relayed.executor_process_id.clone(),
        relayed.accepts_input,
    ) {
        start.process_id = Some(relayed.executor_process_id);
        start.accepts_input = relayed.accepts_input;
    }
}

// Every run the record still holds a turn of, live, starting or ending, each once.
fn read_held_runs(record: &CodexSessionRecord) -> Vec<RunId> {
    let mut runs: Vec<RunId> = Vec::new();
    let held = record
        .active_turns
        .iter()
        .map(|(_, run_id)| *run_id)
        .chain(
            record
                .interrupted_run_by_turn_id
                .iter()
                .map(|(_, run_id)| *run_id),
        )
        .chain(
            record
                .paused_run_id_by_interrupted_turn_id
                .values()
                .copied(),
        )
        .chain(record.delivery.retried_run_id_by_turn_id.values().copied())
        .chain(
            record
                .delivery
                .starting_turns
                .iter()
                .map(|starting| starting.run_id),
        );
    for run_id in held {
        if !runs.contains(&run_id) {
            runs.push(run_id);
        }
    }
    runs
}

// The record's live conversation, with the key its compaction waits on.
fn read_conversation(record: &CodexSessionRecord) -> CodexConversationReading {
    CodexConversationReading {
        proxy: record.mcp_proxy().cloned(),
        connection: record.service.connection(),
        provider_account_id: record.provider_account_id.clone(),
        thread_id: record.thread_id.clone(),
        wait_key: codex_compaction_wait_key(record, &record.thread_id),
    }
}
