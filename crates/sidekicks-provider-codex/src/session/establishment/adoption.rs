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
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, LiveRunResume, ProviderTurnAnswer, ResumeSessionParams, ResumedRunAnswer,
};
use sidekicks_provider::run::turn_end::StartedTurn;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use tokio::time::Instant;

use super::ResumeReply;
use super::continuation::{answer_continued_runs, find_cut_turns, read_cut_turns};
use super::helpers::{CodexReopenedHelper, bind_codex_helper_run, order_parents_first};
use super::resumed_thread::{
    CodexResumedThread, ContinuationSettings, prepare_adoption, read_resumed_thread,
    request_thread_resume,
};
use super::{
    CodexEstablishedSession, CodexHandleResume, CodexSessionEstablishment, compose_failed_resume,
};
use crate::app_server_protocol::TurnItemsView;
use crate::delivery::memory::{CodexBoundChildRun, CodexChildRun};
use crate::exec_relay::session_environments::{SessionEnvironment, add_codex_session_environment};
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
use crate::session::inbound::codex_session_inbound;
use crate::session::owed_turn_ends::is_codex_turn_in_progress;
use crate::session::slots::let_go_codex_thread;
use crate::session::state::{CodexEstablishedConversation, CodexSessionRecord};
use crate::thread::settings::{
    compose_codex_bare_thread_resume_params, tool_servers::CodexDaemonToolServers,
};
use crate::thread::view::{CodexThreadPaths, CodexThreadStatus};
use crate::transport::connection::CodexAppServerConnection;

/// A helper an adopted conversation holds again: its conversation, its newest turn, and what was
/// already metered on it, which its usage is based on.
pub(crate) struct CodexRestoredHelper {
    /// The helper's conversation, whose id is the helper's own.
    pub(crate) thread_id: String,
    /// Its newest turn as Codex read it at the adoption; one listed over is ended as the session
    /// opens, since Codex sent its end while the daemon was away, as the daemon's where it is held.
    pub(crate) newest_turn: CodexListedTurn,
    /// The spend already metered on it; zero until the caller reads it.
    pub(crate) prior_emitted: UsageAxisCounts,
    /// The model its reopen named, `None` for one only listed or a reply naming none.
    pub(crate) model: Option<String>,
}

/// A live helper run, with the run it was started beneath, whether the service holds its
/// conversation loaded, whether it is held on the person, and its newest turn and model once read.
struct AdoptedHelper {
    role: Option<String>,
    turn_number: Option<sidekicks_contracts::wire::integer::SafeInt<1>>,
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
    model: Option<String>,
}

impl CodexSessionEstablishment {
    /// Resumes by handle with the session's settings, waiting out a close or a draining service.
    /// Failure releases the new binding and leaves any existing conversation alone.
    pub(crate) async fn resume_by_handle(&self, params: &ResumeSessionParams) -> CodexHandleResume {
        let mut service = None;
        match Box::pin(self.adopt_conversation(params, &mut service)).await {
            Ok((result, established)) => CodexHandleResume {
                result,
                established: Some(Box::new(established)),
            },
            Err(error) => {
                if let Some(agent) = self.dependencies.agent.as_deref()
                    && let Some(relay) = service.as_ref().and_then(|service| service.exec_relay())
                {
                    relay.retire_session_environment(SessionEnvironment::conversation(
                        params.session_id,
                        Some(agent),
                    ));
                }
                CodexHandleResume {
                    result: compose_failed_resume(service.as_deref(), &error).await,
                    established: None,
                }
            }
        }
    }

