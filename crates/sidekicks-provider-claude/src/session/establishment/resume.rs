//! A resume of a session's conversation: brought up in a fresh process, or answered by the
//! session's live process, one a relaunch or a restart brought up, when that process
//! runs the conversation and settings the resume asks for; one on other settings is ended and
//! brought up again with the resume's own. A fresh process continues the turn of the run in
//! progress where the resume names one, on that run and turn, and where that run is a lead the
//! restart held on the person, with the person's answers as the words it continues with; where
//! every run in progress waits on the person, is pausing, or stops, no process is started and the
//! resume is deferred.

use std::sync::Arc;

use jiff::Timestamp;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::error_causes::failed_resume;
use sidekicks_provider::driver::session_control::held_run_continue::compose_continuation_text;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, LiveRunResume, OpenTurnResume, ProviderTurnAnswer, ResumeSessionParams,
    ResumedRunAnswer, answer_every_run_gone,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistrationError;
use tokio::sync::watch;

use super::errors::ClaudeEstablishmentError;
use super::{
    ClaudeResumeAnswer, ClaudeSessionEstablishment, ClaudeSessionStart, ClaudeSpawnRequest,
};
use crate::output_speed::resolve_claude_output_speed;
use crate::run::routes::{ClaudeBoundRun, ClaudeRunRoute, ClaudeRunRoutes, ClaudeTurnOpener};
use crate::run::start::claude_session_unavailable;
use crate::session::controls::claude_full_model_id;
use crate::session::conversation_file::read_resume_state;
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionSlotState, ClaudeSessionUnavailableReason,
};
use crate::session::slots::ClaudeResumeSlot;
use crate::session::state::{ClaudeUsageEstablishment, LiveClaudeSession};
use crate::session::ultracode::requested_claude_ultracode;
use crate::settings_rows::session_rows;
use crate::spawn::arguments::ClaudeConversationStart;

/// The turn a resumed process continues: the run in progress on the binding the resume answers,
/// at its newest open turn.
pub(crate) struct ClaudeContinuedTurn {
    /// The run and the binding its frames are attributed on.
    pub(crate) run: ClaudeBoundRun,
    /// The turn's number within its run.
    pub(crate) turn_number: SafeInt<1>,
    /// The id the turn's start recorded, where it recorded one.
    pub(crate) provider_turn_id: Option<ProviderTurnId>,
    /// The words the turn continues with, naming the person's answers to a lead the restart held
    /// on them; `None` keeps Claude Code's own.
    pub(crate) prompt: Option<String>,
}

/// How a resume's fresh process starts the conversation the resume names.
pub(crate) enum ClaudeResumedConversation {
    /// The conversation as kept.
    Kept,
    /// A copy just made of another conversation, which Claude Code is told is one, so it neither
    /// continues the last turn of the one it was copied from nor runs a tool call a hook deferred
    /// in it.
    Copy(watch::Receiver<bool>),
    /// A new conversation under the id the resume names, which no file holds yet.
    New(watch::Receiver<bool>),
}

impl ClaudeResumedConversation {
    // The spawn's start of the conversation `resume_handle`.
    fn start(&self, resume_handle: &str) -> ClaudeConversationStart {
        match self {
            Self::Kept | Self::Copy(_) => ClaudeConversationStart::Resume {
                resume_handle: resume_handle.to_owned(),
                is_copy: matches!(self, Self::Copy(_)),
            },
            Self::New(_) => ClaudeConversationStart::New {
                provider_session_id: resume_handle.to_owned(),
            },
        }
    }

    // How the usage of the conversation `resume_handle` is counted from: fresh for a new one.
    fn usage_establishment(&self, resume_handle: &str) -> ClaudeUsageEstablishment {
        match self {
            Self::Kept | Self::Copy(_) => ClaudeUsageEstablishment::Resume {
                prior_emitted_thread_id: resume_handle.to_owned(),
            },
            Self::New(_) => ClaudeUsageEstablishment::Fresh,
        }
    }
}

