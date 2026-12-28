//! A fork's refusal keeps the provider's or workspace's reason. Cleanup failures carry the
//! original failure so a refused birth is never reported as a successful copy.

use sidekicks_contracts::event::session::SessionEventReadError;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStoreError;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::HeldWorkEnd;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::events::projection::ProjectionContradiction;
use sidekicks_store::events::session::appender::{SessionEventAppendError, SessionEventDraftError};
use sidekicks_store::events::session::read::SessionLogReadError;
use sidekicks_workspace::git::process::GitError;
use sidekicks_workspace::git::worktree::creation::WorktreeCreationError;
use sidekicks_workspace::managed::service::ManagedWorkspaceError;
use sidekicks_workspace::working_folder::WorkingFolderReadError;

use crate::checkpoints::put_back::PutBackError;
use crate::create::SessionCreateError;
use crate::run::conversation_anchors::ConversationAnchorsReadError;
use crate::run::superseded::SupersededTurnsReadError;

/// Why a fork did not start, or its committed copy has yet to finish provisioning.
#[derive(Debug, thiserror::Error)]
pub enum ForkError {
    /// The request or its source is unavailable.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The source database could not be reached.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A stored row no longer reads.
    #[error(transparent)]
    Row(#[from] rusqlite::Error),
    /// The stored reply could not be read or written.
    #[error(transparent)]
    Reply(#[from] serde_json::Error),
    /// The provider rejected the copy.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The copied conversation could not be bound.
    #[error(transparent)]
    Binding(#[from] RuntimeBindingStoreError),
    /// The session failed to start.
    #[error(transparent)]
    Create(#[from] SessionCreateError),
    /// The parent has no readable folder.
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    /// The current commit could not be read.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The worktree could not be created.
    #[error(transparent)]
    Worktree(#[from] WorktreeCreationError),
    /// The chat's new folder could not be created or removed.
    #[error(transparent)]
    Managed(#[from] ManagedWorkspaceError),
    /// The undo preview could not read the checkpoint data.
    #[error(transparent)]
    Preview(#[from] PutBackError),
    /// A name or path did not read.
    #[error(transparent)]
    Text(#[from] TextError),
    /// The log could not be read.
    #[error(transparent)]
    Log(#[from] SessionLogReadError),
    /// The active prompts in the original conversation could not be identified.
    #[error(transparent)]
    Anchors(#[from] ConversationAnchorsReadError),
    /// An event did not read as its type.
    #[error(transparent)]
    Event(#[from] SessionEventReadError),
    /// A cut in the parent's log could not be resolved.
    #[error(transparent)]
    Turns(#[from] SupersededTurnsReadError),
    /// The fork's copy was inconsistent.
    #[error(transparent)]
    Projection(#[from] ProjectionContradiction),
    /// A new event failed its checks.
    #[error(transparent)]
    Draft(#[from] SessionEventDraftError),
    /// The prefix and provider binding were not recorded.
    #[error(transparent)]
    Append(#[from] SessionEventAppendError),
    /// The operation ended unexpectedly.
    #[error(transparent)]
    Ended(#[from] HeldWorkEnd),
    /// Releasing a failed copy failed too.
    #[error(transparent)]
    Cleanup(Box<CleanupFailures<ForkError, Box<dyn std::error::Error + Send + Sync>>>),
}

impl From<ForkError> for HandlerError {
    fn from(error: ForkError) -> Self {
        match error {
            ForkError::Refused(refusal) => Self::Refused(refusal),
            ForkError::Driver(driver) => driver.into(),
            ForkError::Create(creation) => creation.into(),
            fault @ (ForkError::Pool(_)
            | ForkError::Row(_)
            | ForkError::Reply(_)
            | ForkError::Binding(_)
            | ForkError::Folder(_)
            | ForkError::Git(_)
            | ForkError::Worktree(_)
            | ForkError::Managed(_)
            | ForkError::Preview(_)
            | ForkError::Text(_)
            | ForkError::Log(_)
            | ForkError::Anchors(_)
            | ForkError::Event(_)
            | ForkError::Turns(_)
            | ForkError::Projection(_)
            | ForkError::Draft(_)
            | ForkError::Append(_)
            | ForkError::Ended(_)
            | ForkError::Cleanup(_)) => Self::Refused(
                DomainError::new(fault.to_string(), RefusalCode::SessionChangeRefused)
                    .with_source(fault),
            ),
        }
    }
}

/// A fork cannot start at the requested point.
pub(super) fn refused(reason: &'static str) -> ForkError {
    refusal(reason).into()
}

pub(super) fn refusal(reason: &'static str) -> DomainError {
    DomainError::new(reason, RefusalCode::SessionChangeRefused)
}
