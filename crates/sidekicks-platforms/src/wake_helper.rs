//! The machine's one wake helper, which wakes the computer from sleep a minute before a time the
//! service asks for: its booking and cancel, its install and removal behind one administrator
//! prompt, and its status. On Linux the system timer manager holds the wakes.
//! On macOS it is the root program `sidekicks-wake-helper`, installed at
//! `/Library/PrivilegedHelperTools/sidekicks-wake-helper` and started by launchd, from a legacy
//! property list in `/Library/LaunchDaemons`, when a connection reaches the socket
//! `/var/run/sidekicks-wake-helper.sock` that launchd holds for it, serving one line each way to
//! the user at the Mac's screen. A system that has a wake helper supplies it in its own module; on
//! any other system [`WakeHelper`] has no value, so [`wake_helper`] answers `None` there and
//! nothing else is called.

pub(crate) mod message;

use std::io;
use std::process::ExitStatus;

use crate::code_signature::CodeSignatureError;
#[cfg(target_os = "macos")]
use crate::macos::administrator_prompt::AdministratorPromptError;

/// Whether the wake helper is in place to wake the computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeHelperStatus {
    /// Installed and allowed to run.
    Installed,
    /// Installed, but the person turned it off in the system's login items, so nothing wakes the
    /// computer.
    TurnedOff,
    /// Not installed, or its property list is gone.
    Missing,
}

