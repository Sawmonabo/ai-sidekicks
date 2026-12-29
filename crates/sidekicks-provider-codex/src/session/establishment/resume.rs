//! A session's conversation resumed in place on its service, after the service crashed or its
//! connection came back, or once it left the old service for a new build: the resume sent with
//! every setting the record holds, its history read back, and the record moved onto it.

use std::sync::Arc;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::SessionNoticePostedPayload;
use sidekicks_provider::driver::error_causes::{RecoveryOrigin, RecoveryTarget};
use sidekicks_provider::port::tool_server_route::ToolServerOpening;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;

use super::adoption::answer_codex_resumed_turns;
use super::adoption::registration::{Opening, Reservation};
use super::mcp_read::CodexCall;
use super::resumed_thread::{
    CodexResumedThread, ContinuationSettings, ResumeKind, accept_adoption, prepare_adoption,
    read_resumed_thread,
};
use super::{
    CodexInPlaceOutcome, CodexInPlaceResume, CodexSessionEstablishment, compose_failed_resume,
};
use crate::notification_routing::CodexRoutedFrames;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::start::read_codex_loaded_threads;
use crate::session::calls::CodexSessionTask;
use crate::session::errors::CodexError;
use crate::session::recovery::ResumeSource;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::CodexTransportDiagnostic;

// Staged across retries. Installation follows the last check that can fail.
struct PreparedResume {
    reservation: Reservation,
    connection: Arc<CodexAppServerConnection>,
    loaded: bool,
    rejoining: bool,
    resumed: CodexResumedThread,
    settings: CodexThreadSettings,
    tool_servers: Option<CodexDaemonToolServers>,
}

