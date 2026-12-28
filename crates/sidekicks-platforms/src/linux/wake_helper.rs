//! The system package supplies the only executable eligible for administrator
//! approval. A running service talks to systemd's socket as its ordinary user.

mod registration;

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use nix::unistd::getuid;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::process::{ChildStdin, Command};
use tokio::time::timeout;

use self::registration::{
    ABORT, COMMIT, LIST, PROGRAM, READY, SOCKET, enabled, executable, listening, matches_unit,
    owner, units,
};
use crate::wake_helper::message::seconds_since_1970;
use crate::wake_helper::{exchange, read_reply};
use crate::{
    ChildTree, Spawner, WakeHelperError, WakeHelperStatus, WakeReply, WakeRequest, start_child_tree,
};

const ADMINISTRATOR: &str = "/usr/bin/pkexec";
const INSTALL: &str = "install the wake helper";
const REMOVE: &str = "remove the wake helper";

/// A prepared registration. Closing the pipe without confirmation orders
/// rollback by the same privileged process, even if the service disappears.
pub struct WakeRegistration {
    decision: ChildStdin,
    finished: tokio::task::JoinHandle<Result<(), WakeHelperError>>,
}

impl WakeRegistration {
    /// Keep this registration only if its preference was saved. Fails on a
    /// lost decision or if the administrator step could not finish.
    pub async fn finish(mut self, saved: bool) -> Result<(), WakeHelperError> {
        let sent = self
            .decision
            .write_u8(if saved { COMMIT } else { ABORT })
            .await;
        drop(self.decision);
        self.finished
            .await
            .map_err(|stopped| WakeHelperError::Unreachable(io::Error::other(stopped)))??;
        sent.map_err(WakeHelperError::Unreachable)
    }
}

/// Linux's one registered wake service.
#[derive(Clone, Copy, Debug)]
pub struct WakeHelper(());

/// Linux uses a wake helper even when the system package has yet to be installed.
pub fn wake_helper() -> Option<WakeHelper> {
    Some(WakeHelper(()))
}

impl WakeHelper {
    /// Removal checks the system queue again under the registration lock, including
    /// when a broken socket prevented an earlier cancellation.
    pub const CANCELS_ON_REMOVAL: bool = true;

    /// Ask for one wake a minute before the reset. Fails on a refused socket or lost reply.
    pub async fn book(&self, asked_at: SystemTime) -> Result<WakeReply, WakeHelperError> {
        exchange(connect(), WakeRequest::Book(seconds_since_1970(asked_at))).await
    }

    /// Cancel only a wake the helper owns. Fails as [`Self::book`] does.
    pub async fn cancel(&self, asked_at: SystemTime) -> Result<WakeReply, WakeHelperError> {
        exchange(connect(), WakeRequest::Cancel(seconds_since_1970(asked_at))).await
    }

    /// The whole reset seconds the system retained from a previous service run.
    /// Fails on an incomplete registration, inaccessible socket or malformed answer.
    pub async fn booked(&self) -> Result<Option<Vec<SystemTime>>, WakeHelperError> {
        if !registered().await? {
            return Ok(Some(Vec::new()));
        }
        inventory().await.map(Some)
    }

    /// Register this user through one administrator prompt. The service's own
    /// directory is never a source of privileged programs. Fails without the
    /// protected package, on conflicting ownership or if activation is refused.
    pub async fn install(
        &self,
        spawner: &Spawner,
        _helper_program: &Path,
    ) -> Result<Option<WakeRegistration>, WakeHelperError> {
        registered().await?;
        let mut child = prompt(spawner, "install", INSTALL).await?;
        let mut ready = child
            .take_stdout()
            .expect("the administrator has an output pipe");
        let registration = WakeRegistration {
            decision: child
                .take_stdin()
                .expect("the administrator has a decision pipe"),
            // Keep draining the administrator's reply even on caller cancellation.
            finished: tokio::spawn(wait_for_prompt(child, INSTALL)),
        };
        let activated = match timeout(Duration::from_mins(3), ready.read_u8()).await {
            Ok(Ok(READY)) => inventory().await.map(|_| ()),
            Ok(Ok(_)) => Err(WakeHelperError::Unreachable(
                io::ErrorKind::InvalidData.into(),
            )),
            Ok(Err(error)) => Err(WakeHelperError::Unreachable(error)),
            Err(elapsed) => Err(WakeHelperError::Unreachable(elapsed.into())),
        };
        if let Err(error) = activated {
            registration.finish(false).await?;
            return Err(error);
        }
        Ok(Some(registration))
    }

