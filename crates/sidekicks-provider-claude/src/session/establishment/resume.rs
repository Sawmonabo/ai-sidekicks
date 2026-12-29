//! A resume of a session's conversation: brought up in a fresh process, or answered by the
//! session's live process, one a relaunch or a restart brought up, when that process
//! runs the conversation and settings the resume asks for; one on other settings is ended and
//! brought up again with the resume's own. A fresh process continues the turn of the run in
//! progress where the resume names one, on that run and turn, and where that run is a lead the
//! restart held on the person, with the person's answers as the words it continues with; where
//! every run in progress waits on the person, is pausing, or stops, no process is started and the
//! resume is deferred.

use std::sync::{Arc, Weak};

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
use sidekicks_provider::driver::session_control::held_run_continue::{
    ContinueAdmission, ContinueDispatch, compose_continuation_text,
};
use sidekicks_provider::driver::session_control::{
    ContinueReceipt, DriverResumeResult, LiveRunResume, OpenTurnResume, ProviderTurnAnswer,
    ResumeSessionParams, ResumedRunAnswer, answer_every_run_gone,
};
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistrationError;
use tokio::sync::watch;

use super::context::resolve_claude_spawn_context;
use super::errors::ClaudeEstablishmentError;
use super::{
    ClaudeResumeAnswer, ClaudeSessionEstablishment, ClaudeSessionStart, ClaudeSpawnRequest,
};
use crate::output_speed::resolve_claude_output_speed;
use crate::run::routes::{ClaudeBoundRun, ClaudeRunRoute, ClaudeRunRoutes};
use crate::run::start::claude_session_unavailable;
use crate::session::controls::claude_full_model_id;
use crate::session::conversation_file::read_resume_state;
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionSlotState, ClaudeSessionUnavailableReason,
};
use crate::session::restart::ClaudeRelaunchMark;
use crate::session::slots::ClaudeResumeSlot;
use crate::session::state::{ClaudeSlotSettled, ClaudeUsageEstablishment, LiveClaudeSession};
use crate::session::ultracode::requested_claude_ultracode;
use crate::settings_rows::session_rows;
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::launch::ClaudeLaunchError;

/// The turn a resumed process continues: the run in progress on the binding the resume answers,
/// at its newest open turn.
pub(crate) struct ClaudeContinuedTurn {
    /// Validated keys withheld from every other process.
    pub(crate) environment: Vec<(String, String)>,
    /// The queue's proposed hand, even if this turn uses an existing binding.
    pub(crate) dispatch: Option<ContinueDispatch>,
    /// The run and the binding its frames are attributed on.
    pub(crate) run: ClaudeBoundRun,
    /// The turn's number within its run.
    pub(crate) turn_number: SafeInt<1>,
    /// The id the turn's start recorded, where it recorded one.
    pub(crate) provider_turn_id: Option<ProviderTurnId>,
    /// The words the turn continues with, naming the person's answers to a lead the restart held
    /// on them; `None` keeps Claude Code's own.
    pub(crate) prompt: Option<String>,
    /// The conversation file as it stood before launch, for a fresh prompt receipt.
    pub(crate) checkpoint: Option<crate::session::conversation_file::ClaudePromptCheckpoint>,
}

/// Ownership through the final report and input of a held resume.
pub(crate) enum ClaudeHeldResume {
    /// A process whose binding was already recorded.
    Live(ClaudeHeldLead),
    /// A newly installed process, with a pending input if the last turn had ended.
    Started(ClaudeUnansweredResume, Option<ClaudeHeldLead>),
}

/// Only a cancelled caller can leave this exact new binding unrecorded.
pub(crate) struct ClaudeUnansweredResume {
    live: Arc<LiveClaudeSession>,
    slots: crate::session::slots::ClaudeSessionSlots,
    routes: Arc<ClaudeRunRoutes>,
    ports: Arc<sidekicks_provider::driver::ports::DriverPorts>,
    answered: bool,
}

