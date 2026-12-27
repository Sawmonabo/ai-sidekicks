//! Session tools share the directory, queue and controls used by the local clients.

use std::sync::Arc;

use sidekicks_agent::tools::session::SessionReference;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::UNTITLED_PROJECT_NAME;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::changes::SessionChanges;
use sidekicks_session::create::fork::SessionForks;
use sidekicks_session::groups::service::SessionGroupService;
use sidekicks_session::links::service::SessionLinkService;
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_session::tags::SessionTagService;

use crate::agent_tools::executor::SessionToolExecutor;
use crate::agent_tools::{AgentToolError, settle_action};
use crate::orchestration::session_directory::{
    CallerReference, SessionDirectoryEntry, SessionDirectoryListing, resolve_session_reference,
};
use crate::orchestration::session_messages::SessionMessageService;

mod ask;
mod group;
pub(crate) mod list;
pub(crate) mod options;
pub(crate) mod read;
pub(crate) mod remote;
pub(crate) mod search;
mod send;
mod start;
mod transcript;
mod update;
mod wait;

/// Services shared with the local session controls and with the providers.
pub(crate) struct SessionActions {
    /// Binds an existing worktree to a session.
    pub(crate) folders: Arc<sidekicks_session::working_folder::SessionWorkingFolders>,
    /// Background questions held for the calling session.
    pub(crate) tasks: crate::agent_tools::tasks::BackgroundTasks,
    /// Starts and copies sessions.
    pub(crate) forks: Arc<SessionForks>,
    /// Organizes sessions within a project.
    pub(crate) groups: Arc<SessionGroupService>,
    /// Renames, archives and pins sessions.
    pub(crate) changes: Arc<SessionChanges>,
    /// Edits tags.
    pub(crate) tags: Arc<SessionTagService>,
    /// Links sessions at the person's request.
    pub(crate) links: Arc<SessionLinkService>,
    /// Reads resume material for a side question.
    pub(crate) providers: Arc<ProviderSessions>,
    /// Holds a copy on its source binding while it answers.
    pub(crate) cursors: Arc<RunBindingCursors>,
    /// The sender, waits and reminder service.
    pub(crate) messages: Arc<SessionMessageService>,
}

type ToolResult<T = String> = Result<T, AgentToolError>;

/// A local entry can use this computer's readers. A peer choice retains the
/// connection and the exact conversation selected by its owner.
#[derive(Clone, Copy)]
enum Selected<'local, 'peer> {
    Local(&'local SessionDirectoryEntry),
    Peer(&'peer remote::discovery::Choice),
}

impl SessionDirectoryListing {
    fn select<'local, 'peer>(
        &'local self,
        reports: &'peer remote::Reports,
        caller: &SessionId,
        reference: &SessionReference,
        policy: CallerReference,
    ) -> ToolResult<Selected<'local, 'peer>> {
        if !policy.names_caller(reference.as_str())
            && let Some(choice) = reports.resolve(self, reference)?
        {
            return Ok(Selected::Peer(choice));
        }
        self.resolve(caller, reference, policy).map(Selected::Local)
    }

    fn resolve(
        &self,
        caller: &SessionId,
        reference: &SessionReference,
        policy: CallerReference,
    ) -> ToolResult<&SessionDirectoryEntry> {
        resolve_session_reference(&self.entries, &self.unread, caller, reference, policy)
            .map_err(AgentToolError::Refused)
    }

    fn sender_label(&self, call: &CallbackToolInvocation) -> String {
        let Some(sender) = self.caller(call) else {
            return UNTITLED_PROJECT_NAME.to_owned();
        };
        if call.terminal.is_some() {
            self.labels(&remote::Reports::default())
                .label(Selected::Local(sender).title())
        } else {
            sender.label().to_owned()
        }
    }

    fn caller(&self, call: &CallbackToolInvocation) -> Option<&SessionDirectoryEntry> {
        self.entries
            .iter()
            .find(|entry| entry.identifies(&call.session_id))
    }
}

impl SessionDirectoryEntry {
    fn session_id(&self) -> ToolResult<SessionId> {
        self.recipient().ok_or_else(|| {
            AgentToolError::Refused("The receiving conversation has no verified owner.".into())
        })
    }

    fn hosted_id(&self) -> ToolResult<SessionId> {
        if !self.has_record {
            return Err(AgentToolError::Refused(format!(
                "{} runs in a terminal and has no session record here.",
                self.label()
            )));
        }
        SessionId::new(&self.id).map_err(AgentToolError::failed)
    }
}

// A tool can wait for a target after its approval. Use the same grant for
// the sender's level, never the session lead's stored preference.
pub(super) fn acting_level(call: &CallbackToolInvocation) -> ToolResult<PermissionLevel> {
    call.acting_level()
        .ok_or_else(|| AgentToolError::Denied(CallbackToolStanding::REFUSAL.into()))
}

impl SessionToolExecutor {
    async fn stored_level(&self, session: SessionId) -> ToolResult<PermissionLevel> {
        self.actions
            .messages
            .level(session)
            .await
            .map_err(AgentToolError::failed)
    }
}

fn tool_error(error: impl Into<HandlerError>) -> AgentToolError {
    match error.into() {
        HandlerError::Refused(refusal) => AgentToolError::Refused(refusal.message),
        HandlerError::Internal(error) => AgentToolError::Failed(error),
        HandlerError::Canceled => AgentToolError::Refused("The call was canceled.".to_owned()),
    }
}