    /// Cancel remaining wakes and remove only this user's registration. Fails
    /// without approval, or if a booking or removal cannot be confirmed.
    pub async fn uninstall(&self, spawner: &Spawner) -> Result<(), WakeHelperError> {
        if registered().await? {
            let child = prompt(spawner, "remove", REMOVE).await?;
            wait_for_prompt(child, REMOVE).await?;
        }
        Ok(())
    }

    /// A complete protected registration with a listening socket, or missing.
    /// Fails if the system's files cannot be inspected.
    pub fn status(&self) -> Result<WakeHelperStatus, WakeHelperError> {
        read_status().map_err(installation)
    }
}

async fn inventory() -> Result<Vec<SystemTime>, WakeHelperError> {
    let line = read_reply(connect(), LIST, 2048).await?;
    let invalid = || WakeHelperError::UnknownReply {
        line: line.trim().to_owned(),
    };
    let mut fields = line.trim_end().split(' ');
    if !line.ends_with('\n') || fields.next() != Some(LIST) {
        return Err(invalid());
    }
    let mut resets = Vec::new();
    for field in fields {
        let second = field.parse::<u64>().map_err(|error| {
            tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "the wake helper returned an invalid reset time"
            );
            invalid()
        })?;
        resets.push(
            SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(second))
                .ok_or_else(invalid)?,
        );
    }
    Ok(resets)
}

fn read_status() -> io::Result<WakeHelperStatus> {
    let uid = getuid().as_raw();
    if owner()? != Some(uid) || executable(PROGRAM).is_err() || !enabled()? || !listening(uid)? {
        return Ok(WakeHelperStatus::Missing);
    }
    for (name, contents) in units(uid) {
        if !matches_unit(name, &contents)? {
            return Ok(WakeHelperStatus::Missing);
        }
    }
    Ok(WakeHelperStatus::Installed)
}

fn installation(source: io::Error) -> WakeHelperError {
    WakeHelperError::File {
        file: "the system wake helper registration",
        source,
    }
}

async fn registered() -> Result<bool, WakeHelperError> {
    let uid = getuid().as_raw();
    let registered = tokio::task::spawn_blocking(owner)
        .await
        .map_err(|stopped| installation(io::Error::other(stopped)))?
        .map_err(installation)?;
    if registered.is_some_and(|owner| owner != uid) {
        return Err(WakeHelperError::OtherUser);
    }
    Ok(registered.is_some())
}

async fn connect() -> io::Result<UnixStream> {
    if tokio::task::spawn_blocking(read_status)
        .await
        .map_err(io::Error::other)??
        != WakeHelperStatus::Installed
    {
        return Err(io::ErrorKind::NotFound.into());
    }
    let stream = UnixStream::connect(SOCKET).await?;
    if stream.peer_cred()?.uid() != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}

async fn prompt(
    spawner: &Spawner,
    action: &'static str,
    step: &'static str,
) -> Result<ChildTree, WakeHelperError> {
    let failure = move |source| WakeHelperError::Start { step, source };
    spawner
        .run(move || {
            executable(PROGRAM).map_err(WakeHelperError::NoSystemHelper)?;
            executable(ADMINISTRATOR).map_err(failure)?;
            let mut command = Command::new(ADMINISTRATOR);
            command
                .env_clear()
                .current_dir("/")
                .args(["--disable-internal-agent", PROGRAM, action])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            start_child_tree(command, std::process::id()).map_err(failure)
        })
        .await
        .map_err(failure)?
}

async fn wait_for_prompt(mut child: ChildTree, step: &'static str) -> Result<(), WakeHelperError> {
    let failure = |source| WakeHelperError::Start { step, source };
    // Leave time after the prompt bound for the administrator's own rollback.
    let output = timeout(
        Duration::from_mins(5),
        child.wait_with_output(None, 64 * 1024),
    )
    .await
    .map_err(io::Error::from)
    .and_then(|result| result.map_err(io::Error::other));
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            child.end_tree().await.map_err(failure)?;
            return Err(failure(error));
        }
    };
    match output.status.code() {
        Some(0) => Ok(()),
        Some(126) => Err(WakeHelperError::Canceled),
        _ => Err(WakeHelperError::Refused {
            step,
            status: output.status,
            message: String::from_utf8_lossy(&output.stderr)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
        }),
    }
}