impl CodexSessionEstablishment {
    /// Resumes the session's conversation on `service` in place, on the session's task: after its
    /// service crashed or its connection came back, or once it left the old service for a new
    /// build. The resume carries the settings the record holds now, under `binding_id`, which the
    /// caller minted and opened, the resumed conversation reporting on `function_legs`' status
    /// sink, and the conversation's turns come back with the result, so a caller can end the ones
    /// that ended unseen. A resume refused while another runtime still writes the conversation is
    /// tried again only after that writer leaves. Every failure answers `Failed`,
    /// reported.
    pub(crate) async fn resume_in_place(
        &self,
        task: &mut CodexSessionTask<'_>,
        service: Arc<CodexService>,
        binding_id: RuntimeBindingId,
        function_legs: ResumeFunctionLegs,
        should_continue: bool,
        source: ResumeSource,
    ) -> CodexInPlaceResume {
        let (live, mut writer_left) = match source {
            ResumeSource::Live(dial) => (Some(dial), None),
            ResumeSource::Moved(left) => (None, Some(left)),
            ResumeSource::Recovered => (None, None),
        };
        // Keep the attempted dial even if preparation or adoption fails after a redial.
        let mut attempted = None;
        let resumed = async {
            let connection = match &live {
                Some(dial) => Arc::clone(dial),
                None => service.connection()?,
            };
            attempted = Some(Arc::clone(&connection));
            let call = CodexCall::new(&service, &task.record.provider_account_id, &connection)?;
            let mut settings = task
                .record
                .fresh_thread_settings(&self.dependencies.services, call, None)
                .await?;
            // Thread registrations survive a crash. Only a thread still loaded
            // by this same service can hold the original listener address.
            let loaded = task.record.daemon_tool_servers.is_some()
                && read_codex_loaded_threads(&connection, Some(&service))
                    .await?
                    .contains(&task.record.thread_id);
            let opening = if loaded
                && let Some(previous) = &task.record.daemon_tool_servers
                && Arc::ptr_eq(&task.record.service, &service)
                && previous.callback_tools.proxy.origin()
                    == Some((
                        &task.record.provider_account_id,
                        settings.working_directory.as_path(),
                    )) {
                ToolServerOpening::Rejoin(previous.route())
            } else {
                ToolServerOpening::New
            };
            let rejoining = matches!(opening, ToolServerOpening::Rejoin(_));
            call.check()?;
            let tool_servers = self
                .open_tool_servers(
                    &service,
                    task.record.session_id,
                    task.record.lead_agent_id,
                    task.record.callback_tools(),
                    opening,
                )
                .await?;
            if let Some(servers) = &tool_servers {
                servers
                    .callback_tools
                    .proxy
                    .set_status(function_legs.on_mcp_server_status.clone());
            }
            crate::hooks::agents::prepare(
                &mut settings,
                &service,
                task.record.session_id,
                &task.record.provider_account_id,
                tool_servers.as_ref(),
            )
            .await?;
            loop {
                match self
                    .resume_thread(
                        task.record,
                        &settings,
                        &service,
                        &connection,
                        tool_servers.as_ref(),
                        loaded && !rejoining,
                    )
                    .await
                {
                    Err(error) if error.is_active_writer_refusal() => {
                        if let Some(left) = &mut writer_left
                            && left().await
                        {
                            continue;
                        }
                        break Err(error);
                    }
                    Ok((resumed, reservation)) => {
                        // Transfer the staged settings and routes together. Adoption
                        // unpacks them before its first wait.
                        break Ok(Box::new(PreparedResume {
                            reservation,
                            connection,
                            loaded,
                            rejoining,
                            resumed,
                            settings,
                            tool_servers,
                        }));
                    }
                    Err(error) => break Err(error),
                }
            }
        }
        .await;
        match self
            .adopt_resumed_thread(
                task,
                Arc::clone(&service),
                binding_id,
                function_legs,
                should_continue,
                resumed,
            )
            .await
        {
            Ok(resumed) => resumed,
            Err(error) => {
                let still_connected = || {
                    attempted
                        .as_ref()
                        .is_some_and(|dial| service.is_current_connection(dial))
                };
                let result =
                    compose_failed_resume(still_connected().then_some(service.as_ref()), &error)
                        .await;
                // A refusal can require an account read, during which the dial can change again.
                let is_service_lost = error.is_connection_closed() || !still_connected();
                // The actor still has its original subscription on a refused live
                // rejoin. Automatic recovery has no request to carry the action.
                let kept_refusal = match error {
                    CodexError::Driver(refusal)
                        if live.is_some()
                            && !is_service_lost
                            && refusal.recovery_action().is_some() =>
                    {
                        Some(refusal)
                    }
                    CodexError::Transport { .. }
                    | CodexError::RequestTooLarge { .. }
                    | CodexError::Unanswered { .. }
                    | CodexError::ProviderRequest { .. }
                    | CodexError::RewindBoundaryUnsupported { .. }
                    | CodexError::SessionClosed { .. }
                    | CodexError::SessionAlreadyLive { .. }
                    | CodexError::SessionTurnInFlight { .. }
                    | CodexError::TurnWithdrawn { .. }
                    | CodexError::MemoryModeNotSet(_)
                    | CodexError::MemoryModeNotMovedBack { .. }
                    | CodexError::PortFailed { .. }
                    | CodexError::Driver(_)
                    | CodexError::ConfigUnreadable(_)
                    | CodexError::AnswerSubstituted
                    | CodexError::DriverConfig { .. } => {
                        let target = task
                            .record
                            .thread_settings
                            .agent
                            .as_ref()
                            .map_or(RecoveryTarget::Lead, |agent| {
                                RecoveryTarget::Independent(&agent.name)
                            });
                        if let CodexError::Driver(driver) = &error
                            && let Some(notice) = driver.recovery_notice(
                                task.record.session_id,
                                target,
                                RecoveryOrigin::Automatic,
                            )
                        {
                            let notice = InboundDelivery::SessionNotice {
                                session_id: task.record.session_id,
                                notice: SessionNoticePostedPayload::Notice(notice),
                            };
                            self.dependencies
                                .delivery
                                .send(
                                    task.record,
                                    notice,
                                    crate::app_server_protocol::THREAD_GOAL_GET_METHOD,
                                )
                                .await;
                        }
                        CodexTransportDiagnostic::ConversationResumeFailed {
                            thread_id: task.record.thread_id.clone(),
                            error: Box::new(error),
                        }
                        .report();
                        None
                    }
                };
                CodexInPlaceResume {
                    connection: None,
                    outcome: CodexInPlaceOutcome {
                        kept_refusal,
                        answer_steer: None,
                        result,
                        is_service_lost,
                    },
                    listed_turns: Vec::new(),
                    status: None,
                    routed: CodexRoutedFrames::default(),
                }
            }
        }
    }

