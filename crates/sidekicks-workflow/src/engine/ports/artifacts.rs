//! File and service results carried between steps by reference.

use sidekicks_contracts::artifacts::id::ArtifactId;
use tokio::io::AsyncRead;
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