impl ClaudeSessionEstablishment {
    /// Resumes the conversation `params` names in a fresh process under the binding the caller
    /// minted into it, or answers the session's live process when it runs that conversation at the
    /// settings `params` asks for, on the binding the resume that brought it up answered, else on
    /// the minted one. A fresh process continuing the lead `params`' held continue names carries
    /// the person's answers as the words it continues with. Every failure answers the `Failed`
    /// arm, nothing left running, but a service the daemon has not registered yet, which refuses
    /// `provider.unavailable` with its words and leaves the session needing no recovery. A fresh
    /// process starts the conversation as `conversation` says.
    pub(crate) async fn resume(
        &self,
        mut params: ResumeSessionParams,
        conversation: ClaudeResumedConversation,
    ) -> Result<ClaudeResumeAnswer, DriverError> {
        let session_id = params.session_id;
        let schedules = std::mem::take(&mut params.kept_schedules);
        // One instant for the process's start and the schedules, read before the resume, so a job
        // expiring during it is kept rather than dropped where Claude Code restored it.
        let began_at = Timestamp::now();
        let answer = match self.try_resume(params, began_at, conversation).await {
            Ok(answer) => answer,
            Err(
                error @ ClaudeEstablishmentError::Port(PortRegistrationError::NotRegistered(_)),
            ) => {
                return Err(error.into());
            }
            Err(error) => ClaudeResumeAnswer {
                result: failed_resume(RecoveryCondition::RecoveryNeeded, &error),
                has_started_process: false,
                has_process_ended: error.has_process_ended(),
                live_turn_to_continue: None,
            },
        };
        // The timed fires stored for the session, which a fresh process does not keep, go to a
        // session whose process came up; a failed resume leaves none to fire.
        if matches!(answer.result, DriverResumeResult::Resumed { .. }) {
            self.task_services
                .idle_sleep
                .seed_schedules(session_id, schedules, began_at);
        }
        Ok(answer)
    }

