//! Session control requests that must run on the task that owns the live conversation.

use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::session_control::DriverResumeResult;
use sidekicks_provider::port::running_command_publisher::RunningCommandStart;

use super::CodexSessionIntake;
use crate::compaction::turn::CodexCompaction;
use crate::delivery::frames::turns::codex_compaction_wait_key;
use crate::mcp::live_switch::switch_codex_session_servers;
use crate::session::calls::CodexSessionTask;
use crate::session::controls::{move_codex_permission_level, update_codex_session_mode};
use crate::session::establishment::continuation::settle_owed_codex_continuation;
use crate::session::lifecycle_call::{
    CodexConversationReading, CodexLifecycleCall, CodexRunningCommandReading,
};
use crate::session::recovery::in_place_resume::{
    CodexInPlaceResumeCall, resume_codex_session_in_place,
};
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::choose_codex_mode_effort;

impl CodexSessionIntake {
    /// Applies each driver call in order with this session’s frames.
    pub(super) async fn handle_lifecycle(&mut self, call: CodexLifecycleCall) {
        let Some(record) = self.record.as_mut() else {
            // A dropped reply tells the caller the record is gone.
            return;
        };
        let parts = Arc::clone(&self.parts);
        match call {
            CodexLifecycleCall::LoginRestored {
                account,
                connection,
            } => {
                // Another login may already be pending. Keep the replacement owed on
                // the original connection and let the fork verify its payer.
                if record.provider_account_id == account
                    && !connection.is_closed()
                    && record
                        .service
                        .connection()
                        .is_ok_and(|live| Arc::ptr_eq(&live, &connection))
                {
                    self.refresh_account_tools(false);
                }
            }
            CodexLifecycleCall::ReopenAgent { connection, reply } => {
                if parts.independent_agent.is_none()
                    || !record
                        .service
                        .connection()
                        .is_ok_and(|live| Arc::ptr_eq(&live, &connection))
                {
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
            CodexLifecycleCall::BeginClose { reply } => {
                self.routing.gate().signal_intended_close();
                let _unheard = reply.send(read_held_runs(record));
            }
            CodexLifecycleCall::LetGo { exit, reply } => {
                self.let_go(exit).await;
                let _unheard = reply.send(());
            }
            CodexLifecycleCall::ToggleDaybreak { reply } => {
                let enabled = record.daybreak_enabled;
                let answer = crate::daybreak::toggle(record).await;
                if enabled != record.daybreak_enabled {
                    parts.views.show(record);
                    parts.provider_commands.refresh(record.session_id);
                }
                let _unheard = reply.send(answer);
            }
            CodexLifecycleCall::MoveLevel { params, reply } => {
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
            CodexLifecycleCall::MoveMemory { switch, reply } => {
                if record.thread_settings.auto_memory != switch {
                    record.thread_settings.auto_memory = switch;
                    parts.config_forks.owe(record);
                }
                let _unheard = reply.send(());
            }
            CodexLifecycleCall::MoveCompaction { setting, reply } => {
                if record.thread_settings.compaction.percent != setting {
                    record.thread_settings.compaction.percent = setting;
                    parts.config_forks.owe(record);
                }
                let _unheard = reply.send(());
            }
            CodexLifecycleCall::MoveMode { mode, reply } => {
                // A service on its way back resumes the conversation in the mode the record holds.
                let moved = if record.service.is_coming_back() {
                    Ok(())
                } else {
                    match record.service.connection() {
                        Ok(connection) => update_codex_session_mode(
                            &connection,
                            &record.thread_id,
                            mode,
                            &record.thread_settings.model,
                            choose_codex_mode_effort(
                                record.thread_settings.effort.as_ref(),
                                record.reasoning_effort.as_deref(),
                            ),
                        )
                        .await
                        .map_err(|error| {
                            error.refused_as(
                                RefusalCode::SessionModeNotOffered,
                                "Codex refused the mode",
                            )
                        }),
                        Err(error) => Err(error),
                    }
                };
                if moved.is_ok() {
                    // A resume and a move send the mode again.
                    record.session_mode = mode;
                }
                let _unheard = reply.send(moved);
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