    async fn adopt_conversation(
        &self,
        params: &ResumeSessionParams,
        started: &mut Option<Arc<CodexService>>,
    ) -> Result<(DriverResumeResult, CodexEstablishedSession), CodexError> {
        let mut composed = self
            .compose_thread_settings(compose_resume_settings_request(params))
            .await?;
        let execution_posture = require_execution_posture(params.execution_posture.as_ref())?;
        let home = CodexConversationHome::read(&params.runtime_metadata);
        let service = Arc::clone(
            started.insert(
                self.start_service(&params.provider_account_id, home, composed.guest)
                    .await?,
            ),
        );
        composed.thread_settings.skill_pack = service.load_skill_pack(params.session_id).await?;
        let connection = service.connection()?;
        let loaded = read_codex_loaded_threads(&connection).await?;
        let session_id = params.session_id;
        let thread_id = params.resume_handle.clone();
        let is_loaded = loaded.contains(&thread_id);
        let is_moved = service.dependencies().guest.is_some()
            || self
                .dependencies
                .tool_server_route
                .port()
                .is_some_and(|route| route.has_moved_for(session_id));
        let callback_tools = crate::agent_list::CodexCallbackTools::new(
            params.callback_tools.as_deref(),
            &params.agent_pack,
            params.agent_settings.as_ref(),
            params.on_mcp_server_status.clone(),
        );
        // A loaded conversation takes no new table, so it keeps calling at the address and with
        // the secret a start of the daemon gave it, which the adopted entries answer. Once the
        // servers moved off an earlier start's address, a session this start opened no entry of is
        // not adopted, so a secret sent to that old address opens nothing.
        let daemon_tool_servers = if is_loaded && !is_moved {
            CodexDaemonToolServers::adopt(
                &self.dependencies.tool_server_route,
                &self.dependencies.callback_tool_host,
                &self.dependencies.hook_tools,
                &service,
                session_id,
                callback_tools,
            )?
        } else {
            self.open_tool_servers(&service, session_id, callback_tools)
                .await?
        };
        crate::hooks::agents::prepare(
            &mut composed.thread_settings,
            &service,
            session_id,
            &params.provider_account_id,
            daemon_tool_servers.as_ref(),
        )
        .await?;
        let (inbound, receiver) = codex_session_inbound(session_id);
        let mut record = CodexSessionRecord::new(CodexEstablishedConversation {
            session_id,
            lead_agent_id: params.agent_id,
            service: Arc::clone(&service),
            inbound,
            thread_id: thread_id.clone(),
            binding_id: Some(params.binding_id.clone()),
            provider_account_id: params.provider_account_id.clone(),
            turn_boundaries: Vec::new(),
            thread_settings: composed.thread_settings,
            execution_posture,
            session_mode: params.mode,
            output_speed_request: params
                .output_speed
                .as_ref()
                .map(|level| level.as_str().to_owned()),
            declared_output_speed: None,
            reasoning_effort: None,
            // Read from the resume's reply once it answers.
            thread_paths: CodexThreadPaths::default(),
            // The resume's own sink, bound to the binding it runs under.
            on_mcp_server_status: params.on_mcp_server_status.clone(),
            daemon_tool_servers,
        });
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
        // Attached and registered before the resume, since Codex sends a loaded conversation's
        // waiting asks again right after its reply, and one no session's conversation names is
        // refused.
        let adoption = service.begin_request_adoption(&registered);
        self.attach_conversation(&record);
        for registering in registered.iter().skip(1) {
            service.register_thread(registering.clone(), session_id);
        }
        let accepted = match self
            .request_adoption(&mut record, &service, &connection, is_loaded, is_moved)
            .await
        {
            Ok(adopted) => adopted,
            Err(error) => {
                release_registered(&service, &record, &registered);
                return Err(error);
            }
        };
        record.has_daemon_hook_rows = accepted.hooks.has_daemon;
        let newest = read_codex_resumed_newest_turn(&accepted.reply);
        if let Some(proxy) = record.mcp_proxy() {
            proxy.report_bindings();
        }
        // A helper copied its lead's servers when it was spawned, so a loaded one still calls the
        // address they moved off until the fork lets it go.
        if is_moved && helpers.iter().any(|helper| helper.is_loaded) {
            record.is_config_fork_owed = true;
        }
        if record.is_config_fork_owed && is_moved {
            record.needs_hook_fork = true;
            tracing::warn!(
                session_id = %session_id,
                thread_id = %thread_id,
                "the daemon's tool servers moved while codex held this conversation or its helpers \
                 loaded, so their calls to them and their hook rows reach nothing until the \
                 conversation moves onto them at its next idle point"
            );
        }
        let adopted = async {
            let resumed = read_resumed_thread(&record, &connection, accepted, false).await?;
            read_helper_newest_turns(
                &connection,
                &record,
                &self.dependencies.services,
                &mut helpers,
            )
            .await?;
            let runs = answer_live_runs(&params.live_runs, &resumed, &helpers);
            let will_continue = params.held_run_continue.is_some()
                || (service.kind().is_daemons_own()
                    && params.live_runs.iter().any(|run| {
                        find_cut_turns(run, &params.live_runs, &resumed.listed_turns).is_some()
                    }));
            let continuation =
                (record.is_config_fork_owed && will_continue).then_some(ContinuationSettings {
                    settings: &record.thread_settings,
                    services: &self.dependencies.services,
                    tool_servers: record.daemon_tool_servers.as_ref(),
                });
            let (result, fork) = prepare_adoption(
                &record,
                &service,
                &resumed,
                &params.binding_id,
                runs,
                continuation,
            )
            .await?;
            Ok::<_, CodexError>((resumed, result, fork))
        }
        .await;
        let (mut resumed, mut result, fork) = match adopted {
            Ok(adopted) => adopted,
            Err(error) => {
                release_registered(&service, &record, &registered);
                let_go_codex_thread(&service, &thread_id).await;
                return Err(error);
            }
        };
        let wait = newest.as_ref().and_then(read_codex_open_wait);
        if is_loaded && resumed.status == Some(CodexThreadStatus::Active) {
            let is_held = params
                .live_runs
                .iter()
                .any(|run| run.subagent_id.is_none() && run.is_held(&params.live_runs));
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
        // A wait on its helpers its running turn holds, which began before the daemon's restart;
        // no helper is remembered moved yet, so it ends no move.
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
        record.daybreak_enabled = resumed.daybreak_enabled;
        record.declared_output_speed = resumed.declared_output_speed.take();
        record.reasoning_effort = resumed.reasoning_effort.take();
        record.thread_paths = std::mem::take(&mut resumed.thread_paths);
        record.note_resumed_profile(resumed.profile_fallback.take(), record.is_config_fork_owed);
        if let Some(fork) = fork {
            fork.install(&mut record).await;
        }
        let binding = CodexRunBinding {
            session_id,
            binding_id: params.binding_id.clone(),
            agent_id: params.agent_id,
            step_bound: composed.step_bound,
        };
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
        answer_continued_runs(&mut result, &continued);
        self.bind_listed_turns(
            &mut record,
            &params.live_runs,
            &resumed.listed_turns,
            &binding,
            &continued,
            &result,
        );
        let mut restored = Vec::new();
        for helper in helpers {
            if let Some(helper) = restore_helper(
                &mut record,
                helper,
                &binding,
                &self.dependencies.run_routes,
                &service,
            ) {
                restored.push(helper);
            }
        }
        let established = CodexEstablishedSession {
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
    ) -> Result<ResumeReply, CodexError> {
        add_codex_session_environment(
            service,
            connection,
            SessionEnvironment::conversation(
                record.session_id,
                record.thread_settings.agent.as_deref(),
            ),
        )
        .await?;
        let deadline = Instant::now() + CODEX_UNLOAD_TIMEOUT;
        let mut writers_let_go = None;
        loop {
            let kind = if is_loaded {
                super::ResumeKind::LoadedAdoption
            } else {
                super::ResumeKind::Cold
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
            let (error, is_let_go) = match reply {
                Ok(mut reply) if is_loaded => {
                    let verified = reply
                        .hooks
                        .confirm(connection, &record.thread_id, &reply.reply)
                        .await;
                    if is_moved {
                        // The old address cannot be used, even if its declarations still match.
                        // Keep observing active work and require a checked fork before reuse.
                        if verified.is_err() {
                            tracing::warn!("Codex did not confirm the moved conversation's hooks");
                        }
                        reply.hooks.has_daemon = false;
                        record.is_config_fork_owed = true;
                        return Ok(reply);
                    }
                    let Err(error) = verified else {
                        record.is_config_fork_owed = reply.fallback.is_some();
                        return Ok(reply);
                    };
                    let_go_codex_thread(service, &record.thread_id).await;
                    (error, true)
                }
                Err(error) if error.is_closing_refusal() => (error, false),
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
                    record.is_config_fork_owed = is_loaded && reply.fallback.is_some();
                    return Ok(reply);
                }
                Err(error) => return Err(error),
            };
            if Instant::now() >= deadline
                || !service.await_unloaded(&record.thread_id, deadline).await
            {
                return Err(error);
            }
            if is_let_go {
                // The let-go dropped the registration the adoption made before its resume.
                self.attach_conversation(record);
            }
            // A moved conversation's entries were opened fresh, never adopted.
            if is_loaded && !is_moved {
                self.reopen_tool_servers(record, service).await?;
            }
            is_loaded = false;
        }
    }

    // Replaces the record's adopted entries with ones opened for its conversation loaded anew, so
    // the addresses an earlier start of the daemon gave the session are answered no longer.
    async fn reopen_tool_servers(
        &self,
        record: &mut CodexSessionRecord,
        service: &Arc<CodexService>,
    ) -> Result<(), CodexError> {
        let Some(adopted) = record.daemon_tool_servers.take() else {
            return Ok(());
        };
        let callback_tools = adopted.callback_tools.clone();
        adopted.rollback();
        record.daemon_tool_servers = self
            .open_tool_servers(service, record.session_id, callback_tools)
            .await?;
        Ok(())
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
                .any(|continued| continued.run_id == run.run_id)
        };
        for run in live_runs
            .iter()
            .filter(|run| run.subagent_id.is_none() && !is_continued(run))
        {
            let Some(answer) = answers.iter().find(|answer| answer.run_id == run.run_id) else {
                continue;
            };
            let is_bound = match answer.turn {
                ProviderTurnAnswer::StillRunning | ProviderTurnAnswer::EndedByProvider => {
                    bind_open_turns(record, run, listed_turns)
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
    request_thread_resume(connection, thread_id, &bare).await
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

// Binds each open turn of lead `run` that `listed_turns` names to the run, numbered and started
// as its log recorded it, and marks a pausing run's turn listed running to pause at its next step
// end. Answers whether any turn is bound.
fn bind_open_turns(
    record: &mut CodexSessionRecord,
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
        if run.run_state == RunState::Pausing && is_codex_turn_in_progress(&listed.turn) {
            record
                .pause_run_id_by_turn_id
                .insert(turn_id.to_owned(), run.run_id);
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
        .filter_map(|run| {
            let subagent_id = run.subagent_id.clone()?;
            let parent_run_id = run.parent_run_id?;
            let parent_thread_id = live_runs
                .iter()
                .find(|parent| parent.run_id == parent_run_id)
                .and_then(|parent| parent.subagent_id.as_ref())
                .map(|parent| parent.as_str().to_owned());
            Some(AdoptedHelper {
                role: None,
                turn_number: run.open_turns.last().map(|turn| turn.turn_number),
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
                model: run.model_id.as_ref().map(|model| model.as_str().to_owned()),
            })
        })
        .collect()
}

// Reads each of `helpers`' newest turns on `connection`, in their order: a loaded one reopened,
// so its frames reach the daemon's connection, with the model its reply names, an unloaded one
// listed, which loads nothing. A read Codex refuses is logged and leaves the helper with no turn,
// which reads `Gone`; a loaded one's running turn is then interrupted, so it does not run on with
// no run to answer for it.
async fn read_helper_newest_turns(
    connection: &CodexAppServerConnection,
    record: &CodexSessionRecord,
    services: &CodexServiceRegistry,
    helpers: &mut [AdoptedHelper],
) -> Result<(), CodexError> {
    let session_id = record.session_id;
    for helper in helpers {
        let thread_id = helper.subagent_id.as_str();
        if helper.has_lost_hook {
            if helper.is_loaded {
                interrupt_codex_running_turn(connection, thread_id, None).await?;
            }
            continue;
        }
        let read = if helper.is_loaded {
            record
                .reopen_thread(services, connection, thread_id, TurnItemsView::Full, false)
                .await
                .map(|reply| CodexReopenedHelper::of_reply(&reply))
        } else {
            CodexReopenedHelper::read_unloaded(connection, thread_id).await
        };
        match read {
            Ok(CodexReopenedHelper {
                newest_turn,
                model,
                multi_agent_version,
                role,
            }) => {
                helper.role = role;
                helper.open_wait = newest_turn.as_ref().and_then(read_codex_open_wait);
                helper.newest_turn = newest_turn;
                helper.multi_agent_version = multi_agent_version;
                // The reopen's model, else the one the helper's node keeps.
                helper.model = model.or(helper.model.take());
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
                        interrupt_codex_running_turn(connection, thread_id, None).await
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

// Each live run's answer. A lead whose turns the service's end cut answers `Waiting` where it is
// held on the person, so its cut turn stays unbound until the person's answer continues it, and
// `Gone` where it is pausing with no stop pending, so the daemon ends the cut turn as the pause
// owes; any other lead answers from its open turns as Codex lists them. A helper answers
// `Waiting` where it is held on the person, else from its newest turn.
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
            let turn = if run.subagent_id.is_some() {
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
                } else if is_cut && run.run_state == RunState::Pausing && !run.is_stopping {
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

// Binds a helper Codex runs, or whose newest turn is over, to its child run, started beneath its
// parent, so its rows and asks land on that run and its end completes it, and routes the run to
// the helper's conversation, which an interrupt of the run reaches; a helper held on the person is
// bound the same, a newest turn of it that is over marked held, so that turn's end is written as
// the daemon's and the run keeps waiting, while one still running runs on as the run's own.
// Answers it restored, with its newest turn. Any other helper's turn is gone, and a loaded one's
// conversation is let go on `service`.
fn restore_helper(
    record: &mut CodexSessionRecord,
    helper: AdoptedHelper,
    binding: &CodexRunBinding,
    run_routes: &CodexRunRoutes,
    service: &CodexService,
) -> Option<CodexRestoredHelper> {
    let thread_id = helper.subagent_id.as_str().to_owned();
    let is_gone = helper.answer() == ProviderTurnAnswer::Gone;
    let Some(newest_turn) = helper.newest_turn.filter(|_| !is_gone) else {
        if helper.is_loaded {
            service.release_thread(&thread_id);
        }
        return None;
    };
    let child = CodexChildRun {
        turn_cap: record
            .thread_settings
            .helper_definition(helper.role.as_deref())
            .and_then(|agent| agent.turn_cap),
        role: helper.role,
        bound: Some(CodexBoundChildRun {
            turn_number: helper.turn_number,
            child_run_id: helper.run_id,
            parent_run_id: helper.parent_run_id,
            start_row_event_id: None,
        }),
        agent_id: binding.agent_id,
        binding_id: binding.binding_id.clone(),
        subagent_id: helper.subagent_id,
        parent_tool_call_id: None,
        parent_thread_id: helper
            .parent_thread_id
            .unwrap_or_else(|| record.thread_id.clone()),
        multi_agent_version: helper.multi_agent_version,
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
        model: helper.model,
    })
}

// Takes back what an adoption that failed set up on `service` before its resume: the session's
// queue and the conversations it registered.
fn release_registered(service: &CodexService, record: &CodexSessionRecord, registered: &[String]) {
    for thread_id in registered {
        service.release_thread(thread_id);
    }
    if record.thread_settings.agent.is_none() {
        service.detach_session(&record.session_id);
    }
}