impl ClaudeUnansweredResume {
    /// Return the adopted binding even when its later input was refused.
    pub(crate) fn answered(mut self) {
        self.answered = true;
    }

    /// A replaced or exited process cannot answer for a new binding.
    pub(crate) fn is_live(&self) -> bool {
        self.slots
            .live_session(self.live.session_id)
            .is_some_and(|session| Arc::ptr_eq(&session, &self.live))
    }
}

impl Drop for ClaudeUnansweredResume {
    fn drop(&mut self) {
        if !self.answered
            && let Some(close) = self.slots.begin_close_of(&self.live)
        {
            let routes = Arc::clone(&self.routes);
            let ports = Arc::clone(&self.ports);
            tokio::spawn(async move {
                close.retire_terminated_for_bring_up(&routes, &ports).await;
            });
        }
    }
}

/// A held answer for this exact process. With no interrupted turn the answer
/// opens the lead's next turn on the same conversation.
pub(crate) struct ClaudeHeldLead {
    /// The process checked by the resume.
    pub(crate) live: Arc<LiveClaudeSession>,
    /// The uninterrupted account admission at that check.
    pub(crate) account: std::sync::Weak<()>,
    /// The lead on the binding the resume answers.
    pub(crate) run: ClaudeBoundRun,
    /// The lead's turn to reopen, if it has one.
    pub(crate) open: Option<OpenTurnResume>,
    /// The answer and queued hand for this exact lead.
    pub(crate) answers: String,
    /// The queue owns the hand even when the process reuses its binding.
    pub(crate) dispatch: Option<ContinueDispatch>,
}

