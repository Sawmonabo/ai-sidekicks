//! Resumes a conversation by handle, rebinds live turns and restores helpers parent first.
//! A loaded thread can keep its original settings and active turn. A new continuation then uses
//! a checked fork once the thread is idle. A running continuation keeps its original turn.

use std::error::Error;
use std::sync::Arc;

use serde_json::value::RawValue;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, LiveRunResume, OpenTurnResume, ProviderTurnAnswer, ResumeSessionParams,
    ResumedRunAnswer,
};
use sidekicks_provider::port::tool_server_route::ToolServerOpening;
use sidekicks_provider::run::turn_end::StartedTurn;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use tokio::time::Instant;

use self::registration::Reservation;
use super::continuation::{find_cut_turns, read_cut_turns};
use super::helpers::{CodexReopenedHelper, bind_codex_helper_run, order_parents_first};
use super::mcp_read::CodexCall;
use super::resumed_thread::{
    CodexResumedThread, ContinuationSettings, ReopenTarget, ResumeKind, ResumeReply,
    accept_adoption, prepare_adoption, read_resumed_thread, request_thread_resume,
};
use super::{CodexEstablishedSession, CodexHandleResume, CodexSessionEstablishment};
use crate::app_server_protocol::TurnItemsView;
use crate::delivery::memory::{CodexBoundChildRun, CodexChildRun, HelperAdmission};
use crate::exec_relay::session_environments::SessionEnvironment;
use crate::run::control::record::arm_lead_pause;
use crate::run::routes::{CodexRunBinding, CodexRunRoutes};
use crate::run::turn_interrupt::interrupt_codex_running_turn;
use crate::service::home::CodexConversationHome;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::service::supervisor::start::read_codex_loaded_threads;
use crate::service::supervisor::{CODEX_UNLOAD_TIMEOUT, CodexService};
use crate::session::context_reading::{CodexContextStart, read_codex_kept_context};
use crate::session::errors::CodexError;
use crate::session::establishment::kept_writers::{let_go_on_kept_services, still_written};
use crate::session::establishment::settings::{
    compose_resume_settings_request, require_execution_posture,
};
use crate::session::history::{
    CodexListedTurn, compose_codex_newest_turn_page, read_codex_open_wait,
    read_codex_resumed_newest_turn,
};
use crate::session::owed_turn_ends::is_codex_turn_in_progress;
use crate::session::slots::unsubscribe_codex_thread;
use crate::session::state::{CodexEstablishedConversation, CodexSessionRecord};
use crate::thread::settings::compose_codex_bare_thread_resume_params;
use crate::thread::settings::tool_servers::recovery;
use crate::thread::view::{CodexThreadPaths, CodexThreadStatus};
use crate::transport::connection::CodexAppServerConnection;

pub(crate) mod registration;

/// The adopted helper, its newest turn and its metered usage.
pub(crate) struct CodexRestoredHelper {
    /// The helper's conversation, whose id is the helper's own.
    pub(crate) thread_id: String,
    /// Its newest turn as Codex read it at the adoption; one listed over is ended as the session
    /// opens, since Codex sent its end while the daemon was away, as the daemon's where it is held.
    pub(crate) newest_turn: CodexListedTurn,
    /// The spend already metered on it; zero until the caller reads it.
    pub(crate) prior_emitted: UsageAxisCounts,
    /// The current settings reported at recovery.
    pub(crate) settings: crate::delivery::children::CodexHelperSettings,
}

/// A live helper run, with the run it was started beneath, whether the service holds its
/// conversation loaded, whether it is held on the person, and its newest turn and model once read.
struct AdoptedHelper {
    role: Option<String>,
    turn: Option<OpenTurnResume>,
    // Its id, which is its conversation's.
    subagent_id: SubagentId,
    run_id: RunId,
    parent_run_id: RunId,
    // The conversation of the helper it runs under, `None` under the lead.
    parent_thread_id: Option<String>,
    // The tools Codex reports it was started with, once read; a helper whose read Codex refused
    // is not restored.
    multi_agent_version: CodexMultiAgentVersion,
    is_loaded: bool,
    is_held: bool,
    has_lost_hook: bool,
    newest_turn: Option<CodexListedTurn>,
    open_wait: Option<String>,
    settings: crate::delivery::children::CodexHelperSettings,
}