    // A resume's bring-up, begun at `began_at`, starting the conversation as `conversation` says;
    // its failures are the caller's to answer through the `Failed` arm.
    async fn try_resume(
        &self,
        params: ResumeSessionParams,
        began_at: Timestamp,
        conversation: ClaudeResumedConversation,
    ) -> Result<ClaudeResumeAnswer, ClaudeEstablishmentError> {
        let session_id = params.session_id;
        let binding_id = params.binding_id.clone();
        let in_progress = find_run_in_progress(&params.live_runs);
        let continued_run_id = in_progress.map(|(run, _)| run.run_id);
        let continued_turn = in_progress.map(|(run, turn)| ClaudeContinuedTurn {
            run: ClaudeBoundRun {
                run_id: run.run_id,
                binding_id: binding_id.clone(),
            },
            turn_number: turn.turn_number,
            provider_turn_id: turn.provider_turn_id.clone(),
            prompt: params
                .held_run_continue
                .as_ref()
                .filter(|held_run_continue| held_run_continue.lead_run_id == run.run_id)
                .map(|held_run_continue| {
                    compose_continuation_text(held_run_continue, ask_helper_again)
                }),
        });
        let runs = answer_fresh_process(&params.live_runs, continued_run_id);
        let unreadable = |source| ClaudeEstablishmentError::ConversationUnreadable {
            resume_handle: params.resume_handle.clone(),
            source,
        };
        let read_home =
            || read_claude_conversation_home(&params.runtime_metadata).map_err(unreadable);
        let claim = loop {
            match self.slots.claim_resume(session_id).await? {
                ClaudeResumeSlot::Claimed(claim) => break claim,
                // A process on another conversation is no resume of the one asked for.
                ClaudeResumeSlot::CameUp(live)
                    if live.provider_session_id != params.resume_handle =>
                {
                    return Err(ClaudeSessionError::SessionAlreadyLive {
                        holder_state: ClaudeSessionSlotState::Live,
                    }
                    .into());
                }
                ClaudeResumeSlot::CameUp(live) => {
                    let legs = &live.spawn_bound_legs;
                    if let Some(recorded) = read_home()? {
                        let actual = legs.config_folder();
                        if actual.as_deref().map(std::path::Path::as_os_str)
                            != Some(recorded.as_os_str())
                        {
                            return Err(unreadable(std::io::ErrorKind::InvalidData.into()));
                        }
                        let checked = self
                            .sources
                            .check_conversation_home(&recorded, legs.guest.as_deref())
                            .await;
                        if self
                            .slots
                            .live_session(session_id)
                            .is_none_or(|current| !Arc::ptr_eq(&current, &live))
                        {
                            continue;
                        }
                        checked.map_err(|error| unreadable(std::io::Error::other(error)))?;
                    }
                    if !runs_as_asked(&live, &params) {
                        self.end_came_up(&live).await;
                        continue;
                    }
                    let binding_id = live.resumed_binding_id.clone().unwrap_or(binding_id);
                    let mut runs = answer_held_turns(&self.routes, session_id, &params.live_runs);
                    // A held lead the live process is told to continue runs again on it.
                    let live_turn_to_continue = find_held_lead_turn(&params, &binding_id);
                    if let Some((turn, _)) = &live_turn_to_continue {
                        for answer in &mut runs {
                            if answer.run_id == turn.run.run_id {
                                answer.turn = ProviderTurnAnswer::StillRunning;
                            }
                        }
                    }
                    return Ok(ClaudeResumeAnswer {
                        result: answer_came_up(&live, binding_id, runs),
                        has_started_process: false,
                        has_process_ended: false,
                        live_turn_to_continue,
                    });
                }
            }
        };
        if !is_process_owed(&params.live_runs) {
            // Dropping the claim frees the slot for the person's answer or a later resume.
            drop(claim);
            return Ok(ClaudeResumeAnswer {
                result: DriverResumeResult::Deferred { runs },
                has_started_process: false,
                has_process_ended: false,
                live_turn_to_continue: None,
            });
        }
        let conversation_home = read_home()?;
        let resume_handle = params.resume_handle.clone();
        let request = ClaudeSpawnRequest {
            session_id,
            agent_id: params.agent_id,
            model: params.model.as_str().to_owned(),
            execution_posture: params.execution_posture,
            callback_tools: params.callback_tools,
            agent_pack: params.agent_pack,
            agent_settings: params.agent_settings,
            subagent_policy: params.subagent_policy,
            auto_compact_percent: params.auto_compact_percent,
            tool_servers: params.tool_servers,
            output_schema: params.output_schema,
            on_mcp_server_status: params.on_mcp_server_status,
            provider_account_id: params.provider_account_id,
            ultracode: requested_claude_ultracode(&params.options),
            row_values: params.row_values,
            effort: params.effort,
            continued_turn,
            conversation_home,
            began_at,
        };
        let output_speed = params.output_speed.map(FreeFormText::into_string);
        let started = self
            .spawn_on_command_channel(request, async |request, context, command_channel| {
                let mut start = ClaudeSessionStart {
                    resumed_binding_id: Some(binding_id.clone()),
                    restart_fence: match &conversation {
                        ClaudeResumedConversation::Kept => None,
                        ClaudeResumedConversation::Copy(fence)
                        | ClaudeResumedConversation::New(fence) => Some(fence.clone()),
                    },
                    ..self
                        .compose_start(
                            claim,
                            request,
                            (context, command_channel),
                            resume_handle.clone(),
                            conversation.start(&resume_handle),
                            (params.mode, output_speed),
                            conversation.usage_establishment(&resume_handle),
                        )
                        .await?
                };
                // Where the conversation stood when it was resumed, read before the process adds
                // to it.
                let saved = match read_resume_state(
                    &start.legs.spawn_environment,
                    start.legs.guest.as_deref(),
                    &resume_handle,
                )
                .await
                {
                    Ok(saved) => saved,
                    Err(source) => {
                        start.callback_tools.roll_back();
                        return Err(ClaudeEstablishmentError::ConversationUnreadable {
                            resume_handle: resume_handle.clone(),
                            source,
                        });
                    }
                };
                start.saved_title = saved.title;
                if saved.is_copy
                    && continued_run_id.is_none()
                    && let ClaudeConversationStart::Resume { is_copy, .. } = &mut start.conversation
                {
                    *is_copy = true;
                }
                // Held before the process is read, so its first frames, the `system/init` among
                // them, go to the run whose turn it continues and open no run of their own.
                if let Some(run_id) = continued_run_id
                    && self
                        .routes
                        .hold_turn(
                            run_id,
                            session_id,
                            binding_id.clone(),
                            ClaudeTurnOpener::Daemon,
                        )
                        .is_err()
                {
                    start.callback_tools.roll_back();
                    return Err(claude_session_unavailable(
                        ClaudeSessionUnavailableReason::SessionTurnInFlight,
                        session_id,
                        Some(run_id),
                    )
                    .into());
                }
                let brought_up = self
                    .bring_up_and(start, async |live| {
                        if continued_run_id.is_some() {
                            live.record_served_binding(binding_id.clone());
                        }
                        Ok(())
                    })
                    .await;
                if brought_up.is_err()
                    && let Some(run_id) = continued_run_id
                {
                    self.routes.unbind_run(run_id);
                }
                brought_up
            })
            .await?;
        Ok(ClaudeResumeAnswer {
            result: resumed(binding_id, resume_handle, started, runs),
            has_started_process: true,
            has_process_ended: false,
            live_turn_to_continue: None,
        })
    }