/// How a resume's fresh process starts the conversation the resume names.
pub(crate) enum ClaudeResumedConversation {
    /// The conversation as kept.
    Kept,
    /// An automatic crash restart can open only under its original relaunch mark.
    Restart(ClaudeSlotSettled),
    /// An independent opening reserved until its run binding is recorded.
    Agent(Arc<ClaudeRelaunchMark>),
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
            Self::Kept | Self::Restart(_) | Self::Agent(_) | Self::Copy(_) => {
                ClaudeConversationStart::Resume {
                    resume_handle: resume_handle.to_owned(),
                    is_copy: matches!(self, Self::Copy(_)),
                }
            }
            Self::New(_) => ClaudeConversationStart::New {
                provider_session_id: resume_handle.to_owned(),
                use_provider_model: false,
            },
        }
    }

    // How the usage of the conversation `resume_handle` is counted from: fresh for a new one.
    fn usage_establishment(&self, resume_handle: &str) -> ClaudeUsageEstablishment {
        match self {
            Self::Kept | Self::Restart(_) | Self::Agent(_) | Self::Copy(_) => {
                ClaudeUsageEstablishment::Resume {
                    prior_emitted_thread_id: resume_handle.to_owned(),
                }
            }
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
    /// arm except local refusals that must reach the caller intact. A fresh process starts
    /// the conversation as `conversation` says.
    pub(crate) async fn resume(
        &self,
        mut params: ResumeSessionParams,
        conversation: ClaudeResumedConversation,
    ) -> Result<ClaudeResumeAnswer, DriverError> {
        let session_id = params.session_id;
        let schedules = std::mem::take(&mut params.kept_schedules);
        let hand = params
            .held_run_continue
            .as_ref()
            .and_then(|held| held.dispatch.clone().map(|guard| (held.lead_run_id, guard)));
        // One instant for the process's start and the schedules, read before the resume, so a job
        // expiring during it is kept rather than dropped where Claude Code restored it.
        let began_at = Timestamp::now();
        let answer = match self.try_resume(params, began_at, conversation).await {
            Ok(answer) => answer,
            Err(
                error @ (ClaudeEstablishmentError::Writer(_)
                | ClaudeEstablishmentError::Session(ClaudeSessionError::Unavailable {
                    reason: ClaudeSessionUnavailableReason::AgentFolderChanged,
                    ..
                })),
            ) => return Err(error.into()),
            Err(error) => {
                let mut result = failed_resume(RecoveryCondition::RecoveryNeeded, &error);
                if let Some((run, dispatch)) = hand
                    && dispatch.is_queued()
                    && let DriverResumeResult::Failed {
                        carried_continue, ..
                    } = &mut result
                {
                    *carried_continue = Some(ContinueReceipt::Unconfirmed(run));
                } else if matches!(
                    error,
                    ClaudeEstablishmentError::Port(PortRegistrationError::NotRegistered(_))
                ) || matches!(
                    &error,
                    ClaudeEstablishmentError::Launch(ClaudeLaunchError::Session(failed))
                        | ClaudeEstablishmentError::Session(failed)
                        if failed.unsupported_control().is_some()
                ) {
                    // A resumed turn can take input before initialization answers. Preserve
                    // the unconfirmed receipt above whenever the input crossed the pipe.
                    return Err(error.into());
                }
                ClaudeResumeAnswer {
                    result,
                    has_started_process: false,
                    has_process_ended: error.has_process_ended(),
                    live_turn_to_continue: None,
                }
            }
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
        let lead = resumed_lead(&params);
        let held = lead.and_then(|lead| {
            params
                .held_run_continue
                .as_ref()
                .filter(|held| held.lead_run_id == lead.run_id)
        });
        let in_progress = lead.and_then(|run| run.open_turns.last().map(|turn| (run, turn)));
        let continued_run_id = in_progress.map(|(run, _)| run.run_id);
        let continued_turn = in_progress.map(|(run, turn)| ClaudeContinuedTurn {
            environment: Vec::new(),
            checkpoint: None,
            dispatch: held.and_then(|held| held.dispatch.clone()),
            run: ClaudeBoundRun {
                run_id: run.run_id,
                binding_id: binding_id.clone(),
            },
            turn_number: turn.turn_number,
            provider_turn_id: turn.provider_turn_id.clone(),
            prompt: held.map(|held| compose_continuation_text(held, ask_helper_again)),
        });
        let carried = continued_turn
            .as_ref()
            .filter(|turn| turn.prompt.is_some())
            .map(|turn| {
                (
                    turn.run.run_id,
                    turn.dispatch.as_ref().map(ContinueDispatch::admission),
                )
            });
        let closed_lead = lead.filter(|lead| lead.open_turns.is_empty()).zip(held);
        let runs = answer_fresh_process(&params.live_runs, lead.map(|lead| lead.run_id));
        let unreadable = |source| ClaudeEstablishmentError::ConversationUnreadable {
            resume_handle: params.resume_handle.clone(),
            source,
        };
        let conversation_home =
            read_claude_conversation_home(&params.runtime_metadata).map_err(unreadable)?;
        // The admitted account may have changed while this agent was disconnected.
        // Only the recorded home identifies its original conversation across sign-ins.
        if self.sources.agent.is_some() && conversation_home.is_none() {
            return Err(unreadable(std::io::ErrorKind::InvalidData.into()));
        }
        let claim = loop {
            let slot = self.slots.claim_resume(session_id).await?;
            // A close that won before this claim removed the mark. A later close
            // sees the claim and waits. A replacement belongs to its own opener.
            if let ClaudeResumedConversation::Restart(mark) = &conversation
                && (!matches!(slot, ClaudeResumeSlot::Claimed(_))
                    || !self.task_services.restarts.owns_restart(session_id, mark))
            {
                return Err(ClaudeEstablishmentError::Closed);
            }
            match slot {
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
                    if let Some(recorded) = &conversation_home {
                        let actual = legs.config_folder();
                        if actual.as_deref().map(std::path::Path::as_os_str)
                            != Some(recorded.as_os_str())
                        {
                            return Err(unreadable(std::io::ErrorKind::InvalidData.into()));
                        }
                        let checked = self
                            .sources
                            .check_conversation_home(recorded, legs.guest.as_deref())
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
                    self.sources
                        .check_writer(
                            &live.spawn_bound_legs,
                            &live.provider_session_id,
                            Some(&live),
                        )
                        .await
                        .map_err(ClaudeEstablishmentError::Writer)?;
                    let reuse = self.reuse_admission(&live, &params).await;
                    if self
                        .slots
                        .live_session(session_id)
                        .is_none_or(|current| !Arc::ptr_eq(&current, &live))
                    {
                        continue;
                    }
                    let Some(admission) = reuse? else {
                        self.end_came_up(&live, &conversation, &binding_id).await?;
                        continue;
                    };
                    if admission.strong_count() == 0 {
                        continue;
                    }
                    let binding_id = live.resumed_binding_id.clone().unwrap_or(binding_id);
                    let mut runs = answer_held_turns(&self.routes, session_id, &params.live_runs);
                    // A held lead the live process is told to continue runs again on it.
                    let live_turn_to_continue = lead.zip(held).map(|(lead, held)| ClaudeHeldLead {
                        live: Arc::clone(&live),
                        account: admission,
                        run: ClaudeBoundRun {
                            run_id: lead.run_id,
                            binding_id: binding_id.clone(),
                        },
                        open: lead.open_turns.last().cloned(),
                        answers: compose_continuation_text(held, ask_helper_again),
                        dispatch: held.dispatch.clone(),
                    });
                    if let Some(turn) = &live_turn_to_continue {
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
                        live_turn_to_continue: live_turn_to_continue.map(ClaudeHeldResume::Live),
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
        let closed_lead = closed_lead.map(|(lead, held)| {
            (
                lead.run_id,
                compose_continuation_text(held, ask_helper_again),
                held.dispatch.clone(),
            )
        });
        let resume_handle = params.resume_handle.clone();
        let request = ClaudeSpawnRequest {
            planning_transcript: params.planning_transcript,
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
        let mut live_turn_to_continue = None;
        let (started, _) = self
            .spawn_on_command_channel(request, async |request, context, command_channel| {
                let mut start = ClaudeSessionStart {
                    resumed_binding_id: Some(binding_id.clone()),
                    restart_fence: match &conversation {
                        ClaudeResumedConversation::Kept
                        | ClaudeResumedConversation::Restart(_)
                        | ClaudeResumedConversation::Agent(_) => None,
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
                if matches!(
                    &conversation,
                    ClaudeResumedConversation::Kept
                        | ClaudeResumedConversation::Restart(_)
                        | ClaudeResumedConversation::Agent(_)
                ) && let Some(home) = start.legs.config_folder()
                {
                    self.sources.recover_fork(
                        start.legs.guest.clone(),
                        home,
                        resume_handle.clone(),
                    );
                }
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
                if let Some(turn) = &mut start.continued_turn {
                    turn.checkpoint = saved.checkpoint;
                }
                if saved.is_copy
                    && continued_run_id.is_none()
                    && let ClaudeConversationStart::Resume { is_copy, .. } = &mut start.conversation
                {
                    *is_copy = true;
                }
                self.bring_up_and(start, async |live| {
                    if carried.is_some() || closed_lead.is_some() {
                        let input = closed_lead.map(|(run_id, answers, dispatch)| ClaudeHeldLead {
                            live: Arc::clone(live),
                            account: live
                                .account
                                .admission()
                                .expect("a live session has an account")
                                .1,
                            run: ClaudeBoundRun {
                                run_id,
                                binding_id: binding_id.clone(),
                            },
                            open: None,
                            answers,
                            dispatch,
                        });
                        live_turn_to_continue = Some(ClaudeHeldResume::Started(
                            ClaudeUnansweredResume {
                                live: Arc::clone(live),
                                slots: self.slots.clone(),
                                routes: Arc::clone(&self.routes),
                                ports: Arc::clone(&self.sources.ports),
                                answered: false,
                            },
                            input,
                        ));
                    }
                    Ok(())
                })
                .await
            })
            .await?;
        Ok(ClaudeResumeAnswer {
            result: resumed(
                binding_id,
                resume_handle,
                started,
                runs,
                carried.and_then(|(run, evidence)| submitted_continue(run, evidence.as_ref())),
            ),
            has_started_process: true,
            has_process_ended: false,
            live_turn_to_continue,
        })
    }

    /// The same process and payer must still own the requested settings. An independent
    /// run also needs the latest app switch and the live dialog's current folder grant.
    /// An unreadable context or a conflicting account leaves the original process alone.
    pub(crate) async fn reuse_admission(
        &self,
        live: &Arc<LiveClaudeSession>,
        params: &ResumeSessionParams,
    ) -> Result<Option<Weak<()>>, ClaudeEstablishmentError> {
        let admission = live.account.admission();
        let Some(agent) = &self.sources.agent else {
            if live.spawn_bound_legs.project_notes.is_some()
                && (!self.sources.current_project_notes(live).await?
                    || live.inspector_reads.memory_grant(live).is_none())
            {
                return Ok(None);
            }
            return Ok(admission
                .filter(|(id, _)| id == &params.provider_account_id && runs_as_asked(live, params))
                .map(|(_, admission)| admission));
        };
        let unavailable = || {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::ProviderAccountAmbiguous,
                params.session_id,
                None,
            )
        };
        let legs = &live.spawn_bound_legs;
        let (active, admission) = admission
            .filter(|(id, _)| {
                id == &legs.payer.id
                    && live.agent_id == agent.agent_id
                    && agent.agent_id == params.agent_id
            })
            .ok_or_else(unavailable)?;
        let same_payer = active == params.provider_account_id;
        let reads = &live.inspector_reads;
        if reads.refreshing_memory(live) {
            reads.wait_for_memory(params.session_id).await;
        }
        let context = resolve_claude_spawn_context(
            &self.sources,
            None,
            params.session_id,
            params.provider_account_id.clone(),
            &params.row_values,
        )
        .await?;
        if same_payer && legs.payer.folders != context.payer.folders {
            return Err(unavailable().into());
        }
        if context.working_directory != legs.working_directory
            || !agent.matches_storage(
                &legs.working_directory,
                legs.guest.as_deref(),
                context.guest.as_deref(),
            )
        {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::AgentFolderChanged,
                params.session_id,
                None,
            )
            .into());
        }
        if let Some(notes) = &legs.project_notes {
            notes
                .verify()
                .await
                .map_err(ClaudeEstablishmentError::AgentMemory)?;
        }
        let may_read = legs.auto_memory != Some(false) && reads.memory_grant(live).is_some();
        let reusable = same_payer
            && (legs.agent_settings.is_some() || context.project_id == legs.project_id)
            && (legs.project_notes.is_none() || may_read)
            && context.auto_memory == legs.auto_memory
            && (!legs.uses_agent_memory() || legs.has_active_agent_memory() == may_read)
            && reads.accepts_turn(live)
            && !live.launch_held.requires_relaunch_before_next_turn()
            && runs_as_asked(live, params);
        if admission.strong_count() == 0 {
            return Err(unavailable().into());
        }
        Ok(reusable.then_some(admission))
    }

    // Ends a process the resume found on other settings than it asks for, the way a relaunch ends
    // one: a frame read before the close still reaches its run, and the runs stay bound for the
    // process brought up next. Nothing once the slot no longer holds it.
    async fn end_came_up(
        &self,
        live: &Arc<LiveClaudeSession>,
        conversation: &ClaudeResumedConversation,
        binding: &RuntimeBindingId,
    ) -> Result<(), ClaudeEstablishmentError> {
        let take = || self.slots.begin_close_of(live);
        let close = if self.sources.agent.is_some() {
            self.routes
                .with_idle_turn(live.session_id, take)
                .ok_or_else(|| {
                    claude_session_unavailable(
                        ClaudeSessionUnavailableReason::SessionTurnInFlight,
                        live.session_id,
                        None,
                    )
                })?
        } else {
            take()
        };
        if let Some(close) = close {
            if let ClaudeResumedConversation::Agent(mark) = conversation {
                self.task_services
                    .restarts
                    .retire_for_agent(close, mark, binding)
                    .await;
            } else {
                close
                    .retire_for_bring_up(&self.routes, &self.sources.ports)
                    .await;
            }
        }
        Ok(())
    }
}

/// Whether a resume can reuse this process. Compare tools and rows before launch overrides,
/// and speed as the level the process actually takes.
fn runs_as_asked(live: &LiveClaudeSession, params: &ResumeSessionParams) -> bool {
    let legs = &live.spawn_bound_legs;
    let requested = &live.requested_spawn;
    let settings = lock(&live.settings);
    live.agent_id == params.agent_id
        && legs.planning_transcript == params.planning_transcript
        && live.admitted_provider_account_id() == params.provider_account_id
        && legs.tool_servers.as_slice() == params.tool_servers.as_deref().unwrap_or_default()
        && requested.callback_tools == params.callback_tools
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
            == params.output_speed.as_ref().map(|level| {
                resolve_claude_output_speed(
                    &live.initialize,
                    &settings.running_model,
                    level.as_str(),
                )
            })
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

// The queue's exact answered lead may need its next turn opened after a
// pause. With no answer, only a lead with an interrupted open turn continues.
fn resumed_lead(params: &ResumeSessionParams) -> Option<&LiveRunResume> {
    params.live_runs.iter().find(|run| {
        run.is_lead()
            && !run.is_stopping
            && matches!(run.run_state, RunState::Starting | RunState::Running)
            && !run.is_held(&params.live_runs)
            && params.held_run_continue.as_ref().map_or_else(
                || !run.open_turns.is_empty(),
                |held| run.run_id == held.lead_run_id,
            )
    })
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
        if run.independent_owner.is_some() {
            continue;
        }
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
    let has_run_in_progress = live_runs.iter().any(|run| {
        run.independent_owner.is_none()
            && !matches!(run.run_state, RunState::Queued | RunState::Paused)
    });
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
            let is_held = run.independent_owner.is_none()
                && held.is_some_and(|held| {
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
        None,
    )
}

/// A single observation of this hand after dispatch. The listener owns any
/// later proof, including a terminal drop after a successful write.
pub(crate) fn submitted_continue(
    run: RunId,
    admission: Option<&ContinueAdmission>,
) -> Option<ContinueReceipt> {
    match admission.and_then(ContinueAdmission::settled) {
        Some(true) => Some(ContinueReceipt::Delivered(run)),
        Some(false) => None,
        None => Some(ContinueReceipt::Unconfirmed(run)),
    }
}

// The `Resumed` arm for a process running conversation `resume_handle`, on `binding_id`, with
// what it holds of each run the resume named.
fn resumed(
    binding_id: RuntimeBindingId,
    resume_handle: String,
    spawned_version: SpawnedVersionBindingCarriers,
    runs: Vec<ResumedRunAnswer>,
    carried_continue: Option<ContinueReceipt>,
) -> DriverResumeResult {
    DriverResumeResult::Resumed {
        runs_settled: false,
        carried_continue,
        live_route: LiveRoutePatch::default(),
        binding_id,
        resume_handle: NonEmptyText::new(resume_handle)
            .expect("a resumed conversation's id is never empty"),
        spawned_version,
        runs,
    }
}