impl CodexSessionEstablishment {
    /// Resumes by handle with the session's settings, waiting out a close or a draining service.
    /// Return an actionable local refusal intact after the same cleanup as a failed resume.
    pub(crate) async fn resume_by_handle(
        &self,
        params: &ResumeSessionParams,
    ) -> Result<CodexHandleResume, DriverError> {
        let mut service = None;
        match Box::pin(self.adopt_conversation(params, &mut service)).await {
            Ok((result, established)) => Ok(CodexHandleResume {
                result,
                established: Some(established),
            }),
            Err(error) => {
                if let Some(agent) = self.dependencies.agent.as_deref()
                    && let Some(relay) = service.as_ref().and_then(|service| service.exec_relay())
                {
                    relay.retire_session_environment(SessionEnvironment::conversation(
                        params.session_id,
                        Some(agent),
                    ));
                }
                CodexHandleResume::failed(service.as_deref(), error).await
            }
        }
    }

    async fn adopt_conversation(
        &self,
        params: &ResumeSessionParams,
        started: &mut Option<Arc<CodexService>>,
    ) -> Result<(DriverResumeResult, CodexEstablishedSession), CodexError> {
        let home =
            CodexConversationHome::checked(&params.runtime_metadata).map_err(CodexError::Driver)?;
        let mut composed = self
            .compose_thread_settings(compose_resume_settings_request(params))
            .await?;
        let execution_posture = require_execution_posture(params.execution_posture.as_ref())?;
        let account = &params.provider_account_id;
        let service = self.start_service(account, home, composed.guest).await?;
        *started = Some(Arc::clone(&service));
        let session_id = params.session_id;
        let enrollment = self.dependencies.services.enroll(&service, session_id)?;
        // A resting agent's switch can land before its workflow opens the original checkout.
        if self.dependencies.agent.is_some() {
            let switching = &service.dependencies().switching;
            switching.carry_for_adoption(&service, account).await?;
        }
        let connection = service.connection()?;
        let call = CodexCall::new(&service, account, &connection)?;
        self.prepare_launch(&mut composed.thread_settings, session_id, call)
            .await?;
        let loaded = read_codex_loaded_threads(&connection, Some(&service)).await?;
        let thread_id = params.resume_handle.clone();
        let is_loaded = loaded.contains(&thread_id);
        let callbacks = crate::agent_list::CodexCallbackTools::new(
            params.callback_tools.as_ref(),
            &params.agent_pack,
            composed.thread_settings.subagent_policy.as_ref(),
            params.agent_settings.as_ref(),
            params.on_mcp_server_status.clone(),
        );
        let (opening, prior_table) = if is_loaded {
            let route = self.dependencies.tool_server_route.port();
            recovery::opening(
                params,
                &service,
                &composed.thread_settings.working_directory,
                route.map(|route| route.listen_port()),
                &callbacks.proxy,
            )
        } else {
            (ToolServerOpening::New, None)
        };
        let is_moved = is_loaded && matches!(opening, ToolServerOpening::New);
        let daemon_tool_servers = self
            .open_tool_servers(&service, session_id, params.agent_id, callbacks, opening)
            .await?;
        crate::hooks::agents::prepare(
            &mut composed.thread_settings,
            &service,
            session_id,
            account,
            daemon_tool_servers.as_ref(),
        )
        .await?;
        let (inbound, receiver) = self.inbound(session_id);
        let mut record = Box::new(CodexSessionRecord::new(CodexEstablishedConversation {
            session_id,
            lead_agent_id: params.agent_id,
            service: Arc::clone(&service),
            inbound,
            thread_id: thread_id.clone(),
            binding_id: Some(params.binding_id.clone()),
            provider_account_id: account.clone(),
            turn_boundaries: Vec::new(),
            thread_settings: composed.thread_settings,
            execution_posture,
            session_mode: params.mode,
            output_speed_request: params
                .output_speed
                .as_ref()
                .map(|level| level.as_str().to_owned()),
            declared_output_speed: None,
            // Read from the resume's reply once it answers.
            thread_paths: CodexThreadPaths::default(),
            // The resume's own sink, bound to the binding it runs under.
            on_mcp_server_status: params.on_mcp_server_status.clone(),
            daemon_tool_servers,
        }));
        let mut helpers = order_parents_first(
            find_live_helpers(&params.live_runs, &loaded),
            |helper| helper.run_id,
            |helper| Some(helper.parent_run_id),
        );
        let registered: Vec<String> = std::iter::once(thread_id.clone())
            .chain(
                helpers
                    .iter()
                    .filter(|helper| helper.is_loaded)
                    .map(|helper| helper.subagent_id.as_str().to_owned()),
            )
            .collect();
        let claim = service.begin_thread_claim();
        let payer = call.hold()?;
        let mut reservation = Reservation::new(
            &record,
            &connection,
            &self.dependencies.hook_tools,
            registration::Opening::Adopt(&registered),
        )?;
        let adoption = service.begin_request_adoption(&registered);
        let accepted = match self
            .request_adoption(
                &mut record,
                &service,
                &connection,
                is_loaded,
                is_moved,
                prior_table.as_ref(),
            )
            .await
        {
            Ok(adopted) => adopted,
            Err(error) => {
                drop(adoption);
                reservation.refused();
                return Err(error);
            }
        };
        record.has_daemon_hook_rows = accepted.hooks.has_daemon;
        let newest = read_codex_resumed_newest_turn(&accepted.reply);
        // Loaded helpers still use the addresses they inherited from their lead.
        if is_moved && helpers.iter().any(|helper| helper.is_loaded) {
            record.is_config_fork_owed = true;
        }
        if record.is_config_fork_owed && is_moved {
            record.needs_hook_fork = true;
            tracing::warn!(
                session_id = %session_id,
                thread_id = %thread_id,
                "Codex needs a fork at idle to use the new tool and hook addresses"
            );
        }
        let adopted = async {
            let mut resumed =
                read_resumed_thread(&record.service, &record, &connection, accepted, false).await?;
            record.thread_settings.applied_effort = resumed.reasoning_effort.take();
            record.realtime_model = resumed.realtime_model.take();
            read_helper_newest_turns(
                &connection,
                &record,
                &self.dependencies.services,
                &mut helpers,
                &mut reservation,
            )
            .await?;
            let runs = answer_live_runs(&params.live_runs, &resumed, &helpers);
            let will_continue = params.held_run_continue.is_some()
                || (service.kind().is_daemons_own()
                    && params.live_runs.iter().any(|run| {
                        find_cut_turns(run, &params.live_runs, &resumed.listed_turns).is_some()
                    }));
            let needs_fork = resumed.needs_fork(will_continue, record.is_config_fork_owed);
            if needs_fork && matches!(opening, ToolServerOpening::Adopt(_)) {
                self.reopen_tool_servers(&mut record, &service).await?;
            }
            let continuation = ContinuationSettings {
                reservation: needs_fork.then_some(&mut reservation),
                settings: &record.thread_settings,
                services: &self.dependencies.services,
            };
            let (result, fork) = prepare_adoption(
                &record,
                record.daemon_tool_servers.as_ref(),
                call,
                &resumed,
                &params.binding_id,
                runs,
                continuation,
            )
            .await?;
            accept_adoption(
                call,
                record.daemon_tool_servers.as_mut(),
                fork.as_ref(),
                record.needs_hook_fork,
            )?;
            Ok::<_, CodexError>((resumed, result, fork))
        }
        .await;
        let (mut resumed, mut result, fork) = match adopted {
            Ok(adopted) => adopted,
            Err(error) => {
                drop(adoption);
                reservation.rollback().await;
                return Err(error);
            }
        };
        if let Some(proxy) = record.mcp_proxy() {
            proxy.report_bindings();
        }
        let wait = newest.as_ref().and_then(read_codex_open_wait);
        if is_loaded && resumed.status == Some(CodexThreadStatus::Active) {
            let is_held = params
                .live_runs
                .iter()
                .any(|run| run.is_lead() && run.is_held(&params.live_runs));
            adoption.resumed(&thread_id, newest.as_ref(), is_held || wait.is_some());
        }
        for helper in helpers.iter().filter(|helper| helper.is_loaded) {
            adoption.resumed(
                helper.subagent_id.as_str(),
                helper.newest_turn.as_ref(),
                helper.is_held || helper.open_wait.is_some(),
            );
        }
        drop(adoption);
        let gone: Vec<_> = helpers
            .iter()
            .filter(|helper| helper.is_loaded && helper.answer() == ProviderTurnAnswer::Gone)
            .map(|helper| helper.subagent_id.as_str().to_owned())
            .collect();
        reservation.release_gone(&gone).await;
        // Recover an ongoing wait for helpers that began before the restart.
        if is_loaded
            && let Some(newest) = newest
            && let Some(item_id) = wait
        {
            let waits = &mut record.delivery.helper_waits;
            waits.open(&record.thread_id, &item_id, &newest.id);
        }
        record.turn_boundaries = resumed
            .listed_turns
            .iter()
            .map(|listed| listed.id.clone())
            .collect();
        record.daybreak = resumed.daybreak;
        record.declared_output_speed = resumed.declared_output_speed.take();
        record.thread_paths = std::mem::take(&mut resumed.thread_paths);
        record.note_resumed_profile(resumed.profile_fallback.take(), record.is_config_fork_owed);
        if let Some(fork) = fork {
            fork.install(&mut record, &connection).await;
        }
        let binding = CodexRunBinding {
            session_id,
            binding_id: params.binding_id.clone(),
            agent_id: params.agent_id,
            step_bound: composed.step_bound,
        };
        reservation.stage_deliveries(&self.dependencies.run_routes, &binding, &record);
        // After every step that can fail, so a failed adoption never leaves a continuation running.
        let held_run_continue = params.held_run_continue.as_ref();
        let mut continued = self
            .continue_cut_runs(
                &mut record,
                &connection,
                &params.live_runs,
                &resumed,
                &binding,
                held_run_continue,
            )
            .await;
        let answer_steer = self
            .continue_held_lead(
                &mut record,
                &connection,
                &params.live_runs,
                resumed.status,
                &resumed.listed_turns,
                &binding,
                held_run_continue,
                &mut continued,
            )
            .await;
        continued.answer(&mut result, held_run_continue);
        self.bind_listed_turns(
            &mut record,
            &params.live_runs,
            &resumed.listed_turns,
            &binding,
            &continued.runs,
            &result,
        );
        let mut restored = Vec::new();
        for helper in helpers {
            if let Some(helper) =
                restore_helper(&mut record, helper, &binding, &self.dependencies.run_routes)
            {
                restored.push(helper);
            }
        }
        let mut established = CodexEstablishedSession {
            enrollment,
            reservation,
            record,
            receiver,
            claim,
            context_start: CodexContextStart::Kept(read_codex_kept_context(
                &params.runtime_metadata,
            )),
            listed_turns: resumed.listed_turns,
            helpers: restored,
            answer_steer,
        };
        // Keep the same lease from registration through the provisional binding write.
        if let Some(admission) = &params.admission {
            established.hold_for_publication(admission, payer);
        }
        Ok((result, established))
    }

