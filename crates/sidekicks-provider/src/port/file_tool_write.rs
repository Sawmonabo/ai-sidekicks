//! Where a driver reports each write its agent's own file tool makes, so a chat keeps one version
//! per write even where the workspace's watch merges two writes into one report: a call opened on a
//! path, then settled with what the tool's result claims the file now holds, which the intake
//! checks against the disk, or with no write.

use std::error::Error;
use std::path::PathBuf;

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;

pub mod settle_queue;

/// A file tool's call opened on one path, before it writes. A call that moves a file opens on the
/// path it moves the file to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileToolWriteOpened {
    /// The session whose agent called the tool.
    pub session_id: SessionId,
    /// The provider's own id of the call.
    pub call_id: String,
    /// The file the call writes, as the tool names it.
    pub path: PathBuf,
}

/// What a file tool's call left at its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileToolWriteOutcome {
    /// The call wrote, and its result says what the file now holds.
    Claimed(FileToolWriteClaim),
    /// The call wrote nothing: it failed, was refused, or left the file as it was.
    NotWritten,
    /// The call may have written, but its result does not say what.
    Unread,
}

/// What a file tool's result says its call left in the file, before the disk confirms it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileToolWriteClaim {
    /// The file's whole text after the call, every CRLF pair as LF; a leading U+FEFF is ignored.
    Text(String),
    /// A unified diff over the newest stored version of `base_path`, the file a move came from,
    /// or of the call's own path when it is `None`.
    Patch {
        /// The file a move came from, when the call moved one.
        base_path: Option<PathBuf>,
        /// The change as a unified diff.
        unified_diff: String,
        /// The driver's memory budget for reconstructing text from this claim and its base.
        reconstruction_bytes: usize,
    },
}

/// A file tool's call settled, by the id it opened under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileToolWriteSettled {
    /// The session whose agent called the tool.
    pub session_id: SessionId,
    /// The provider's own id of the call.
    pub call_id: String,
    /// The file the call wrote, as it opened.
    pub path: PathBuf,
    /// What the call left there.
    pub outcome: FileToolWriteOutcome,
}

/// A chat's versions' intake of its agent's file tool writes, registered through a
/// `PortRegistration`. Until it is registered, a chat's versions come from its workspace's watch
/// alone.
pub trait FileToolWritePort: Send + Sync {
    /// Holds the watch's reports of `opened`'s path until the call settles. An error when the call
    /// could not be held.
    fn open_file_tool_write(
        &self,
        opened: FileToolWriteOpened,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Records the path's next version in opening order, keeping `hold` while the text waits.
    /// Fails if the intake cannot record the write.
    fn settle_file_tool_write(
        &self,
        settled: FileToolWriteSettled,
        hold: Option<settle_queue::ClaimHold>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}