    // Ends a process the resume found on other settings than it asks for, the way a relaunch ends
    // one: a frame read before the close still reaches its run, and the runs stay bound for the
    // process brought up next. Nothing once the slot no longer holds it.
    async fn end_came_up(&self, live: &Arc<LiveClaudeSession>) {
        let Some(close) = self.slots.begin_close_of(live) else {
            return;
        };
        close
            .retire_for_bring_up(&self.routes, &self.sources.ports)
            .await;
    }
}

/// Whether a resume can reuse this process. Compare tools and rows before launch overrides,
/// and speed as the level the process actually takes.
pub(crate) fn runs_as_asked(live: &LiveClaudeSession, params: &ResumeSessionParams) -> bool {
    let legs = &live.spawn_bound_legs;
    let requested = &live.requested_spawn;
    let settings = lock(&live.settings);
    live.agent_id == params.agent_id
        && live.admitted_provider_account_id() == params.provider_account_id
        && legs.tool_servers.as_slice() == params.tool_servers.as_deref().unwrap_or_default()
        && requested.callback_tools.as_deref().unwrap_or_default()
            == params.callback_tools.as_deref().unwrap_or_default()
        && requested.agent_pack == params.agent_pack
        && matches_requested_agents(live, params)
        && session_rows(&requested.row_values).eq(session_rows(&params.row_values))
        && legs.output_schema == params.output_schema
        && claude_full_model_id(&live.initialize, &settings.running_model)
            == claude_full_model_id(&live.initialize, params.model.as_str())
        && settings.effort == params.effort
        && settings.compaction.setting == params.auto_compact_percent
        && settings.execution_posture == params.execution_posture
        && settings.session_mode == params.mode
        && settings.applied_output_speed.as_deref()
            == params
                .output_speed
                .as_ref()
                .map(|level| resolve_claude_output_speed(level.as_str()))
        && settings.ultracode_requested == requested_claude_ultracode(&params.options)
}

// A fresh request carries only the saved instructions. The live conversation may also have
// loaded an index. Its presence alone should never trigger a restart.
fn matches_requested_agents(live: &LiveClaudeSession, params: &ResumeSessionParams) -> bool {
    let legs = &live.spawn_bound_legs;
    if legs.agent_settings != params.agent_settings {
        let mut lead = legs.agent_settings.clone();
        if let Some(memory) = lead.as_mut().and_then(|agent| agent.memory.as_mut()) {
            memory.disable();
        }
        if lead != params.agent_settings {
            return false;
        }
    }
    if legs.subagent_policy == params.subagent_policy {
        return true;
    }
    let mut policy = legs.subagent_policy.clone();
    if let Some(policy) = &mut policy {
        policy.disable_memory();
    }
    policy == params.subagent_policy
}

// The run in progress among `live_runs` and its newest open turn, which a fresh process continues:
// a lead run, started on its own and no helper, starting or running with a turn started and not
// ended, with no stop it waits on, which wins over continuing it, and not held on the person, whose
// answer continues it instead.
fn find_run_in_progress(live_runs: &[LiveRunResume]) -> Option<(&LiveRunResume, &OpenTurnResume)> {
    live_runs
        .iter()
        .filter(|run| {
            run.is_lead()
                && !run.is_stopping
                && matches!(run.run_state, RunState::Starting | RunState::Running)
                && !run.is_held(live_runs)
        })
        .find_map(|run| run.open_turns.last().map(|turn| (run, turn)))
}

// The newest open turn of the lead `params`' held continue names, on `binding_id`, with the
// person's answers it continues with; `None` with no continue or no such turn.
fn find_held_lead_turn(
    params: &ResumeSessionParams,
    binding_id: &RuntimeBindingId,
) -> Option<(ClaudeContinuedTurn, String)> {
    let held_run_continue = params.held_run_continue.as_ref()?;
    let lead_run_id = held_run_continue.lead_run_id;
    let turn = params
        .live_runs
        .iter()
        .find(|run| run.run_id == lead_run_id)?
        .open_turns
        .last()?;
    Some((
        ClaudeContinuedTurn {
            run: ClaudeBoundRun {
                run_id: lead_run_id,
                binding_id: binding_id.clone(),
            },
            turn_number: turn.turn_number,
            provider_turn_id: turn.provider_turn_id.clone(),
            prompt: None,
        },
        compose_continuation_text(held_run_continue, ask_helper_again),
    ))
}

