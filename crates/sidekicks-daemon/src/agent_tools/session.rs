//! Session tools share the directory, queue and controls used by the local clients.

use std::sync::Arc;

use sidekicks_agent::tools::session::SessionReference;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolStanding, CallbackWrite,
};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::changes::SessionChanges;
use sidekicks_session::create::fork::SessionForks;
use sidekicks_session::groups::service::SessionGroupService;
use sidekicks_session::links::service::SessionLinkService;
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_session::tags::SessionTagService;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio_util::sync::CancellationToken;

use crate::agent_tools::AgentToolError;
use crate::agent_tools::executor::SessionToolExecutor;
use crate::orchestration::session_directory::{
    CallerReference, SessionDirectoryEntry, SessionDirectoryListing, resolve_session_reference,
};
use crate::orchestration::session_messages::SessionMessageService;

mod ask;
mod group;
pub(crate) mod list;
pub(crate) mod options;
pub(crate) mod read;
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

impl SessionDirectoryListing {
    fn resolve(
        &self,
        call: &CallbackToolInvocation,
        reference: &SessionReference,
        policy: CallerReference,
    ) -> ToolResult<&SessionDirectoryEntry> {
        resolve_session_reference(
            &self.entries,
            &self.unread,
            &call.session_id,
            reference,
            policy,
        )
        .map_err(AgentToolError::Refused)
    }

    fn caller(&self, call: &CallbackToolInvocation) -> Option<&SessionDirectoryEntry> {
        let id = call.session_id.to_string();
        self.entries.iter().find(|entry| {
            entry.id == id && entry.origin.is_typed_in_terminal() == call.terminal.is_some()
        })
    }

    fn provider(&self, call: &CallbackToolInvocation) -> ToolResult<ProviderId> {
        call.terminal
            .as_ref()
            .map(|terminal| terminal.provider.clone())
            .or_else(|| self.caller(call).map(|entry| entry.provider.clone()))
            .ok_or_else(|| AgentToolError::Refused("The calling session ended.".into()))
    }
}

impl SessionDirectoryEntry {
    fn label(&self) -> String {
        self.name
            .as_ref()
            .or(self.preview.as_ref())
            .unwrap_or(&self.id)
            .clone()
    }

    fn session_id(&self) -> ToolResult<SessionId> {
        SessionId::new(&self.id).map_err(AgentToolError::failed)
    }

    fn hosted_id(&self) -> ToolResult<SessionId> {
        if self.origin.is_typed_in_terminal() {
            return Err(AgentToolError::Refused(format!(
                "{} runs in a terminal and has no session record here.",
                self.label()
            )));
        }
        self.session_id()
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

// Only this action survives a lost waiter. The store still refuses its first write
// on caller loss, including a terminal call with no hosted standing. Once admitted,
// the task owns the reservation through completion or cleanup, never the next step.
async fn settle_action<T, F>(
    call: &CallbackToolInvocation,
    submit: impl FnOnce(AppendCancellation) -> F + Send + 'static,
) -> ToolResult<T>
where
    T: Send + 'static,
    F: Future<Output = ToolResult<T>> + Send + 'static,
{
    acting_level(call)?;
    let abandoned = CancellationToken::new();
    let _caller = abandoned.clone().drop_guard();
    let standing = call.standing.clone().map(|standing| {
        let abandoned = abandoned.clone();
        standing.requiring(move || !abandoned.is_cancelled())
    });
    let session = call.session_id;
    tokio::spawn(async move {
        let result = CallbackWrite::Action
            .submit(standing.as_ref(), |cancel| {
                submit(cancel.unwrap_or_else(|| abandoned.clone().into()))
            })
            .await;
        if abandoned.is_cancelled()
            && let Err(error @ (AgentToolError::Failed(_) | AgentToolError::Refused(_))) = &result
        {
            tracing::error!(
                session_id = %session,
                error = error as &(dyn std::error::Error + 'static),
                "a session tool action failed after its caller disconnected"
            );
        }
        result
    })
    .await
    .map_err(AgentToolError::failed)?
}

fn tool_error(error: impl Into<HandlerError>) -> AgentToolError {
    match error.into() {
        HandlerError::Refused(refusal) => AgentToolError::Refused(refusal.message),
        HandlerError::Internal(error) => AgentToolError::Failed(error),
        HandlerError::Canceled => AgentToolError::Refused("The call was canceled.".to_owned()),
    }
}
