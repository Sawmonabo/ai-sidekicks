//! The relaunch of a Claude Code session the driver brings back itself: the resume it composes
//! from the ended process, the resume through the establishment, a sleeping session's wake, and the
//! answer handed to the session directory.

use std::error::Error;

use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::{DriverError, bound_failure_detail};
use sidekicks_provider::driver::error_causes::UNSPECIFIED_PROVIDER_FAILURE_DETAIL;
use sidekicks_provider::driver::idle_sleep::SessionSleepState;
use sidekicks_provider::driver::session_control::{DriverResumeResult, ResumeSessionParams};
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;

use super::ClaudeSessionRestarts;
use crate::session::conversation_home::claude_conversation_home_metadata;
use crate::session::establishment::ClaudeResumeAnswer;
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::slots::ClaudeCloseStart;
use crate::session::state::LiveClaudeSession;
use crate::session::ultracode::relaunch_claude_options;
use crate::spawn::environment::claude_config_folder;

impl ClaudeSessionRestarts {
    /// Resumes through the establishment, which is gone only once the driver is, under a binding
    /// the session directory opened first where `is_recorded`, so what the resumed process delivers
    /// at once is taken; the process reports its MCP servers on the status sink the directory
    /// answered for that binding, or, where the session keeps its binding, answered with no cursor
    /// opened. A binding that cannot be opened, or legs that cannot be answered, fail the relaunch
    /// with no resume. The fresh process starts the conversation as `conversation` says.
    pub(crate) async fn resume(
        &self,
        params: Option<ResumeSessionParams>,
        is_recorded: bool,
        conversation: ClaudeResumedConversation,
    ) -> ClaudeResumeAnswer {
        let Some(mut params) = params else {
            return relaunch_failure(
                "The model the session ran on has no name the relaunch can carry.",
            );
        };
        let Some(establishment) = self.establishment.upgrade() else {
            return relaunch_failure("The Claude Code driver has stopped.");
        };
        match self
            .open_relaunch_legs(params.session_id, params.binding_id.clone(), is_recorded)
            .await
        {
            Ok(legs) => params.on_mcp_server_status = legs.on_mcp_server_status,
            Err(error) => {
                return relaunch_failure(&describe_error(&error as &(dyn Error + 'static)));
            }
        }
        establishment
            .resume(params, conversation)
            .await
            .unwrap_or_else(|error| {
                relaunch_failure(&describe_error(&error as &(dyn Error + 'static)))
            })
    }

    // Has the session directory answer the function legs of `binding_id`, the relaunch's binding,
    // opening its cursor first where `is_recorded`.
    async fn open_relaunch_legs(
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
        let legs = if is_recorded {
            listener.open_relaunch_binding(session_id, binding_id)
        } else {
            listener.open_relaunch_legs(session_id, binding_id)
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
            .await;
        let woken = match &answer.result {
            DriverResumeResult::Resumed { .. } => Ok(SessionSleepState::Awake),
            DriverResumeResult::Deferred { .. } => Ok(SessionSleepState::Asleep),
            DriverResumeResult::Failed {
                provider_failure_detail,
                ..
            } => Err(DriverError::Internal(
                provider_failure_detail.as_str().into(),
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
            .session_relaunched(session_id, result)
            .await
            .map_err(DriverError::Internal)
    }
}

// A relaunch that failed for `detail` before any process started, which the run needs recovered.
fn relaunch_failure(detail: &str) -> ClaudeResumeAnswer {
    ClaudeResumeAnswer {
        result: DriverResumeResult::Failed {
            recovery_condition: RecoveryCondition::RecoveryNeeded,
            provider_failure_detail: bound_failure_detail(
                detail,
                UNSPECIFIED_PROVIDER_FAILURE_DETAIL.clone(),
            ),
        },
        has_started_process: false,
        has_process_ended: false,
        live_turn_to_continue: None,
    }
}

/// The resume that brings `live` back on the legs and level it ran at, the person's later moves
/// included, under the account it runs on now, in the home that holds its conversation, asking for
/// the callback tools and Settings rows its process was asked for, which the session's own advisor
/// and style still override, under a binding minted for it. It carries no status sink: the ended
/// process's leg ends with it, and the relaunch hands in the one the session directory answers
/// for the new binding. `None` when the model it moved to has no name a resume carries.
pub(crate) fn compose_claude_relaunch(live: &LiveClaudeSession) -> Option<ResumeSessionParams> {
    let settings = lock(&live.settings).clone();
    let legs = &live.spawn_bound_legs;
    Some(ResumeSessionParams {
        session_id: live.session_id,
        binding_id: mint_runtime_binding_id(),
        agent_id: live.agent_id,
        resume_handle: live.provider_session_id.clone(),
        // The model it runs on now, which a session-long switch by Claude Code may have moved.
        model: FreeFormText::new(settings.running_model).ok()?,
        // Claude Code's model id names its window, so the driver keeps no figure of its own.
        larger_window: None,
        // The home its process wrote the conversation into, whichever account it runs on now.
        runtime_metadata: claude_config_folder(&legs.spawn_environment, PathRules::NATIVE)
            .map_or_default(|home| claude_conversation_home_metadata(&home)),
        mode: settings.session_mode,
        execution_posture: settings.execution_posture,
        output_speed: settings
            .applied_output_speed
            .and_then(|level| FreeFormText::new(level).ok()),
        // Claude Code's start sends no effort to its process, so its relaunch carries none.
        effort: None,
        options: relaunch_claude_options(settings.ultracode_requested),
        row_values: live.requested_spawn.row_values.clone(),
        callback_tools: live.requested_spawn.callback_tools.clone(),
        subagent_policy: legs.subagent_policy.clone(),
        auto_compact_percent: legs.auto_compact_percent,
        tool_servers: Some(legs.tool_servers.clone()),
        output_schema: legs.output_schema.clone(),
        provider_account_id: live.admitted_provider_account_id(),
        on_mcp_server_status: None,
        // This daemon's idle sleep still holds the session's jobs across the relaunch.
        kept_schedules: Vec::new(),
        // A relaunch the driver takes itself names no runs for the daemon to settle.
        live_runs: Vec::new(),
        held_run_continue: None,
    })
}
