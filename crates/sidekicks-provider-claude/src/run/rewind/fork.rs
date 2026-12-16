//! The undo's cut Claude Code refuses in place for a message it no longer holds, a point before its
//! last compaction or a cut whose reply was lost, made once the person agreed to the restart: the
//! session's process is stopped, its conversation forked through the Agent SDK up to the entry
//! before the message, and Claude Code restarted on the fork, marked a copy, under a binding the
//! daemon records after its fence; a cut before the conversation's first message starts a new
//! conversation instead, since nothing is left to keep. Every check that can refuse runs before
//! the stop. A failure after it resumes the source conversation.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::rewind::{ForkedBinding, RewindConversationResult};
use sidekicks_provider::driver::session_control::{DriverResumeResult, ResumeSessionParams};
use sidekicks_std::error_description::describe_error;
use tokio::sync::watch;
use tokio::time::timeout;

use super::ClaudeConversationCuts;
use crate::agent_sdk::call::{AgentSdkReady, ClaudeAgentSdkCalls};
use crate::agent_sdk::fork::{ClaudeForkRequest, fork_claude_conversation};
use crate::delivery::stream::ClaudeSessionStream;
use crate::session::conversation_file::cut_rows::{FILE_GONE, MESSAGE_MISSING};
use crate::session::conversation_file::find_claude_conversation_file;
use crate::session::conversation_file::forks::{
    ClaudeForkPoint, read_claude_fork_point, resolve_claude_message,
};
use crate::session::conversation_file::title::read_claude_title;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::restart::relaunch::compose_claude_relaunch;
use crate::session::restart::{ClaudeRelaunchMark, ClaudeSessionRestarts};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::spawn::environment::claude_config_folder;

/// What a cut needs to restart Claude Code on a fork of its conversation: the session restarts,
/// the Agent SDK's calls and the spawner bun is started from.
#[derive(Clone, Copy)]
pub(crate) struct ClaudeForkRestart<'driver> {
    /// Stops the session's process and resumes it on the fork, or on its source.
    pub(crate) restarts: &'driver ClaudeSessionRestarts,
    /// bun and the SDK's file for the installed version, and the forks' work folders.
    pub(crate) agent_sdk: &'driver ClaudeAgentSdkCalls,
    /// The daemon's spawner.
    pub(crate) spawner: &'driver Spawner,
}

// What the checks before the stop found: where the restart lands, a fork with everything it runs
// on, or a new conversation for a cut before the first message.
enum ClaudeRestartPlan {
    Fork(ClaudeForkPlan),
    NewConversation,
}

// Everything a fork runs on.
struct ClaudeForkPlan {
    ready: AgentSdkReady,
    project_folder: PathBuf,
    source_bytes: u64,
    entry_id: String,
    title: String,
    work_folder: PathBuf,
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
            Err(refusal) => return refusal,
        };
        // Composed before anything stops, so a model no resume can name stops nothing.
        let (Some(source_relaunch), Some(fork_relaunch)) =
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
        let plan = match plan {
            ClaudeRestartPlan::Fork(plan) => plan,
            ClaudeRestartPlan::NewConversation => {
                let new_conversation = mint_uuid_v7().to_string();
                let failure = match restart_on(
                    restart.restarts,
                    fork_relaunch,
                    new_conversation,
                    ClaudeResumedConversation::New(fence.clone()),
                )
                .await
                {
                    Ok(fork) => return applied_on(fork),
                    Err(failure) => failure,
                };
                resume_source(restart.restarts, session_id, source_relaunch, relaunching).await;
                return undo_fallback(&failure);
            }
        };
        let project_folder = plan.project_folder.clone();
        let forked = fork_claude_conversation(
            restart.spawner,
            &plan.ready.bun,
            &plan.ready.module,
            ClaudeForkRequest {
                environment: live.spawn_bound_legs.spawn_environment.clone(),
                work_folder: plan.work_folder,
                project_folder: plan.project_folder,
                source_conversation_id: live.provider_session_id.clone(),
                entry_id: plan.entry_id,
                title: plan.title,
                source_bytes: plan.source_bytes,
            },
        )
        .await;
        let failure = match forked {
            Ok(fork_id) => match restart_on(
                restart.restarts,
                fork_relaunch,
                fork_id.clone(),
                ClaudeResumedConversation::Copy(fence.clone()),
            )
            .await
            {
                Ok(fork) => return applied_on(fork),
                Err(failure) => {
                    remove_unused_fork(&project_folder, &fork_id).await;
                    failure
                }
            },
            Err(error) => describe_error(&error),
        };
        resume_source(restart.restarts, session_id, source_relaunch, relaunching).await;
        undo_fallback(&failure)
    }
}