    // Loaded threads can disappear between the listing and resume, so always send settings.
    // Retry after a closing or draining writer lets go, replacing adopted servers on a cold load.
    async fn request_adoption(
        &self,
        record: &mut CodexSessionRecord,
        service: &Arc<CodexService>,
        connection: &CodexAppServerConnection,
        mut is_loaded: bool,
        is_moved: bool,
        prior: Option<&recovery::DaemonTable>,
    ) -> Result<ResumeReply, CodexError> {
        let deadline = Instant::now() + CODEX_UNLOAD_TIMEOUT;
        let mut writers_let_go = None;
        loop {
            let kind = if is_loaded {
                ResumeKind::LoadedAdoption { was_held: false }
            } else {
                ResumeKind::Cold
            };
            let reply = Self::request_resume_with_settings(
                &self.dependencies.services,
                record,
                &record.thread_settings,
                service,
                connection,
                record.daemon_tool_servers.as_ref(),
                kind,
            )
            .await;
            let error = match reply {
                Ok(mut reply) if is_loaded => {
                    let verified = reply
                        .hooks
                        .check_loaded(connection, &record.thread_id, &reply.reply)
                        .await;
                    if is_moved {
                        // The old address cannot be used, even if its declarations still match.
                        // Keep observing active work and require a checked fork before reuse.
                        if !matches!(verified, Ok(true)) {
                            tracing::warn!("Codex did not confirm the moved conversation's hooks");
                        }
                        reply.hooks.has_daemon = false;
                        record.is_config_fork_owed = true;
                        return Ok(reply);
                    }
                    let Err(error) = verified else {
                        let proven = prior
                            .zip(record.daemon_tool_servers.as_ref())
                            .is_some_and(|(table, servers)| table.matches(servers));
                        record.needs_hook_fork =
                            !proven || reply.fallback.is_some() || matches!(verified, Ok(false));
                        record.is_config_fork_owed = record.needs_hook_fork;
                        return Ok(reply);
                    };
                    // Keep this queue through unload so the retry cannot steal a newer one.
                    unsubscribe_codex_thread(connection, &record.thread_id).await;
                    error
                }
                Err(error) if error.is_closing_refusal() => error,
                Err(error) if error.is_active_writer_refusal() => match &writers_let_go {
                    None => {
                        writers_let_go = Some(
                            let_go_on_kept_services(service, &record.thread_id, deadline).await,
                        );
                        continue;
                    }
                    Some(writers) => return Err(still_written(error, writers)),
                },
                Ok(reply) => {
                    record.is_config_fork_owed = false;
                    return Ok(reply);
                }
                Err(error) => return Err(error),
            };
            if Instant::now() >= deadline
                || !service.await_unloaded(&record.thread_id, deadline).await
            {
                return Err(error);
            }
            // A moved conversation's entries were opened fresh, never adopted.
            if is_loaded && !is_moved && record.daemon_tool_servers.is_some() {
                self.reopen_tool_servers(record, service).await?;
                crate::hooks::agents::prepare(
                    &mut record.thread_settings,
                    service,
                    record.session_id,
                    &record.provider_account_id,
                    record.daemon_tool_servers.as_ref(),
                )
                .await?;
                if let Some(hooks) = &record.thread_settings.agent_hooks {
                    hooks.bind_lead(&record.thread_id);
                }
            }
            is_loaded = false;
        }
    }