/// Why a booking, a cancel, an install, a removal or a status read of the wake helper failed, with
/// its cause.
#[derive(Debug, thiserror::Error)]
pub enum WakeHelperError {
    /// The helper's socket could not be reached, or the exchange on it failed or timed out.
    #[error("the wake helper could not be reached")]
    Unreachable(#[source] io::Error),
    /// The helper answered a line that is no reply it writes.
    #[error("the wake helper answered something other than a reply: {line:?}")]
    UnknownReply {
        /// The line, trimmed.
        line: String,
    },
    /// Only the system package's protected copy may run as administrator.
    #[cfg(target_os = "linux")]
    #[error("install the system package of AI Sidekicks with its wake helper first")]
    NoSystemHelper(#[source] io::Error),
    /// A different user already registered this machine's wake service.
    #[cfg(target_os = "linux")]
    #[error("another user has registered this computer’s wake helper")]
    OtherUser,
    /// The program that draws the administrator prompt could not be started.
    #[error("the administrator prompt could not be started to {step}")]
    Start {
        /// The step it was started for, such as `install the wake helper`.
        step: &'static str,
        /// Why it could not start.
        #[source]
        source: io::Error,
    },
    /// The program that draws the administrator prompt failed itself: its exit status and what it
    /// wrote on its error stream.
    #[error("the administrator prompt failed to {step} ({status}): {message}")]
    Refused {
        /// The step, such as `install the wake helper`.
        step: &'static str,
        /// Its exit status.
        status: ExitStatus,
        /// What it wrote on its error stream, trimmed.
        message: String,
    },
    /// The person canceled the administrator prompt.
    #[error("the administrator password was not given")]
    Canceled,
    /// The step run behind the administrator prompt failed: the error number and message the
    /// system answered, which for a failed command are its exit status and its error stream.
    #[error("the administrator step to {step} failed ({number}): {message}")]
    AdministratorRefused {
        /// The step, such as `install the wake helper`.
        step: &'static str,
        /// The error number the system answered.
        number: i64,
        /// The message the system answered, trimmed.
        message: String,
    },
    /// A file the install or the status read needs could not be written or read.
    #[error("{file} could not be written or read")]
    File {
        /// The file, by what it is, such as `the wake helper's program`, so no home path is shown.
        file: &'static str,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// This program's signature names no team, as a bare development build's does not, so no
    /// helper is installed: only a build signed by the app's team installs one.
    #[error("the wake helper installs only from a build signed by the app's team")]
    Unsigned,
    /// This program's own signature, whose team the helper's install checks the helper against,
    /// could not be read.
    #[error("this program's signature, which the wake helper's is checked against, did not read")]
    Signature(#[source] CodeSignatureError),
    /// The system answered a login item status this build does not know.
    #[error("the system answered the unknown login item status {value}")]
    UnknownStatus {
        /// The status's number.
        value: isize,
    },
}

#[cfg(target_os = "macos")]
impl From<AdministratorPromptError> for WakeHelperError {
    fn from(failure: AdministratorPromptError) -> Self {
        match failure {
            AdministratorPromptError::Start { step, source } => Self::Start { step, source },
            AdministratorPromptError::Refused {
                step,
                status,
                message,
            } => Self::Refused {
                step,
                status,
                message,
            },
            AdministratorPromptError::Canceled => Self::Canceled,
            AdministratorPromptError::AdministratorRefused {
                step,
                number,
                message,
            } => Self::AdministratorRefused {
                step,
                number,
                message,
            },
        }
    }
}

/// The wake helper on a system with none built: the type has no value, so no method is ever
/// called.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[derive(Clone, Copy, Debug)]
pub enum WakeHelper {}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl WakeHelper {
    /// Books a wake; never called, since no value exists.
    pub fn book(
        &self,
        _asked_at: std::time::SystemTime,
    ) -> impl Future<Output = Result<message::WakeReply, WakeHelperError>> {
        let helper = *self;
        async move { match helper {} }
    }

    /// Cancels a wake; never called, since no value exists.
    pub fn cancel(
        &self,
        _asked_at: std::time::SystemTime,
    ) -> impl Future<Output = Result<message::WakeReply, WakeHelperError>> {
        let helper = *self;
        async move { match helper {} }
    }

    /// Installs the helper; never called, since no value exists.
    pub fn install(
        &self,
        _spawner: &crate::Spawner,
        _helper_program: &std::path::Path,
    ) -> impl Future<Output = Result<Option<WakeRegistration>, WakeHelperError>> {
        let helper = *self;
        async move { match helper {} }
    }

    /// Removes the helper; never called, since no value exists.
    pub fn uninstall(
        &self,
        _spawner: &crate::Spawner,
    ) -> impl Future<Output = Result<(), WakeHelperError>> {
        let helper = *self;
        async move { match helper {} }
    }

    /// The helper's status; never called, since no value exists.
    pub fn status(&self) -> Result<WakeHelperStatus, WakeHelperError> {
        match *self {}
    }
}

/// The wake helper on this system: `None` here, where none is built.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn wake_helper() -> Option<WakeHelper> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
use tokio::net::UnixStream;

/// Send a booking or cancellation. Fail on a socket error, timeout or unrecognized reply.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) async fn exchange(
    connect: impl Future<Output = io::Result<UnixStream>>,
    request: message::WakeRequest,
) -> Result<message::WakeReply, WakeHelperError> {
    let reply = read_reply(connect, &request.to_string(), 64).await?;
    reply
        .parse()
        .map_err(|_unknown| WakeHelperError::UnknownReply {
            line: reply.trim().to_owned(),
        })
}

/// Send one request. Fail on timeout, I/O errors or a reply longer than `limit` bytes.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) async fn read_reply(
    connect: impl Future<Output = io::Result<UnixStream>>,
    request: &str,
    limit: u64,
) -> Result<String, WakeHelperError> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut stream = connect.await?;
        stream.write_all(format!("{request}\n").as_bytes()).await?;
        let mut reply = String::new();
        stream.take(limit + 1).read_to_string(&mut reply).await?;
        if reply.len() as u64 > limit {
            return Err(io::Error::other("the wake helper reply was too long"));
        }
        Ok(reply)
    })
    .await
    .map_err(|elapsed| WakeHelperError::Unreachable(elapsed.into()))?
    .map_err(WakeHelperError::Unreachable)
}

// Other helpers retain their own queues. Removal waits for each service-side cancel.
#[cfg(not(target_os = "linux"))]
impl crate::WakeHelper {
    /// Whether removal itself checks and clears any remaining system bookings.
    pub const CANCELS_ON_REMOVAL: bool = false;

    /// No system inventory is supplied to the service.
    pub fn booked(
        &self,
    ) -> impl Future<Output = Result<Option<Vec<std::time::SystemTime>>, WakeHelperError>> {
        std::future::ready(Ok(None))
    }
}

/// No pending registration on hosts with no two-stage administrator operation.
#[cfg(not(target_os = "linux"))]
pub enum WakeRegistration {}

#[cfg(not(target_os = "linux"))]
impl WakeRegistration {
    /// A registration decision cannot be pending on this host.
    pub fn finish(self, _save: bool) -> impl Future<Output = Result<(), WakeHelperError>> {
        async move { match self {} }
    }
}
