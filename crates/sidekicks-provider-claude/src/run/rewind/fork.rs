//! The undo's cut Claude Code refuses in place for a message it no longer holds, a point before its
//! last compaction or a cut whose reply was lost, made once the person agreed to the restart: the
//! session's process is stopped, its conversation forked up to the entry
//! before the message, and Claude Code restarted on the fork, marked a copy, under a binding the
//! daemon records after its fence; a cut before the conversation's first message starts a new
//! conversation instead, since nothing is left to keep. Every check that can refuse runs before
//! the stop. A failure after it resumes the source conversation.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::{RedactedError, sanitize_failure_reason};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::rewind::{ForkedBinding, RewindConversationResult};
use sidekicks_provider::driver::session_control::DriverResumeResult;
use sidekicks_std::error_description::describe_error;
use tokio::sync::watch;

use super::ClaudeConversationCuts;
use crate::delivery::stream::ClaudeSessionStream;
use crate::session::conversation_file::copy::{Cut, PendingCopy};
use crate::session::conversation_file::cut_rows::{FILE_GONE, MESSAGE_MISSING};
use crate::session::conversation_file::find_claude_conversation_file;
use crate::session::conversation_file::forks::{
    ClaudeForkPoint, read_claude_fork_point, resolve_claude_message,
};
use crate::session::conversation_file::title::read_claude_title;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::ClaudeResumeAnswer;
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::restart::relaunch::compose_claude_relaunch;
use crate::session::restart::{ClaudeRelaunchMark, ClaudeSessionRestarts};
use crate::session::state::LiveClaudeSession;

/// The restart owner and the original location needed for a protected conversation cut.
#[derive(Clone, Copy)]
pub(crate) struct ClaudeForkRestart<'driver> {
    /// Stops the session's process and resumes it on the fork, or on its source.
    pub(crate) restarts: &'driver ClaudeSessionRestarts,
    /// Authorizes a copy on the conversation's original disk.
    pub(crate) sources: &'driver ClaudeSpawnSources,
}

// What the checks before the stop found: where the restart lands, a fork with everything it runs
// on, or a new conversation for a cut before the first message.
enum ClaudeRestartPlan {
    Fork(Box<PendingCopy>),
    NewConversation,
}

// Only these failures can occur before the source process stops.
enum ForkRefusal {
    FileGone,
    MessageMissing,
    UnknownHome,
    Read(io::Error),
    Publish(DriverError),
}

impl From<io::Error> for ForkRefusal {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::FileGone
        } else {
            Self::Read(error)
        }
    }
}

impl ClaudeConversationCuts {
    /// Cuts the conversation of `live` before the person's message `target_message_id` by a fork
    /// restarted as a copy, the cut in place having been refused for a message Claude Code no
    /// longer holds. Answers `Applied` with the fork's binding only once the restarted process is
    /// up. Reports a missing message or file before stopping anything, and resumes the source
    /// conversation after a failure past the stop.
    pub(super) async fn cut_by_fork(
        &self,
        live: &Arc<LiveClaudeSession>,
        target_message_id: &str,
        stream: Option<&ClaudeSessionStream>,
        settled_run: Option<RunId>,
        restart: ClaudeForkRestart<'_>,
        fence: &watch::Receiver<bool>,
    ) -> RewindConversationResult {
        let plan = match plan_fork(live, target_message_id, restart).await {
            Ok(plan) => plan,
            Err(ForkRefusal::FileGone) => return RewindConversationResult::FileGone(FILE_GONE),
            Err(ForkRefusal::MessageMissing) => {
                return RewindConversationResult::MessageMissing(MESSAGE_MISSING);
            }
            Err(ForkRefusal::UnknownHome) => {
                return undo_fallback("the conversation's home is unknown");
            }
            Err(ForkRefusal::Read(error)) => return undo_fallback(&describe_error(&error)),
            Err(ForkRefusal::Publish(error)) => return undo_fallback(&describe_error(&error)),
        };
        // Composed before anything stops, so a model no resume can name stops nothing.
        let (Some(source_relaunch), Some(mut fork_relaunch)) =
            (compose_claude_relaunch(live), compose_claude_relaunch(live))
        else {
            return undo_fallback("the model the session runs on has no name a restart can carry");
        };
        let Some(close) = restart.restarts.begin_own_close(live) else {
            return undo_fallback("the session's process is closing or restarting already");
        };
        let session_id = live.session_id;
        let relaunching = restart.restarts.mark_relaunching(session_id);
        let untaken = self.lock_prompts().untaken_for_session(session_id);
        // Ended while the old stream exists, so its end is committed in order behind its frames.
        let held_lead = self.hold_lead_turn_end(session_id, stream, settled_run);
        self.settle_landed_cut(live, stream, held_lead).await;
        restart.restarts.keep_ended_conversation(live);
        // Stopped as the system stops a child, never by closing its input, which would have it take
        // a waiting message into a turn first.
        close
            .retire_terminated_for_bring_up(&self.routes, &restart.restarts.ports)
            .await;
        give_back_untaken(restart.restarts, session_id, &untaken);
        let conversation = match &plan {
            ClaudeRestartPlan::Fork(copy) => {
                fork_relaunch.resume_handle = copy.native();
                ClaudeResumedConversation::Copy(fence.clone())
            }
            ClaudeRestartPlan::NewConversation => {
                fork_relaunch.resume_handle = mint_uuid_v7().to_string();
                ClaudeResumedConversation::New(fence.clone())
            }
        };
        let answer = restart
            .restarts
            .resume(Some(fork_relaunch), false, conversation)
            .await;
        let failure = match fork_binding(answer) {
            Ok(mut fork) => {
                if let ClaudeRestartPlan::Fork(mut copy) = plan {
                    fork.prompts = copy.take_prompts();
                    copy.after_binding(fence.clone());
                }
                return RewindConversationResult::Applied { fork: Some(fork) };
            }
            Err(failure) => {
                if let ClaudeRestartPlan::Fork(copy) = plan
                    && let Err(error) = copy.finish(false).await
                {
                    tracing::warn!(error = %RedactedError::new(&error), "the unused Claude fork could not be retired");
                }
                failure
            }
        };
        let resumed = restart
            .restarts
            .resume(Some(source_relaunch), true, ClaudeResumedConversation::Kept)
            .await;
        record_source_resume(restart.restarts, session_id, resumed, relaunching).await;
        undo_fallback(&failure)
    }
}

