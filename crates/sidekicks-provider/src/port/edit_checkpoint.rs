//! The copy kept before an agent's edit tool writes a file, as a driver reaches it from the hook
//! that holds the call: the file as it was, kept under the checkpoint of the prompt that started
//! the turn, so an undo can put it back.

use std::path::PathBuf;

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;

/// Bound on waiting for a file copy or a prior result for the same path.
pub const WRITE_COPY_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

/// An edit an agent's file tool is about to make, as the hook that holds it names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditCheckpointRequest {
    /// The session whose agent called the tool.
    pub session_id: SessionId,
    /// The file the provider's tool input names, resolved by the driver to an absolute path.
    pub path: PathBuf,
    /// The provider's tool call that makes the edit, which names it where its copy failed.
    pub tool_call_id: Option<ToolCallId>,
    /// The identity admitted on the original hook or connection.
    pub caller: EditCaller,
    /// The distribution of the process making the edit, absent for a native write.
    pub distribution: Option<WslPlace>,
}

/// The identity the driver can establish before a file request runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditCaller {
    /// A hook without an admitted live caller.
    Unidentified,
    /// A hook with an identified caller.
    Run(RunId),
    /// An independent agent's connection without a turn id.
    Agent(AgentId),
    /// The conversation's own connection, including native helpers.
    Session,
}

/// The file a tool reports having replaced, when its result supplies that evidence.
#[derive(Clone, Copy)]
pub enum OriginalFile {
    /// The tool created the file.
    Absent,
    /// The SHA-256 of the original bytes.
    Present([u8; 32]),
}

/// The outcome attested by the provider, independent of a subsequent disk reading.
#[derive(Clone, Copy)]
pub enum ConfirmedEdit {
    /// The SHA-256 of the bytes reported by the provider.
    Written {
        /// The SHA-256 of the written bytes.
        digest: [u8; 32],
        /// The original, when reported by the tool.
        original: Option<OriginalFile>,
    },
    /// The provider staged the operation without touching the file.
    Staged,
    /// The executor could not open a missing destination for a write.
    Missing,
    /// The executor copied the file from the source named at admission.
    Copied,
    /// The executor removed the named file.
    Removed,
}

/// Completes exactly the version kept by one request. Drop on refusal,
/// cancellation or an uncertain outcome so undo leaves the file alone.
pub type EditReceipt = Box<dyn FnOnce(ConfirmedEdit) -> BoxFuture<'static, ()> + Send>;

/// A single affected entry or the uncovered remainder of the request.
pub enum EditCapture {
    /// Keep this file before the driver releases the request.
    Keep {
        /// The file being written.
        path: PathBuf,
        /// A copy's original, on the same disk.
        copy_source: Option<PathBuf>,
    },
    /// Record the request's original target without further file work.
    Uncovered,
}

/// One checkpoint and caller for an entire operation, including a tree or timeout.
pub struct AdmittedEdit<'service> {
    /// Verify the selected checkout before walking a tree. Separate from selection
    /// so that a timed-out verification can still report the original point.
    pub source: BoxFuture<'service, Option<CheckoutSource>>,
    /// Keep one entry or mark the operation uncovered against the same admission.
    pub record: Box<
        dyn Fn(EditCapture) -> BoxFuture<'service, Option<EditReceipt>> + Send + Sync + 'service,
    >,
}

/// The keeping of each file an agent's edit tool is about to write.
pub trait EditCheckpoint: Send + Sync {
    /// Select once before the hook releases the write. A missing checkpoint never blocks it.
    fn admit(&self, request: EditCheckpointRequest) -> BoxFuture<'_, Option<AdmittedEdit<'_>>>;
}
