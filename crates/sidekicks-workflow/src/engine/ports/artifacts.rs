//! File and service results carried between steps by reference.

use futures::future::BoxFuture;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::statement::WriteStatement;
use tokio::io::AsyncRead;

use super::PortError;

/// What to publish for one item. Only saved outputs are attached to the run's result.
pub struct StepArtifact {
    /// The name presented with the attachment.
    pub name: String,
    /// The MIME type the producing step supplies.
    pub media_type: String,
    /// Whether the step explicitly saved this for the run's result.
    pub saved: bool,
    /// The contents, or the id under which the store already holds them.
    pub source: ArtifactSource,
}

/// The bytes a step passes to the publisher.
pub enum ArtifactSource {
    /// A value the step already holds in memory.
    Bytes(Vec<u8>),
    /// JSON of a step tab that lives only as long as its run.
    Tab(Vec<u8>),
    /// An artifact already readable by this session. Reuse its stored bytes.
    Stored(ArtifactId),
    /// An incoming file or response.
    Stream {
        /// The stream, read to EOF.
        reader: Box<dyn AsyncRead + Unpin + Send>,
        /// The byte count when known. A stream of a different length fails.
        size: Option<u64>,
    },
}

/// A stored attachment's byte count and contents. Read to EOF for the integrity check.
pub struct ArtifactStream {
    /// The size in the manifest, independent of what the item reports.
    pub size: u64,
    /// The checked payload.
    pub reader: Box<dyn AsyncRead + Unpin + Send>,
}

/// The contents of a step payload. Each run owns its manifest even when replaying a step.
pub enum StepPayloadSource {
    /// Newly serialized JSON.
    Bytes(Vec<u8>),
    /// Existing bytes from a step the new run replays.
    Reused {
        /// The session that owns the original manifest.
        session_id: SessionId,
        /// The original manifest.
        artifact_id: ArtifactId,
        /// The new run, distinct from the step that computed the payload.
        owner: WorkflowRunId,
    },
}

/// Removes step payloads and tab snapshots with their runs, leaving saved outputs alone.
pub trait RunPayloadCleanup: Send + Sync {
    /// Removes the manifests and references in the run deletion transaction. Each returned
    /// row names a storage key to reclaim only after commit.
    fn release(&self, runs: &[WorkflowRunId]) -> Vec<WriteStatement>;

    /// Deletes the bytes if the last reference is gone. Fails on a store or disk error.
    fn reclaim<'call>(&'call self, key: &'call str) -> BoxFuture<'call, Result<(), PortError>>;
}

#[cfg(test)]
impl RunPayloadCleanup for super::RefusingPorts {
    fn release(&self, _runs: &[WorkflowRunId]) -> Vec<WriteStatement> {
        Vec::new()
    }

    fn reclaim<'call>(&'call self, _key: &'call str) -> BoxFuture<'call, Result<(), PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }
}