// Every check that can refuse the restart, run before anything stops: the target's entry and the
// point the fork keeps the conversation up to, a new conversation where the target is the first
// message, and for a fork the source's file, bun and the SDK's file for the installed version
// within a request's deadline, and the fork's work folder.
async fn plan_fork(
    live: &LiveClaudeSession,
    target_message_id: &str,
    restart: ClaudeForkRestart<'_>,
) -> Result<ClaudeRestartPlan, RewindConversationResult> {
    let config_folder =
        claude_config_folder(&live.spawn_bound_legs.spawn_environment, PathRules::NATIVE)
            .ok_or_else(|| undo_fallback("the conversation's home is unknown"))?;
    let conversation_id = &live.provider_session_id;
    let source = find_claude_conversation_file(&config_folder, conversation_id)
        .await
        .map_err(|error| source_failure(&error))?
        .ok_or(RewindConversationResult::FileGone(FILE_GONE))?;
    let entry = resolve_claude_message(&config_folder, conversation_id, target_message_id)
        .await
        .map_err(|error| source_failure(&error))?
        .ok_or(RewindConversationResult::MessageMissing(MESSAGE_MISSING))?;
    let entry_id = match read_claude_fork_point(&source, &entry.uuid)
        .await
        .map_err(|error| source_failure(&error))?
    {
        ClaudeForkPoint::After(entry_id) => entry_id,
        ClaudeForkPoint::AtStart => return Ok(ClaudeRestartPlan::NewConversation),
        ClaudeForkPoint::EntryMissing => {
            return Err(RewindConversationResult::MessageMissing(MESSAGE_MISSING));
        }
    };
    let project_folder = source
        .parent()
        .ok_or_else(|| undo_fallback("the conversation's file has no folder"))?
        .to_path_buf();
    let ready = timeout(CLAUDE_REQUEST_DEADLINE, restart.agent_sdk.ready())
        .await
        .map_err(|_elapsed| undo_fallback("bun or the Agent SDK was not ready in time"))?
        .map_err(|error| undo_fallback(&describe_error(&error)))?;
    let work_folder = restart
        .agent_sdk
        .fork_work_folder()
        .await
        .map_err(|error| undo_fallback(&describe_error(&error)))?;
    // The SDK may have taken time to arrive. Recheck the source before stopping the process.
    let source_bytes = tokio::fs::metadata(&source)
        .await
        .map_err(|error| source_failure(&error))?
        .len();
    let title = read_claude_title(&source, Some(&entry.uuid))
        .await
        .map_err(|error| source_failure(&error))?
        .ok_or(RewindConversationResult::MessageMissing(MESSAGE_MISSING))?;
    Ok(ClaudeRestartPlan::Fork(ClaudeForkPlan {
        ready,
        project_folder,
        source_bytes,
        entry_id,
        title,
        work_folder,
    }))
}

fn source_failure(error: &io::Error) -> RewindConversationResult {
    if error.kind() == io::ErrorKind::NotFound {
        RewindConversationResult::FileGone(FILE_GONE)
    } else {
        undo_fallback(&describe_error(error))
    }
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

// Restarts the session on conversation `conversation_id`, started as `conversation` says, under
// the binding `relaunch` minted, whose cursor and row the daemon opens and records after its
// fence; answers the new binding once the process is up, else why it did not come up.
async fn restart_on(
    restarts: &ClaudeSessionRestarts,
    mut relaunch: ResumeSessionParams,
    conversation_id: String,
    conversation: ClaudeResumedConversation,
) -> Result<ForkedBinding, String> {
    relaunch.resume_handle = conversation_id;
    let answer = restarts.resume(Some(relaunch), false, conversation).await;
    match answer.result {
        DriverResumeResult::Resumed {
            binding_id,
            resume_handle,
            spawned_version,
            ..
        } => Ok(ForkedBinding {
            binding_id,
            resume_handle,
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

// Resumes the session on its source conversation under a binding the session directory opens and
// records, after a step past the stop failed, so the session keeps a process.
async fn resume_source(
    restarts: &ClaudeSessionRestarts,
    session_id: SessionId,
    relaunch: ResumeSessionParams,
    relaunching: ClaudeRelaunchMark<'_>,
) {
    let answer = restarts
        .resume(Some(relaunch), true, ClaudeResumedConversation::Kept)
        .await;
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
            &error,
        );
    }
}

// Removes the fork's file the daemon placed beside its source, by its exact name, once no process
// runs on it, so no unused copy shows among the person's conversations; a failure is logged.
async fn remove_unused_fork(project_folder: &Path, fork_id: &str) {
    let file = project_folder.join(format!("{fork_id}.jsonl"));
    if let Err(error) = tokio::fs::remove_file(&file).await {
        tracing::error!(
            error = &error as &(dyn std::error::Error + 'static),
            file = %file.display(),
            "an unused fork's conversation file could not be removed"
        );
    }
}

// The cut applied on the restarted process's binding.
fn applied_on(fork: ForkedBinding) -> RewindConversationResult {
    RewindConversationResult::Applied { fork: Some(fork) }
}

// The undo's fallback where the restart did not land, before the stop or after it, naming why.
fn undo_fallback(cause: &str) -> RewindConversationResult {
    RewindConversationResult::Degraded {
        fallback_action: Some(format!("fork-restart-failed: {cause}")),
    }
}

#[cfg(test)]
mod tests;
