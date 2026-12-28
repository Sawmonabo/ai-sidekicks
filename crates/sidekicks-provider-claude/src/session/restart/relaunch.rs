//! The relaunch of a Claude Code session the driver brings back itself: the resume it composes
//! from the ended process, the resume through the establishment, a sleeping session's wake, and the
//! answer handed to the session directory.

use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::agent_run::AgentPayerChanged;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::{
    failed_resume, failed_resume_error, session_process_unavailable,
};
use sidekicks_provider::driver::idle_sleep::SessionSleepState;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, ProviderBuildChange, ResumeSessionParams,
};
use sidekicks_provider::driver::session_messages::DesktopWriterRefusal;
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeRelaunchMark, ClaudeRestartTable, ClaudeSessionRestarts, ClaudeSessionStanding};
use crate::delivery::stream::ClaudeSessionStream;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::ClaudeResumeAnswer;
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::slots::{ClaudeCloseStart, ClaudeSlotClose};
use crate::session::state::LiveClaudeSession;
use crate::session::ultracode::relaunch_claude_options;

/// Which change needs a fresh process on the same conversation.
pub(super) enum ClaudeRelaunch {
    /// A build move opens a fresh binding.
    Build(ProviderBuildChange),
    /// Apply values held from the last start.
    StartChange,
    /// An unsent opening needs a different agent prompt on its selected model.
    Model {
        /// The selected model's full id.
        model: ProviderToken,
        /// The account admission that authorized the check.
        admission: Weak<()>,
        /// The session's turn before the check.
        turn: u64,
    },
}

impl ClaudeRelaunchMark {
    // Drain the old process before transferring an unanswered first request.
    fn continue_watch(
        &self,
        stream: Option<&ClaudeSessionStream>,
        binding: &RuntimeBindingId,
        recorded: bool,
    ) {
        self.carry_watch(|| {
            let watch = stream?.take_first_request_watch()?;
            Some(watch.on_relaunch(binding, recorded))
        });
    }
}

impl ClaudeSessionRestarts {
    /// Reserve an agent's existing conversation across reuse or replacement and the
    /// queue's binding write. A hand-back ahead of us may have changed its payer.
    pub(crate) async fn hold_agent_opening(
        &self,
        params: &ResumeSessionParams,
    ) -> Result<ClaudeRelaunchMark, DriverError> {
        let id = params.session_id;
        // Independent processes do not enter the lead's crash restart window.
        let mark = self
            .after_settlement(id, |table, standing| {
                let stream = match standing {
                    ClaudeSessionStanding::Live(live) => self.live_stream(&live),
                    _ => None,
                };
                self.mark_relaunching_in(
                    table,
                    id,
                    stream.as_ref().map(Arc::downgrade).unwrap_or_default(),
                )
            })
            .await;
        let current = self
            .engine
            .read_session_leg(id, crate::DESCRIPTOR.provider_id(), Some(params.agent_id))
            .await
            .map_err(DriverError::Internal)?;
        if current.is_some_and(|leg| {
            leg.resume_handle.as_deref() == Some(params.resume_handle.as_str())
                && leg.spawn_config.provider_account_id != params.provider_account_id
        }) {
            return Err(AgentPayerChanged.into());
        }
        Ok(mark)
    }

    /// An independent agent can change its schema before sending any input on the
    /// new payer. Keep the original refusal owner across that process change.
    pub(crate) async fn retire_for_agent(
        &self,
        close: ClaudeSlotClose,
        mark: &ClaudeRelaunchMark,
        binding: &RuntimeBindingId,
    ) {
        let live = Arc::clone(close.session());
        let stream = self.live_stream(&live);
        self.retire_keeping_conversation(close, &live).await;
        mark.continue_watch(stream.as_deref(), binding, false);
    }

