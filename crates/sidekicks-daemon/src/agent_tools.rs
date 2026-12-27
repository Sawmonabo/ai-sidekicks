//! The daemon's handlers for the agent tools it serves on its own tool server, each answering one
//! call with its result text for the calling model, the executor that runs each allowed call
//! through its handler, the record of each settled call, and the agent verbs' handles.

use std::error::Error;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackWrite};
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio_util::sync::CancellationToken;

pub(crate) mod activity;
pub(crate) mod bridge;
pub(crate) mod browser;
pub(crate) mod executor;
pub(crate) mod session;
pub(crate) mod shell;
pub(crate) mod tasks;
pub(crate) mod workflow;

/// Why an agent tool answered no result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentToolError {
    /// The original caller lost authority before the action started.
    #[error("{0}")]
    Denied(String),
    /// The call is refused, with the text the calling model reads.
    #[error("{0}")]
    Refused(String),
    /// A read the tool needs failed, which is a fault in the daemon.
    #[error(transparent)]
    Failed(Box<dyn Error + Send + Sync>),
}

impl AgentToolError {
    /// The failure of a read the tool needs.
    pub(crate) fn failed(error: impl Error + Send + Sync + 'static) -> Self {
        Self::Failed(Box::new(error))
    }
}

impl From<DatabaseReadError> for AgentToolError {
    fn from(error: DatabaseReadError) -> Self {
        Self::failed(error)
    }
}

impl From<rusqlite::Error> for AgentToolError {
    fn from(error: rusqlite::Error) -> Self {
        Self::failed(error)
    }
}

// Only this action survives a lost waiter. The store still refuses its first write
// on caller loss, including a terminal call with no hosted standing. Once admitted,
// the task owns the reservation through completion or cleanup, never the next step.
async fn settle_action<T, F>(
    call: &CallbackToolInvocation,
    submit: impl FnOnce(AppendCancellation) -> F + Send + 'static,
) -> Result<T, AgentToolError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, AgentToolError>> + Send + 'static,
{
    session::acting_level(call)?;
    let standing = call.standing.clone();
    settle(Some(call.session_id), move |abandoned| async move {
        let standing = standing.map(|standing| {
            let abandoned = abandoned.clone();
            standing.requiring(move || !abandoned.is_cancelled())
        });
        CallbackWrite::Action
            .submit(standing.as_ref(), |cancel| {
                submit(cancel.unwrap_or_else(|| abandoned.clone().into()))
            })
            .await
    })
    .await
}

// A peer owns no local calling session. Its own live grant joins this same
// cancellation boundary before making an irreversible change to the workspace.
async fn settle<T, F>(
    session: Option<SessionId>,
    submit: impl FnOnce(CancellationToken) -> F + Send + 'static,
) -> Result<T, AgentToolError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, AgentToolError>> + Send + 'static,
{
    let abandoned = CancellationToken::new();
    let _caller = abandoned.clone().drop_guard();
    tokio::spawn(async move {
        let result = submit(abandoned.clone()).await;
        if abandoned.is_cancelled()
            && let Err(error @ (AgentToolError::Failed(_) | AgentToolError::Refused(_))) = &result
        {
            tracing::error!(
                session_id = session.as_ref().map(tracing::field::display),
                error = error as &(dyn std::error::Error + 'static),
                "a tool action failed after its caller disconnected"
            );
        }
        result
    })
    .await
    .map_err(AgentToolError::failed)?
}