    // Bind every listed lead turn except those a continuation already ended. A paused lead
    // keeps its binding without a turn, so the person's continue still reaches it.
    fn bind_listed_turns(
        &self,
        record: &mut CodexSessionRecord,
        live_runs: &[LiveRunResume],
        listed_turns: &[CodexListedTurn],
        binding: &CodexRunBinding,
        continued: &[ResumedRunAnswer],
        result: &DriverResumeResult,
    ) {
        let DriverResumeResult::Resumed { runs: answers, .. } = result else {
            return;
        };
        let run_routes = &self.dependencies.run_routes;
        let is_continued = |run: &LiveRunResume| {
            continued
                .iter()
                .any(|taken| taken.run_id == run.run_id && taken.turn != ProviderTurnAnswer::Gone)
        };
        for run in live_runs
            .iter()
            .filter(|run| run.is_lead() && !is_continued(run))
        {
            let Some(answer) = answers.iter().find(|answer| answer.run_id == run.run_id) else {
                continue;
            };
            let is_bound = match answer.turn {
                ProviderTurnAnswer::StillRunning | ProviderTurnAnswer::EndedByProvider => {
                    bind_open_turns(record, run_routes, run, listed_turns)
                }
                ProviderTurnAnswer::Waiting => {
                    record.held_lead_run_id = Some(run.run_id);
                    true
                }
                ProviderTurnAnswer::Gone => {
                    !run.is_stopping
                        && matches!(run.run_state, RunState::Pausing | RunState::Paused)
                }
            };
            if is_bound {
                for (turn_id, turn_run_id) in &record.active_turns {
                    if *turn_run_id == run.run_id {
                        run_routes.bind_turn(record, turn_id, run.run_id);
                    }
                }
                run_routes.bind_run(run.run_id, record.session_id);
                run_routes.bind_run_delivery(run.run_id, binding.clone());
            }
        }
    }
}

