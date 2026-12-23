//! The files staged for a session's next message, as `session.read` lays them into the session's
//! record.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::session::draft::SessionAttachmentSummary;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::HandlerError;

/// A staged file is still editable. A returned message carries its original, read-only copies.
#[derive(Default)]
pub struct DraftAttachments {
    /// Files still in the session's staged set.
    pub staged: Vec<SessionAttachmentSummary>,
    /// Other files named by the draft, including the markers for unreadable copies.
    pub returned: Vec<MessageAttachmentSummary>,
}

/// Reads the files staged for a session's next message, answered by the staged-attachments store.
pub trait StagedAttachments: Send + Sync {
    /// The files staged for `session_id`, in the order they were staged. Fails with
    /// [`StagedAttachmentsError`] when the store cannot read them.
    fn read(
        &self,
        session_id: &SessionId,
        named: &[ArtifactId],
    ) -> BoxFuture<'_, Result<DraftAttachments, StagedAttachmentsError>>;
}

/// Why the files staged for a session could not be read.
#[derive(Debug, thiserror::Error)]
#[error("the files staged for a session could not be read")]
pub struct StagedAttachmentsError(#[source] Box<dyn Error + Send + Sync>);

impl StagedAttachmentsError {
    /// A failed read of the staged files, caused by `source`.
    pub fn new(source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self(source.into())
    }
}

impl From<StagedAttachmentsError> for HandlerError {
    /// A staged-files read that failed is a fault in the daemon.
    fn from(error: StagedAttachmentsError) -> Self {
        Self::Internal(Box::new(error))
    }
}