// Validate and publish before stopping. The binding fence still owns the copy.
async fn plan_fork(
    live: &LiveClaudeSession,
    target_message_id: &str,
    restart: ClaudeForkRestart<'_>,
) -> Result<ClaudeRestartPlan, ForkRefusal> {
    let config_folder = live
        .spawn_bound_legs
        .host_config_folder()
        .ok_or(ForkRefusal::UnknownHome)?;
    let conversation_id = &live.provider_session_id;
    let source = find_claude_conversation_file(&config_folder, conversation_id)
        .await?
        .ok_or(ForkRefusal::FileGone)?;
    let entry = resolve_claude_message(&config_folder, conversation_id, target_message_id, None)
        .await?
        .ok_or(ForkRefusal::MessageMissing)?;
    let entry_id = match read_claude_fork_point(&source, &entry.uuid).await? {
        ClaudeForkPoint::After(entry_id) => entry_id,
        ClaudeForkPoint::AtStart => return Ok(ClaudeRestartPlan::NewConversation),
        ClaudeForkPoint::EntryMissing => {
            return Err(ForkRefusal::MessageMissing);
        }
    };
    let home = live
        .spawn_bound_legs
        .config_folder()
        .ok_or(ForkRefusal::UnknownHome)?;
    let title = read_claude_title(&source, Some(&entry.uuid))
        .await?
        .ok_or(ForkRefusal::MessageMissing)?;
    let pending = PendingCopy::publish(
        restart.sources,
        live.spawn_bound_legs.guest.clone(),
        home,
        conversation_id.clone(),
        Cut::Entry(entry_id),
        title,
    )
    .await
    .map_err(ForkRefusal::Publish)?;
    Ok(ClaudeRestartPlan::Fork(Box::new(pending)))
}

// Hands the queue back each message the stopped process had not taken, oldest first; the undo's
// hold keeps them until its release hands them to the restarted process.
fn give_back_untaken(restarts: &ClaudeSessionRestarts, session_id: SessionId, untaken: &[String]) {
    let Some(listener) = restarts.ports.message_given_back.port() else {
        return;
    };
    for message_id in untaken {
        listener.message_given_back(session_id, message_id);
    }
}

// The binding is published only after the restarted process answers.
fn fork_binding(answer: Result<ClaudeResumeAnswer, DriverError>) -> Result<ForkedBinding, String> {
    let answer = answer.map_err(|error| describe_error(&error))?;
    match answer.result {
        DriverResumeResult::Resumed {
            binding_id,
            resume_handle,
            spawned_version,
            ..
        } => Ok(ForkedBinding {
            binding_id,
            resume_handle,
            prompts: BTreeMap::default(),
            spawned_version,
        }),
        DriverResumeResult::Failed {
            failure,
            provider_failure_detail,
            ..
        } => Err(provider_failure_detail.map_or(failure, FreeFormText::into_string)),
        DriverResumeResult::Deferred { .. } => {
            Err("the restart on the fork started no process".to_owned())
        }
    }
}

// Record the recovery of the original conversation after the fork failed.
async fn record_source_resume(
    restarts: &ClaudeSessionRestarts,
    session_id: SessionId,
    resumed: Result<ClaudeResumeAnswer, DriverError>,
    relaunching: ClaudeRelaunchMark,
) {
    let answer = match resumed {
        Ok(answer) => answer,
        Err(error) => {
            drop(relaunching);
            restarts.report_gone(session_id);
            tracing::warn!(%session_id, error = %RedactedError::new(&error), "Claude could not resume the source after a failed fork");
            return;
        }
    };
    if !matches!(answer.result, DriverResumeResult::Resumed { .. }) {
        // Let go first, so the session reads down once the resume failed.
        drop(relaunching);
        restarts.report_gone(session_id);
    }
    if let Err(error) = restarts.record_relaunch(session_id, answer).await {
        record_unheard_claude_failure(
            DriverDiagnosticKind::ProcessReportFailed,
            session_id,
            "the record of a resume after a failed fork",
            &RedactedError::new(&error),
        );
    }
}

// The undo's fallback where the restart did not land, before the stop or after it, naming why.
fn undo_fallback(cause: &str) -> RewindConversationResult {
    let cause = sanitize_failure_reason(cause, PROVIDER_FAILURE_DETAIL_MAX_LEN);
    RewindConversationResult::Degraded {
        fallback_action: Some(format!("fork-restart-failed: {cause}")),
    }
}

#[cfg(test)]
mod tests;