/// Joins a person's terminal conversation without changing any of its settings.
/// Fails if the resume fails or Codex answers with a different conversation.
pub(crate) async fn request_bare_thread_resume(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    items_view: TurnItemsView,
) -> Result<Box<RawValue>, CodexError> {
    let mut bare = compose_codex_bare_thread_resume_params(thread_id.to_owned());
    bare.initial_turns_page = Some(compose_codex_newest_turn_page(items_view));
    request_thread_resume(connection, thread_id, &bare, &[]).await
}

/// What Codex holds of each run's turns after a resume, `turns_by_run` naming each run's turns by
/// Codex's ids: a run with a turn listed as running reads `StillRunning`, one whose turns are
/// listed only as over `EndedByProvider`, and one with no listed turn, or on a conversation Codex
/// runs no turn of, `Gone`.
pub(super) fn answer_codex_resumed_turns<'turns>(
    status: Option<CodexThreadStatus>,
    listed_turns: &[CodexListedTurn],
    turns_by_run: impl IntoIterator<Item = (RunId, Vec<&'turns str>)>,
) -> Vec<ResumedRunAnswer> {
    turns_by_run
        .into_iter()
        .map(|(run_id, turn_ids)| ResumedRunAnswer {
            run_id,
            turn: answer_turns(status, listed_turns, &turn_ids),
        })
        .collect()
}