    // Install the new binding and rebase its usage only after Codex confirms its settings.
    async fn adopt_resumed_thread(
        &self,
        task: &mut CodexSessionTask<'_>,
        service: Arc<CodexService>,
        binding_id: RuntimeBindingId,
        function_legs: ResumeFunctionLegs,
        should_continue: bool,
        prepared: Result<Box<PreparedResume>, CodexError>,
    ) -> Result<CodexInPlaceResume, CodexError> {
        let PreparedResume {
            mut reservation,
            connection,
            loaded,
            rejoining,
            mut resumed,
            mut settings,
            mut tool_servers,
        } = *prepared?;
        settings.applied_effort = resumed.reasoning_effort.take();
        let verified = rejoining
            && task
                .record
                .daemon_tool_servers
                .as_ref()
                .zip(tool_servers.as_ref())
                .is_some_and(|(prior, next)| prior.same_addresses(next));
        let changed = resumed.needs_hook_fork || (loaded && !verified);
        // A loaded thread can ignore the resume overrides. Keep the new preference,
        // but require a fork before a turn can inherit the previous notes or grant.
        let prior = &task.record.thread_settings;
        let memory_changed = (resumed.was_held || loaded)
            && ((settings.agent.is_some()
                && prior.effective_auto_memory() != settings.effective_auto_memory())
                || prior.profile_folders.memory_folders != settings.profile_folders.memory_folders);
        let runs = answer_codex_resumed_turns(
            resumed.status,
            &resumed.listed_turns,
            group_turns_by_run(&task.record.active_turns),
        );
        let adopted = async {
            let record = &*task.record;
            let call = CodexCall::new(&service, &record.provider_account_id, &connection)?;
            let needs_fork = resumed.needs_fork(
                (resumed.was_held || loaded) && should_continue,
                changed || memory_changed || record.is_config_fork_owed,
            );
            if rejoining && needs_fork {
                // A new conversation needs a live listener during initialization.
                // Drop the staged replacement and leave the old entry alone.
                drop(tool_servers.take());
                let callbacks = record.callback_tools();
                callbacks
                    .proxy
                    .set_status(function_legs.on_mcp_server_status.clone());
                tool_servers = self
                    .open_tool_servers(
                        &service,
                        record.session_id,
                        record.lead_agent_id,
                        callbacks,
                        ToolServerOpening::New,
                    )
                    .await?;
            }
            let continuation = ContinuationSettings {
                reservation: needs_fork.then_some(&mut reservation),
                settings: &settings,
                services: &self.dependencies.services,
            };
            let (result, fork) = prepare_adoption(
                record,
                tool_servers.as_ref().filter(|_| !changed || needs_fork),
                call,
                &resumed,
                &binding_id,
                runs,
                continuation,
            )
            .await?;
            accept_adoption(call, tool_servers.as_mut(), fork.as_ref(), changed)?;
            Ok::<_, CodexError>((result, fork))
        }
        .await;
        let (result, fork) = match adopted {
            Ok(adopted) => adopted,
            Err(error) => {
                reservation.rollback().await;
                return Err(error);
            }
        };
        let record = &mut *task.record;
        if fork.is_none()
            && let Some(hooks) = &settings.agent_hooks
        {
            hooks.bind_lead(&record.thread_id);
        }
        if fork.is_none() {
            record.is_config_fork_owed |= changed || memory_changed;
            record.needs_hook_fork |= changed;
        }
        record.install_thread_settings(settings);
        record.has_daemon_hook_rows = resumed.has_daemon_hook_rows;
        record.realtime_model = resumed.realtime_model;
        record.service = service;
        let previous = record
            .mcp_proxy()
            .filter(|_| verified && fork.is_none())
            .map(|proxy| proxy.generation());
        record.daemon_tool_servers = tool_servers;
        if record.binding_id.as_ref() != Some(&binding_id) {
            record.end_mcp_server_status_leg();
            record.on_mcp_server_status = function_legs.on_mcp_server_status;
            record.binding_id = Some(binding_id);
        }
        if let Some(proxy) = record.mcp_proxy() {
            proxy.set_status(record.on_mcp_server_status.clone());
            proxy.report_bindings();
        }
        record.turn_boundaries = resumed
            .listed_turns
            .iter()
            .map(|listed| listed.id.clone())
            .collect();
        record.daybreak = resumed.daybreak;
        record.declared_output_speed = resumed.declared_output_speed;
        record.note_resumed_profile(resumed.profile_fallback.take(), resumed.was_held);
        record.thread_paths = resumed.thread_paths;
        self.record_service_process(record.session_id, &record.service);
        self.dependencies
            .provider_commands
            .discard_listing(record.session_id);
        let delivery = &self.dependencies.delivery;
        // Rebinding can drain earlier frames synchronously, before the actor returns.
        // Independent agents have their own reopener and no directory comparison.
        if record.thread_settings.agent.is_none() {
            task.routing.resumed_delivery_hold.open_for(record);
        }
        let routed = if let Some(fork) = fork {
            let previous = fork.install(record, &connection).await;
            self.dependencies.run_routes.resume_proxy(record, None);
            let thread_id = record.thread_id.clone();
            task.routing
                .move_session_thread(delivery, record, thread_id, &previous)
                .await
        } else {
            self.dependencies.run_routes.resume_proxy(record, previous);
            let thread_id = record.thread_id.clone();
            task.routing
                .rebind_session_thread(delivery, record, thread_id)
                .await
        };
        reservation.commit();
        Ok(CodexInPlaceResume {
            connection: Some(connection),
            outcome: CodexInPlaceOutcome {
                kept_refusal: None,
                answer_steer: None,
                result,
                is_service_lost: false,
            },
            listed_turns: resumed.listed_turns,
            status: resumed.status,
            routed,
        })
    }