    /// Check the still-live launch before handing over the next input or moving
    /// it to a different build. A replacement must establish its own authority.
    pub(crate) async fn check_live_writer(
        &self,
        live: &Arc<LiveClaudeSession>,
    ) -> Result<(), DriverError> {
        let gone = || session_process_unavailable(live.session_id);
        let establishment = self.establishment.upgrade().ok_or_else(gone)?;
        establishment
            .sources
            .check_writer(
                &live.spawn_bound_legs,
                &live.provider_session_id,
                Some(live),
            )
            .await?;
        if self
            .slots
            .live_session(live.session_id)
            .is_none_or(|current| !Arc::ptr_eq(&current, live))
        {
            return Err(gone().into());
        }
        Ok(())
    }

    /// Select the model at launch only when its memory decision changes the agent prompt.
    /// No turn has been bound or message prepared. A live switch still reads its own dialog.
    pub(crate) async fn select_opening_model(
        &self,
        live: Arc<LiveClaudeSession>,
        model: String,
    ) -> Result<Arc<LiveClaudeSession>, DriverError> {
        let session_id = live.session_id;
        let unavailable = || session_process_unavailable(session_id);
        let legs = &live.spawn_bound_legs;
        let (payer, admission) = live
            .account
            .admission()
            .filter(|(id, _)| id == &legs.payer.id)
            .ok_or_else(unavailable)?;
        let turn = self.routes.turn_mark(session_id);
        let allowed = self
            .establishment
            .upgrade()
            .ok_or_else(unavailable)?
            .starts
            .memory_for_launch(legs, Some(&model))
            .await?;
        if admission.strong_count() == 0 || self.routes.turn_mark(session_id) != turn {
            return Err(unavailable().into());
        }
        if (allowed.agents && legs.uses_agent_memory()) == legs.has_active_agent_memory()
            && allowed.project == legs.project_notes.is_some()
        {
            return Ok(live);
        }
        let reason = ClaudeRelaunch::Model {
            model: ProviderToken::new(model)
                .map_err(|error| DriverError::Internal(Box::new(error)))?,
            admission,
            turn,
        };
        let (_, answer) = self
            .relaunch(&live, reason)
            .await?
            .ok_or_else(unavailable)?;
        let binding = self
            .check_start_resume(session_id, answer.result)
            .await?
            .ok_or_else(unavailable)?;
        self.slots
            .live_session(session_id)
            .filter(|current| {
                current.resumed_binding_id.as_ref() == Some(&binding)
                    && current.agent_id == live.agent_id
                    && current.provider_session_id == live.provider_session_id
                    && current.admitted_provider_account_id() == payer
            })
            .ok_or_else(|| unavailable().into())
    }

    /// Applies launch-only changes before the next turn, keeping the conversation and binding.
    /// Skips a replaced process and reports any resume failure to the caller and the directory.
    pub(crate) async fn relaunch_for_start_change(
        &self,
        live: &Arc<LiveClaudeSession>,
    ) -> Result<(), DriverError> {
        let session_id = live.session_id;
        // The runs keep their binding, so the session directory records no new one.
        let Some((_, answer)) = self.relaunch(live, ClaudeRelaunch::StartChange).await? else {
            return Ok(());
        };
        self.check_start_resume(session_id, answer.result)
            .await
            .map(drop)
    }