impl AdoptedHelper {
    // What Codex holds of the helper's turn, read from its newest turn: one over ended, one running
    // on a loaded conversation still runs, and one running on an unloaded conversation is gone,
    // since Codex unloads only an idle helper, so its turn died with a service; with no turn read,
    // the helper is gone.
    fn answer(&self) -> ProviderTurnAnswer {
        match &self.newest_turn {
            Some(newest) if !is_codex_turn_in_progress(&newest.turn) => {
                ProviderTurnAnswer::EndedByProvider
            }
            Some(_) if self.is_loaded => ProviderTurnAnswer::StillRunning,
            Some(_) | None => ProviderTurnAnswer::Gone,
        }
    }
}

// What Codex holds of one run's turns `turn_ids`, as `answer_codex_resumed_turns` reads it.
fn answer_turns(
    status: Option<CodexThreadStatus>,
    listed_turns: &[CodexListedTurn],
    turn_ids: &[&str],
) -> ProviderTurnAnswer {
    match status {
        Some(CodexThreadStatus::Active | CodexThreadStatus::Idle) => {}
        Some(CodexThreadStatus::NotLoaded | CodexThreadStatus::SystemError) | None => {
            return ProviderTurnAnswer::Gone;
        }
    }
    let mut listed = listed_turns
        .iter()
        .filter(|listed| turn_ids.contains(&listed.id.as_str()))
        .peekable();
    if listed.peek().is_none() {
        return ProviderTurnAnswer::Gone;
    }
    if listed.any(|listed| is_codex_turn_in_progress(&listed.turn)) {
        ProviderTurnAnswer::StillRunning
    } else {
        ProviderTurnAnswer::EndedByProvider
    }
}

// Bind listed lead turns and restore the hold before their tools can reach the new route.
fn bind_open_turns(
    record: &mut CodexSessionRecord,
    routes: &CodexRunRoutes,
    run: &LiveRunResume,
    listed_turns: &[CodexListedTurn],
) -> bool {
    let mut is_bound = false;
    for turn in &run.open_turns {
        let Some(turn_id) = turn.provider_turn_id.as_ref().map(ProviderTurnId::as_str) else {
            continue;
        };
        let Some(listed) = listed_turns.iter().find(|listed| listed.id == turn_id) else {
            continue;
        };
        record.add_active_turn(turn_id.to_owned(), run.run_id);
        record.delivery.started_turn_by_turn_id.insert(
            turn_id.to_owned(),
            StartedTurn {
                turn_number: turn.turn_number,
                event_id: turn.started_event_id.clone(),
            },
        );
        if matches!(run.run_state, RunState::Pausing | RunState::Paused)
            && !run.is_stopping
            && is_codex_turn_in_progress(&listed.turn)
        {
            // Only this original, still-running turn could have lost a confirmed hook.
            let lost = run.run_state == RunState::Paused;
            arm_lead_pause(record, routes, turn_id, run.run_id, lost);
        }
        is_bound = true;
    }
    is_bound
}