    // `thread/resume` with every setting the record holds, the session's environment added first
    // where the service has not had it since its start, so a turn it still runs reaches the relay
    // again, then the turn history read back page by page. A reply naming another conversation
    // fails: Codex started a replacement.
    async fn resume_thread(
        &self,
        record: &CodexSessionRecord,
        settings: &CodexThreadSettings,
        service: &Arc<CodexService>,
        connection: &Arc<CodexAppServerConnection>,
        tool_servers: Option<&CodexDaemonToolServers>,
        moved: bool,
    ) -> Result<(CodexResumedThread, Reservation), CodexError> {
        let call = CodexCall::new(service, &record.provider_account_id, connection)?;
        let _claim = service.begin_thread_claim();
        let payer = call.hold()?;
        let reservation = Reservation::new(
            record,
            connection,
            &self.dependencies.hook_tools,
            Opening::Reopen(service),
        )?;
        let was_held = reservation.was_held();
        let _adoption = service.begin_request_adoption(std::slice::from_ref(&record.thread_id));
        drop(payer);
        let kind = if moved {
            ResumeKind::LoadedAdoption { was_held }
        } else if was_held {
            ResumeKind::Held
        } else {
            ResumeKind::Cold
        };
        let mut accepted = match Self::request_resume_with_settings(
            &self.dependencies.services,
            record,
            settings,
            service,
            connection,
            tool_servers,
            kind,
        )
        .await
        {
            Ok(accepted) => accepted,
            Err(error) => {
                reservation.refused();
                return Err(error);
            }
        };
        if moved {
            accepted.hooks.has_daemon = false;
        }
        match read_resumed_thread(service, record, connection, accepted, was_held).await {
            Ok(resumed) => {
                for listed in &resumed.listed_turns {
                    service.reconcile_turn(&record.thread_id, listed);
                }
                Ok((resumed, reservation))
            }
            Err(error) => {
                reservation.rollback().await;
                Err(error)
            }
        }
    }
}

// Each run of `turns`, live turns with their runs, with its turns' ids, in the order the runs
// first appear.
fn group_turns_by_run(turns: &[(String, RunId)]) -> Vec<(RunId, Vec<&str>)> {
    let mut grouped: Vec<(RunId, Vec<&str>)> = Vec::new();
    for (turn_id, run_id) in turns {
        match grouped
            .iter_mut()
            .find(|(grouped_run, _)| grouped_run == run_id)
        {
            Some((_, turn_ids)) => turn_ids.push(turn_id),
            None => grouped.push((*run_id, vec![turn_id])),
        }
    }
    grouped
}