    async fn check_start_resume(
        &self,
        session_id: SessionId,
        result: DriverResumeResult,
    ) -> Result<Option<RuntimeBindingId>, DriverError> {
        if let DriverResumeResult::Resumed { binding_id, .. } = result {
            return Ok(Some(binding_id));
        }
        let DriverResumeResult::Failed {
            failure,
            provider_failure_detail,
            ..
        } = &result
        else {
            return Ok(None);
        };
        self.report_gone(session_id);
        let failure = failed_resume_error(failure, provider_failure_detail.as_ref());
        if let Err(error) = self.report_relaunch(session_id, result).await {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "the record of a failed relaunch",
                &error,
            );
        }
        Err(failure)
    }

    /// Resumes the conversation after closing its process, opening a binding for a build move.
    /// Keep the mark until the new binding is recorded. Returns `None` if the process was
    /// replaced or the daemon is stopping. Refuses a competing writer.
    pub(super) async fn relaunch(
        &self,
        live: &Arc<LiveClaudeSession>,
        reason: ClaudeRelaunch,
    ) -> Result<Option<(ClaudeRelaunchMark, ClaudeResumeAnswer)>, DriverError> {
        self.check_live_writer(live).await?;
        let is_recorded = matches!(reason, ClaudeRelaunch::Build(_));
        // Installation can make the slot live before the stream and binding are registered.
        let Some((stream, relaunching, close)) = self
            .after_settlement(live.session_id, |table, _| {
                let stream = self.live_stream(live);
                let draining = stream.as_ref().map(Arc::downgrade).unwrap_or_default();
                let (mark, close) = if let ClaudeRelaunch::Build(change) = &reason {
                    // The writer check can overlap a new turn or a newer target.
                    let id = live.session_id;
                    let pending = table.pending_build_moves.get_mut(&id)?;
                    if pending.change != *change {
                        return None;
                    }
                    pending.checking = false;
                    if self.has_background_work(live) {
                        return None;
                    }
                    self.routes.with_idle_turn(id, || {
                        table.pending_build_moves.remove(&id);
                        self.reserve_relaunch_in(table, live, draining)
                    })??
                } else if let ClaudeRelaunch::Model {
                    admission, turn, ..
                } = &reason
                {
                    if admission.strong_count() == 0
                        || self.routes.turn_mark(live.session_id) != *turn
                    {
                        return None;
                    }
                    self.routes.with_idle_turn(live.session_id, || {
                        self.reserve_relaunch_in(table, live, draining)
                    })??
                } else {
                    self.reserve_relaunch_in(table, live, draining)?
                };
                Some((stream, mark, close))
            })
            .await
        else {
            return Ok(None);
        };
        // Drain the original process first. Its last frames can settle the watch.
        let mut relaunch = self.retire_for_relaunch(close, live).await;
        if let Some(params) = &mut relaunch {
            if let ClaudeRelaunch::Model { model, .. } = reason {
                params.model = model;
            }
            relaunching.continue_watch(stream.as_deref(), &params.binding_id, is_recorded);
        }
        let answer = self
            .resume(relaunch, is_recorded, ClaudeResumedConversation::Kept)
            .await
            .inspect_err(|_| self.report_gone(live.session_id))?;
        Ok(Some((relaunching, answer)))
    }

    /// Keep the next move replaceable until the prior restart settles. Reserve the next
    /// transition under the same lock as that check, before another restart can intervene.
    pub(super) async fn after_settlement<T>(
        &self,
        session_id: SessionId,
        take: impl FnOnce(&mut ClaudeRestartTable, ClaudeSessionStanding) -> T,
    ) -> T {
        loop {
            let settled = {
                let mut table = lock(&self.table);
                match self.standing_in(&table, session_id) {
                    ClaudeSessionStanding::Settling(settled) => settled,
                    standing => return take(&mut table, standing),
                }
            };
            settled.wait().await;
        }
    }

    /// Reserve the old process and its successor together before releasing the restart table.
    pub(super) fn reserve_relaunch_in(
        &self,
        table: &mut ClaudeRestartTable,
        live: &Arc<LiveClaudeSession>,
        stream: Weak<ClaudeSessionStream>,
    ) -> Option<(ClaudeRelaunchMark, ClaudeSlotClose)> {
        let close = self.begin_own_close_in(table, live)?;
        Some((
            self.mark_relaunching_in(table, live.session_id, stream),
            close,
        ))
    }

    /// Compose the resume and drain the reserved process before changing its payer.
    pub(super) async fn retire_for_relaunch(
        &self,
        close: ClaudeSlotClose,
        live: &Arc<LiveClaudeSession>,
    ) -> Option<ResumeSessionParams> {
        let relaunch = compose_claude_relaunch(live);
        self.retire_keeping_conversation(close, live).await;
        relaunch
    }

    /// Resumes through the establishment, which is gone only once the driver is, under a binding
    /// the session directory opened first where `is_recorded`, so what the resumed process delivers
    /// at once is taken; the process reports its MCP servers on the status sink the directory
    /// answered for that binding, or, where the session keeps its binding, answered with no cursor
    /// opened. A binding that cannot be opened, or legs that cannot be answered, fail the relaunch
    /// with no resume. A writer refusal closes any opened cursor here and returns the
    /// original error so a held send can wait. Callers record all other answers.
    pub(crate) async fn resume(
        &self,
        params: Option<ResumeSessionParams>,
        is_recorded: bool,
        conversation: ClaudeResumedConversation,
    ) -> Result<ClaudeResumeAnswer, DriverError> {
        let Some(mut params) = params else {
            return Ok(relaunch_failure(
                "The model the session ran on has no name the relaunch can carry.",
            ));
        };
        let Some(establishment) = self.establishment.upgrade() else {
            return Ok(relaunch_failure("The Claude Code driver has stopped."));
        };
        let session_id = params.session_id;
        if establishment.sources.agent.is_none() {
            match self
                .open_relaunch_legs(session_id, params.binding_id.clone(), is_recorded)
                .await
            {
                Ok(legs) => params.on_mcp_server_status = legs.on_mcp_server_status,
                Err(error) => return Ok(relaunch_failure_with(&error)),
            }
        }
        match establishment.resume(params, conversation).await {
            Ok(answer) => Ok(answer),
            Err(error) if DesktopWriterRefusal::is_among_causes(&error) => {
                if is_recorded
                    && let Err(report) = self
                        .report_relaunch(session_id, relaunch_failure_with(&error).result)
                        .await
                {
                    record_unheard_claude_failure(
                        DriverDiagnosticKind::ProcessReportFailed,
                        session_id,
                        "the record of a refused relaunch",
                        &report,
                    );
                }
                Err(error)
            }
            Err(error) => Ok(relaunch_failure_with(&error)),
        }
    }

    /// Reads a resumed binding's current services, opening its cursor only for a new binding.
    /// Fails if the directory cannot supply them.
    pub(crate) async fn open_relaunch_legs(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
        is_recorded: bool,
    ) -> Result<ResumeFunctionLegs, DriverError> {
        let listener = self
            .ports
            .session_relaunched
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let provider = crate::DESCRIPTOR.provider_id();
        let legs = if is_recorded {
            listener.open_relaunch_binding(session_id, provider, binding_id)
        } else {
            listener.open_relaunch_legs(session_id, provider, binding_id)
        };
        legs.await.map_err(DriverError::Internal)
    }

    /// Wakes a sleeping session through `resume`, under a binding the session directory opens
    /// first, and hands the directory the result, so it records the binding, and answers `Awake`
    /// once a process is up, or `Asleep` where the resume started none since every run in progress
    /// waits on the person, is pausing, or stops. Fails with the resume's failure, which the
    /// directory records too, and as the record fails.
    pub(crate) async fn wake(
        &self,
        resume: ResumeSessionParams,
    ) -> Result<SessionSleepState, DriverError> {
        let session_id = resume.session_id;
        let answer = self
            .resume(Some(resume), true, ClaudeResumedConversation::Kept)
            .await?;
        let woken = match &answer.result {
            DriverResumeResult::Resumed { .. } => Ok(SessionSleepState::Awake),
            DriverResumeResult::Deferred { .. } => Ok(SessionSleepState::Asleep),
            DriverResumeResult::Failed {
                failure,
                provider_failure_detail,
                ..
            } => Err(failed_resume_error(
                failure,
                provider_failure_detail.as_ref(),
            )),
        };
        self.record_relaunch(session_id, answer).await?;
        woken
    }

    /// Hands the session directory a relaunch's answer, so it records the binding or the failure; a
    /// process the relaunch started whose binding was not recorded is ended, so none runs under a
    /// binding with no row.
    pub(crate) async fn record_relaunch(
        &self,
        session_id: SessionId,
        answer: ClaudeResumeAnswer,
    ) -> Result<(), DriverError> {
        let recorded = self.report_relaunch(session_id, answer.result).await;
        if recorded.is_err()
            && answer.has_started_process
            && let ClaudeCloseStart::Closing(close) = self.slots.begin_close(session_id)
        {
            close.retire_for_bring_up(&self.routes, &self.ports).await;
        }
        recorded
    }

    /// Hands the session directory the relaunch's result, so it records the binding or the failure.
    pub(super) async fn report_relaunch(
        &self,
        session_id: SessionId,
        result: DriverResumeResult,
    ) -> Result<(), DriverError> {
        let listener = self
            .ports
            .session_relaunched
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        listener
            .session_relaunched(session_id, crate::DESCRIPTOR.provider_id(), result)
            .await
            .map_err(DriverError::Internal)
    }
}