/// Asks the lead to continue its helper by id, keeping the helper's existing context.
pub(crate) fn ask_helper_again(subagent_id: &SubagentId) -> String {
    format!(
        "Continue that helper with SendMessage to its id {}, not by starting a new one.",
        subagent_id.as_str()
    )
}

// What a fresh process holds of each run in `live_runs`: a run held on the person waits on its
// answer; the turn of the run in progress, which it continues, still runs; every other run's turn,
// a helper's included, is gone.
fn answer_fresh_process(
    live_runs: &[LiveRunResume],
    in_progress: Option<RunId>,
) -> Vec<ResumedRunAnswer> {
    let mut runs = answer_every_run_gone(live_runs);
    for (answer, run) in runs.iter_mut().zip(live_runs) {
        if run.is_held(live_runs) {
            answer.turn = ProviderTurnAnswer::Waiting;
        } else if Some(answer.run_id) == in_progress {
            answer.turn = ProviderTurnAnswer::StillRunning;
        }
    }
    runs
}

// Whether a fresh process has work in `live_runs`: a lead with neither a stop nor a hold stands
// queued, starting or running, or no run is in progress at all (none, or each queued or paused),
// so the process comes up as a plain resume. Otherwise every run in progress waits on the person,
// is pausing, or stops, and no process is started for it.
fn is_process_owed(live_runs: &[LiveRunResume]) -> bool {
    let has_lead_to_run = live_runs.iter().any(|run| {
        run.is_lead()
            && !run.is_stopping
            && !run.is_held(live_runs)
            && matches!(
                run.run_state,
                RunState::Queued | RunState::Starting | RunState::Running
            )
    });
    let has_run_in_progress = live_runs
        .iter()
        .any(|run| !matches!(run.run_state, RunState::Queued | RunState::Paused));
    has_lead_to_run || !has_run_in_progress
}

// What the session's live process holds of each run in `live_runs`: the run holding the session's
// turn, and each helper's run started beneath it, still run there; every other run's turn is gone.
fn answer_held_turns(
    routes: &ClaudeRunRoutes,
    session_id: SessionId,
    live_runs: &[LiveRunResume],
) -> Vec<ResumedRunAnswer> {
    let held = routes.lead_run_on(session_id).map(|lead| lead.run_id);
    live_runs
        .iter()
        .map(|run| {
            let is_held = held.is_some_and(|held| {
                run.run_id == held
                    || matches!(
                        routes.route_of(run.run_id),
                        Some(ClaudeRunRoute::Child(child)) if child.parent_run_id == held
                    )
            });
            ResumedRunAnswer {
                run_id: run.run_id,
                turn: if is_held {
                    ProviderTurnAnswer::StillRunning
                } else {
                    ProviderTurnAnswer::Gone
                },
            }
        })
        .collect()
}

// The `Resumed` arm for the live process running the conversation asked for, on the binding its
// resume answered, with `runs`; a create's process has none, so it is answered on `binding_id`.
fn answer_came_up(
    live: &LiveClaudeSession,
    binding_id: RuntimeBindingId,
    runs: Vec<ResumedRunAnswer>,
) -> DriverResumeResult {
    resumed(
        live.resumed_binding_id.clone().unwrap_or(binding_id),
        live.provider_session_id.clone(),
        live.spawned_version.clone(),
        runs,
    )
}

// The `Resumed` arm for a process running conversation `resume_handle`, on `binding_id`, with
// what it holds of each run the resume named.
fn resumed(
    binding_id: RuntimeBindingId,
    resume_handle: String,
    spawned_version: SpawnedVersionBindingCarriers,
    runs: Vec<ResumedRunAnswer>,
) -> DriverResumeResult {
    DriverResumeResult::Resumed {
        live_route: Default::default(),
        binding_id,
        resume_handle: NonEmptyText::new(resume_handle)
            .expect("a resumed conversation's id is never empty"),
        spawned_version,
        runs,
    }
}
