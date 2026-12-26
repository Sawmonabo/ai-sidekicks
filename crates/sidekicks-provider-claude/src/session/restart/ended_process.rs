//! What a Claude Code process leaves when it ends: the conversation it wrote and the exit it
//! crosses the wire with.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_provider::wsl::GuestHome;

use crate::account::ClaudeSessionAccount;
use crate::session::process::ClaudeProcessEnd;
use crate::session::state::LiveClaudeSession;

/// The conversation an ended process wrote, where its file is found again.
#[derive(Clone)]
pub(crate) struct ClaudeEndedConversation {
    /// The original sign-in folders named by the saved process environment.
    pub(crate) payer: ClaudeSessionAccount,
    /// Where the process ran and its files remain after shutdown.
    pub(crate) guest: Option<Arc<GuestHome>>,
    /// Claude Code's id of the conversation.
    pub(crate) provider_session_id: String,
    /// The environment the process ran in, which names its Claude Code home.
    pub(crate) spawn_environment: Vec<(String, String)>,
    /// The folder the process ran in, where a resume finds the conversation again.
    pub(crate) working_directory: PathBuf,
}

/// Where the file of the conversation `live`'s process wrote is found again.
pub(crate) fn ended_conversation_of(live: &LiveClaudeSession) -> ClaudeEndedConversation {
    ClaudeEndedConversation {
        payer: live.spawn_bound_legs.payer.clone(),
        guest: live.spawn_bound_legs.guest.clone(),
        provider_session_id: live.provider_session_id.clone(),
        spawn_environment: live.spawn_bound_legs.spawn_environment.clone(),
        working_directory: live.spawn_bound_legs.working_directory.clone(),
    }
}

/// The exit a process's end crosses the wire with; `None` for an end no wait read, which is
/// logged, since the process is gone with no code, signal or last lines anyone read.
pub(crate) fn claude_process_exit_of(end: &ClaudeProcessEnd) -> Option<ProcessExit> {
    match end {
        Ok(exit) => Some(exit.clone()),
        Err(error) => {
            tracing::warn!(
                error = &**error as &(dyn Error + 'static),
                "a Claude Code process ended with an end no wait read"
            );
            None
        }
    }
}