// A relaunch that failed for the daemon's reason `failure` before any process started, which the
// run needs recovered.
fn relaunch_failure(failure: &str) -> ClaudeResumeAnswer {
    relaunch_answer(DriverResumeResult::Failed {
        carried_continue: None,
        recovery_condition: RecoveryCondition::RecoveryNeeded,
        failure: failure.to_owned(),
        provider_failure_detail: None,
    })
}

// A relaunch that failed with `error` before any process started, which the run needs recovered.
fn relaunch_failure_with(error: &(dyn Error + 'static)) -> ClaudeResumeAnswer {
    relaunch_answer(failed_resume(RecoveryCondition::RecoveryNeeded, error))
}

// The answer of a relaunch that started no process, with `result`.
fn relaunch_answer(result: DriverResumeResult) -> ClaudeResumeAnswer {
    ClaudeResumeAnswer {
        result,
        has_started_process: false,
        has_process_ended: false,
        live_turn_to_continue: None,
    }
}

/// The resume that brings `live` back on the legs and level it ran at, the person's later moves
/// included, under the account it runs on now, in the home that holds its conversation, asking for
/// the callback tools and Settings rows its process was asked for, which the session's own advisor
/// and style still override, under a binding minted for it. An independent agent
/// keeps its status sink. The session directory supplies a new one for a lead. Returns `None`
/// when the model it moved to has no name a resume carries.
pub(crate) fn compose_claude_relaunch(live: &LiveClaudeSession) -> Option<ResumeSessionParams> {
    let settings = lock(&live.settings).clone();
    let legs = &live.spawn_bound_legs;
    Some(ResumeSessionParams {
        planning_transcript: legs.planning_transcript.clone(),
        admission: None,
        session_id: live.session_id,
        binding_id: mint_runtime_binding_id(),
        agent_id: live.agent_id,
        resume_handle: live.provider_session_id.clone(),
        // The model it runs on now, which a session-long switch by Claude Code may have moved.
        model: FreeFormText::new(settings.running_model).ok()?,
        // Claude Code's model id names its window, so the driver keeps no figure of its own.
        larger_window: None,
        // The home its process wrote the conversation into, whichever account it runs on now.
        runtime_metadata: legs.conversation_home_record(),
        mode: settings.session_mode,
        execution_posture: settings.execution_posture,
        output_speed: settings
            .applied_output_speed
            .and_then(|level| FreeFormText::new(level).ok()),
        effort: settings.effort,
        options: relaunch_claude_options(settings.ultracode_requested),
        row_values: live.requested_spawn.row_values.clone(),
        callback_tools: live.requested_spawn.callback_tools.clone(),
        agent_pack: live
            .launch_held
            .next_agent_pack(&live.requested_spawn.agent_pack),
        agent_settings: legs.agent_settings.clone(),
        subagent_policy: live
            .launch_held
            .next_subagent_policy(legs.subagent_policy.as_ref()),
        auto_compact_percent: settings.compaction.setting,
        tool_servers: Some(legs.tool_servers.clone()),
        output_schema: legs.output_schema.clone(),
        provider_account_id: live.admitted_provider_account_id(),
        on_mcp_server_status: legs
            .agent
            .as_ref()
            .and(legs.on_mcp_server_status.as_ref())
            .cloned(),
        // This daemon's idle sleep still holds the session's jobs across the relaunch.
        kept_schedules: Vec::new(),
        // A relaunch the driver takes itself names no runs for the daemon to settle.
        live_runs: Vec::new(),
        held_run_continue: None,
    })
}
