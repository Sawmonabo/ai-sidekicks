//! A stopped conversation's rename, asked of Claude Code itself: one short process resumes the
//! conversation in the home and folder it was written in, saving on and the person's hooks off, and
//! is sent `initialize`, then `rename_session`, so the trim, the refusal and every title record
//! written are Claude Code's own. It is closed once it answers, and stopped however the rename
//! ends.

use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio::time::timeout;

use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionUnavailableReason, ClaudeUnansweredCause,
};
use crate::session::process::ClaudeProcessEnd;
use crate::session::restart::ended_process::{ClaudeEndedConversation, claude_process_exit_of};
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeControlSubtype, ClaudeTitleSource,
};
use crate::spawn::arguments::CLAUDE_NO_MCP_SERVERS;
use crate::spawn::launch::control_only::{CLAUDE_SHORT_PROCESS_ARGUMENTS, ClaudeShortProcess};
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};

/// Renames `conversation` to `title` through Claude Code's own `rename_session`, on one process
/// that resumes it, its `initialize` and the rename answered within the request deadline. Fails as
/// the start does, with Claude Code's refusal of the rename, with the words the process left where
/// it ended before answering (a resume it refused among them), and with `Unanswered` past the
/// deadline.
pub(crate) async fn rename_claude_conversation(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    has_managed_mcp_file: bool,
    conversation: ClaudeEndedConversation,
    title: String,
) -> Result<(), ClaudeLaunchError> {
    let ClaudeEndedConversation {
        provider_session_id,
        working_directory,
        ..
    } = conversation;
    let short = ClaudeShortProcess::resume(
        launcher,
        executable,
        compose_claude_rename_arguments(has_managed_mcp_file),
        working_directory,
        provider_session_id.clone(),
        conversation.payer.launch_token(),
    )
    .await?;
    let rename = async {
        short.initialize().await?;
        short
            .process
            .send_control_request(ClaudeControlRequest::RenameSession {
                title,
                source: ClaudeTitleSource::Host,
                session_id: provider_session_id,
            })
            .await
    };
    let renamed = timeout(CLAUDE_REQUEST_DEADLINE, rename).await;
    match renamed {
        Ok(Ok(_answer)) => {
            short.close().await;
            Ok(())
        }
        Ok(Err(error @ ClaudeSessionError::ControlRequestRefused { .. })) => {
            short.close().await;
            Err(error.into())
        }
        Ok(Err(error)) => {
            short.process.terminate().await;
            if is_ended_before_answering(&error) {
                Err(compose_process_end_failure(&short.process.exited().await).into())
            } else {
                Err(error.into())
            }
        }
        Err(_elapsed) => {
            short.process.terminate().await;
            Err(ClaudeSessionError::Unanswered {
                subtype: ClaudeControlSubtype::RenameSession,
                cause: ClaudeUnansweredCause::Deadline,
            }
            .into())
        }
    }
}

// The rename's command line before its resume: a short process with saving on, so the titles
// Claude Code writes are kept, loading no MCP file of the person's unless an administrator's MCP
// file is present, under which the flag makes Claude Code exit at start.
fn compose_claude_rename_arguments(has_managed_mcp_file: bool) -> Vec<String> {
    let mut arguments: Vec<String> = CLAUDE_SHORT_PROCESS_ARGUMENTS
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !has_managed_mcp_file {
        arguments.push(CLAUDE_NO_MCP_SERVERS.to_owned());
    }
    arguments
}

// Whether `error` says the process ended before it answered, so the words it left say why.
fn is_ended_before_answering(error: &ClaudeSessionError) -> bool {
    matches!(
        error,
        ClaudeSessionError::Unavailable {
            reason: ClaudeSessionUnavailableReason::ProcessExited,
            ..
        } | ClaudeSessionError::InputUnwritable(_)
            | ClaudeSessionError::Unanswered {
                cause: ClaudeUnansweredCause::ProcessExited | ClaudeUnansweredCause::WriteCut,
                ..
            }
    )
}

// The failure of a process that ended before it answered, in the words its error output left; an
// end no wait read left none.
fn compose_process_end_failure(end: &ClaudeProcessEnd) -> ClaudeSessionError {
    let output_tail = claude_process_exit_of(end).map(|exit| match exit {
        ProcessExit::Code(exit) => exit.output_tail,
        ProcessExit::Signal(exit) => exit.output_tail,
        ProcessExit::Silent(exit) => exit.output_tail,
    });
    ClaudeSessionError::Unavailable {
        reason: ClaudeSessionUnavailableReason::ProcessExited,
        detail: output_tail.map(FreeFormText::into_string),
        session_id: None,
        run_id: None,
    }
}