// The live helper runs of `live_runs` whose parent run the log names, so a child run can be bound
// to each, each marked loaded where `loaded` holds its conversation.
fn find_live_helpers(live_runs: &[LiveRunResume], loaded: &[String]) -> Vec<AdoptedHelper> {
    live_runs
        .iter()
        .filter(|run| run.independent_owner.is_none())
        .filter_map(|run| {
            let subagent_id = run.subagent_id.clone()?;
            let parent_run_id = run.parent_run_id?;
            let parent_thread_id = live_runs
                .iter()
                .find(|parent| parent.run_id == parent_run_id)
                .and_then(|parent| parent.subagent_id.as_ref())
                .map(|parent| parent.as_str().to_owned());
            Some(AdoptedHelper {
                role: run.role.clone(),
                turn: run.open_turns.last().cloned(),
                is_loaded: loaded.iter().any(|held| held == subagent_id.as_str()),
                is_held: run.is_held(live_runs),
                has_lost_hook: matches!(run.run_state, RunState::Paused | RunState::Pausing),
                subagent_id,
                run_id: run.run_id,
                parent_run_id,
                parent_thread_id,
                multi_agent_version: CodexMultiAgentVersion::V1,
                newest_turn: None,
                open_wait: None,
                settings: crate::delivery::children::CodexHelperSettings::default(),
            })
        })
        .collect()
}

// Reopen loaded helpers. Only the original turn may be interrupted during recovery.
async fn read_helper_newest_turns(
    connection: &CodexAppServerConnection,
    record: &CodexSessionRecord,
    services: &CodexServiceRegistry,
    helpers: &mut [AdoptedHelper],
    reservation: &mut Reservation,
) -> Result<(), CodexError> {
    let session_id = record.session_id;
    for helper in helpers {
        let thread_id = helper.subagent_id.as_str();
        // The reservation admits one owner for each loaded thread. An uncapped
        // helper can have no saved turn id. Honor any id that was recorded.
        let expected = helper
            .turn
            .as_ref()
            .and_then(|turn| turn.provider_turn_id.as_ref());
        let original = |id: &str| expected.is_none_or(|turn| turn.as_str() == id);
        if helper.has_lost_hook {
            if helper.is_loaded {
                interrupt_codex_running_turn(connection, thread_id, original).await?;
            }
            continue;
        }
        let read = if helper.is_loaded {
            reservation.subscribing(thread_id);
            record
                .reopen_thread(
                    services,
                    connection,
                    thread_id,
                    TurnItemsView::Full,
                    ReopenTarget::Registered(helper.role.as_deref()),
                )
                .await
                .map(|reply| CodexReopenedHelper::of_reply(&reply))
        } else {
            CodexReopenedHelper::read_unloaded(connection, thread_id).await
        };
        match read {
            Ok(reopened) => {
                helper.role = reopened.effective_role(helper.role.as_deref());
                let newest_turn = reopened.newest_turn.filter(|turn| original(&turn.id));
                helper.open_wait = newest_turn.as_ref().and_then(read_codex_open_wait);
                helper.newest_turn = newest_turn;
                helper.multi_agent_version = reopened.multi_agent_version;
                helper.settings = reopened.settings;
            }
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    run_id = %helper.run_id,
                    thread_id = %thread_id,
                    error = &error as &(dyn Error + 'static),
                    "codex refused the read of an adopted helper's newest turn"
                );
                if helper.is_loaded
                    && let Err(error) =
                        interrupt_codex_running_turn(connection, thread_id, original).await
                {
                    tracing::warn!(
                        session_id = %session_id,
                        run_id = %helper.run_id,
                        thread_id = %thread_id,
                        error = &error as &(dyn Error + 'static),
                        "codex refused the interrupt of an unread adopted helper"
                    );
                }
            }
        }
    }
    Ok(())
}

