//! Wire types for the daemon-to-sidecar JSON envelope.
//!
//! Every message that crosses the framing layer is one [`Envelope`] variant, internally tagged on
//! `kind` with the `snake_case` variant name.
//!
//! ## Field shapes
//!
//! - `SpawnRequest.env` is `Vec<(String, String)>`, not a map: process spawning preserves order and
//!   accepts duplicate keys, which a map would dedupe and reorder.
//! - `DataFrame.bytes` and `WriteRequest.bytes` are base64 strings on the wire (standard alphabet,
//!   padded).
//! - `PingRequest` and `PingResponse` are empty structs with no correlation field.
//! - `SpawnResponse`, `ResizeResponse`, `WriteResponse` and `KillResponse` carry
//!   `error: Option<String>`, omitted from the JSON when `None`. Absent means the handler
//!   succeeded; present means it failed and the daemon rejects the awaiting request with the
//!   message. `ExitCodeNotification.signal_code` differs on purpose: it serializes as `null` when
//!   absent.
//! - When a spawn fails, the sidecar sends a `SpawnResponse` with an empty `session_id` and an
//!   `error`. No session was created, so the daemon must not track it.

use serde::{Deserialize, Serialize};
use serde_with::{base64::Base64, serde_as};

/// POSIX signal name in `KillRequest.signal`, serialized verbatim (`"SIGINT"`, `"SIGTERM"`, ...).
///
/// Unix delivers it with `kill(2)`. On Windows the sidecar's kill returns an error;
/// `kill_translation` holds the Windows mapping.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtySignal {
    /// Interrupts the process.
    #[serde(rename = "SIGINT")]
    Sigint,
    /// Requests that the process terminate.
    #[serde(rename = "SIGTERM")]
    Sigterm,
    /// Forcibly terminates the process.
    #[serde(rename = "SIGKILL")]
    Sigkill,
    /// Signals that the terminal has hung up.
    #[serde(rename = "SIGHUP")]
    Sighup,
}

/// Which standard stream a [`DataFrame`] carries.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DataStream {
    /// The child's standard output, merged with standard error by the PTY.
    Stdout,
    /// The child's standard error when reported separately.
    Stderr,
}

/// Spawns a new PTY session.
///
/// The daemon has already translated `cwd` (including WSL paths); the sidecar forwards it verbatim
/// to `portable-pty`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    /// The executable to run.
    pub command: String,
    /// Arguments passed to the executable in order.
    pub args: Vec<String>,
    /// Ordered key/value pairs; see the module docs.
    pub env: Vec<(String, String)>,
    /// The child's working directory.
    pub cwd: String,
    /// The initial PTY height in rows.
    pub rows: u16,
    /// The initial PTY width in columns.
    pub cols: u16,
    /// The terminal type the child's `TERM` names, over any in `env`; absent, `env` alone decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_name: Option<String>,
}

/// Reply to a [`SpawnRequest`]: the minted session id, or `error` when the spawn failed (a missing
/// or non-executable command, or any `portable-pty` failure).
///
/// On failure `session_id` is empty.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SpawnResponse {
    /// The id of the new session, empty when the spawn fails.
    pub session_id: String,
    /// Failure message; absent on the success path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Adjust the PTY window dimensions for an existing session.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ResizeRequest {
    /// The session to resize.
    pub session_id: String,
    /// The new PTY height in rows.
    pub rows: u16,
    /// The new PTY width in columns.
    pub cols: u16,
}

/// Reply to a [`ResizeRequest`].
///
/// `error` is set when the resize failed, most often
/// [`crate::session::PtySessionError::UnknownSession`] because the session exited between the
/// request and its dispatch.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ResizeResponse {
    /// The session named by the request.
    pub session_id: String,
    /// Failure message; absent on the success path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Writes bytes to a session's stdin; `bytes` is base64 on the wire.
#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct WriteRequest {
    /// The session that receives the input.
    pub session_id: String,
    /// The bytes to write to the PTY.
    #[serde_as(as = "Base64")]
    pub bytes: Vec<u8>,
}

/// Reply to a [`WriteRequest`].
///
/// `error` is set on failure, typically [`crate::session::PtySessionError::UnknownSession`]
/// (the session exited) or [`crate::session::PtySessionError::WriterUnavailable`] (the writer
/// was already taken).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct WriteResponse {
    /// The session named by the request.
    pub session_id: String,
    /// Failure message; absent on the success path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Signals a session's child process.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct KillRequest {
    /// The session whose process receives the signal.
    pub session_id: String,
    /// The signal to deliver.
    pub signal: PtySignal,
}

/// Reply to a [`KillRequest`]. It acknowledges the signal, not the child's exit;
/// [`ExitCodeNotification`] carries the terminal status.
///
/// `error` is set when the kill failed, most often
/// [`crate::session::PtySessionError::UnknownSession`] because the session exited just before
/// the request arrived. That race cannot be avoided: the `ExitCodeNotification` may still be in
/// flight to the daemon.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct KillResponse {
    /// The session named by the request.
    pub session_id: String,
    /// Failure message; absent on the success path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Emitted once per session when the child exits. After it, the session id is no longer valid.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ExitCodeNotification {
    /// The session whose process exited.
    pub session_id: String,
    /// The platform's numeric exit status.
    pub exit_code: i32,
    /// Always `None`: `portable-pty` does not expose the signal number.
    pub signal_code: Option<i32>,
}

/// Liveness probe. It carries no correlation field; the daemon matches responses to requests by
/// order.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PingRequest {}

/// Reply to a [`PingRequest`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PingResponse {}

/// One chunk of session output.
///
/// `seq` increases per `(session_id, stream)`, so consumers reassemble a stream in `seq` order.
#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DataFrame {
    /// The session that produced the output.
    pub session_id: String,
    /// The output stream that produced the bytes.
    pub stream: DataStream,
    /// The zero-based chunk position within this stream.
    pub seq: u64,
    /// The bytes read from the stream.
    #[serde_as(as = "Base64")]
    pub bytes: Vec<u8>,
}

/// Every message that crosses the framing layer. An unknown `kind` fails deserialization.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Envelope {
    /// Asks the sidecar to start a PTY session.
    SpawnRequest(SpawnRequest),
    /// Reports the outcome of a spawn request.
    SpawnResponse(SpawnResponse),
    /// Asks the sidecar to resize a PTY.
    ResizeRequest(ResizeRequest),
    /// Reports the outcome of a resize request.
    ResizeResponse(ResizeResponse),
    /// Passes input to a PTY.
    WriteRequest(WriteRequest),
    /// Reports the outcome of a write request.
    WriteResponse(WriteResponse),
    /// Asks the sidecar to signal a PTY child.
    KillRequest(KillRequest),
    /// Reports the outcome of a signal request.
    KillResponse(KillResponse),
    /// Reports a PTY child's exit.
    ExitCodeNotification(ExitCodeNotification),
    /// Checks whether the sidecar is responsive.
    PingRequest(PingRequest),
    /// Answers a liveness probe.
    PingResponse(PingResponse),
    /// Carries a chunk of PTY output.
    DataFrame(DataFrame),
}