// Preserve waits and cuts before binding the turns Codex lists as live. A paused lead
// whose turn was cut waits for Continue, and a stopped run settles through its stop.
fn answer_live_runs(
    live_runs: &[LiveRunResume],
    resumed: &CodexResumedThread,
    helpers: &[AdoptedHelper],
) -> Vec<ResumedRunAnswer> {
    let is_conversation_read = matches!(
        resumed.status,
        Some(CodexThreadStatus::Active | CodexThreadStatus::Idle)
    );
    live_runs
        .iter()
        .map(|run| {
            let turn = if run.independent_owner.is_some() {
                ProviderTurnAnswer::Gone
            } else if !run.is_lead() {
                if run.is_held(live_runs) {
                    ProviderTurnAnswer::Waiting
                } else {
                    helpers
                        .iter()
                        .find(|helper| helper.run_id == run.run_id)
                        .map_or(ProviderTurnAnswer::Gone, AdoptedHelper::answer)
                }
            } else {
                let is_cut =
                    is_conversation_read && read_cut_turns(run, &resumed.listed_turns).is_some();
                if is_cut && run.is_held(live_runs) {
                    ProviderTurnAnswer::Waiting
                } else if is_cut
                    && matches!(run.run_state, RunState::Pausing | RunState::Paused)
                    && !run.is_stopping
                {
                    ProviderTurnAnswer::Gone
                } else {
                    let turn_ids: Vec<&str> = run
                        .open_turns
                        .iter()
                        .filter_map(|turn| {
                            turn.provider_turn_id.as_ref().map(ProviderTurnId::as_str)
                        })
                        .collect();
                    answer_turns(resumed.status, &resumed.listed_turns, &turn_ids)
                }
            };
            ResumedRunAnswer {
                run_id: run.run_id,
                turn,
            }
        })
        .collect()
}

// Restore the child run and route its asks, rows and interrupts to the helper. A turn that
// ended while waiting on the person is recorded as held so the answer can continue its run.
// A live turn continues on that run. Gone helpers have already been released.
fn restore_helper(
    record: &mut CodexSessionRecord,
    helper: AdoptedHelper,
    binding: &CodexRunBinding,
    run_routes: &CodexRunRoutes,
) -> Option<CodexRestoredHelper> {
    let thread_id = helper.subagent_id.as_str().to_owned();
    let is_gone = helper.answer() == ProviderTurnAnswer::Gone;
    let newest_turn = helper.newest_turn.filter(|_| !is_gone)?;
    let child = CodexChildRun {
        admission: Some(HelperAdmission::new(helper.run_id)),
        hook_turn_id: Some(newest_turn.id.clone()),
        bound: Some(CodexBoundChildRun {
            turn_number: helper.turn.map(|turn| turn.turn_number),
            child_run_id: helper.run_id,
            parent_run_id: helper.parent_run_id,
            start_row_event_id: None,
        }),
        ..record.restored_helper(
            binding.binding_id.clone(),
            helper.subagent_id,
            helper.role,
            helper
                .parent_thread_id
                .unwrap_or_else(|| record.thread_id.clone()),
            helper.multi_agent_version,
        )
    };
    bind_codex_helper_run(record, run_routes, thread_id.clone(), child);
    // A wait on its own helpers its running turn holds; no helper is remembered moved yet.
    if helper.is_loaded
        && let Some(item_id) = helper.open_wait
    {
        let waits = &mut record.delivery.helper_waits;
        waits.open(&thread_id, &item_id, &newest_turn.id);
    }
    if helper.is_held && !is_codex_turn_in_progress(&newest_turn.turn) {
        record
            .held_continuation_turn_ids
            .insert(newest_turn.id.clone());
    }
    Some(CodexRestoredHelper {
        thread_id,
        newest_turn,
        prior_emitted: UsageAxisCounts::default(),
        settings: helper.settings,
    })
}
