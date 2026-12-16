//! Codex's own start lock on the person's Codex folder, `app-server-daemon/daemon.lock`, which
//! Codex's managed daemon and its updater hold while they start or restart a service there. The
//! daemon takes the same whole-file lock, so a terminal's plain `codex` waits while the daemon
//! starts the terminal service, and the daemon waits while Codex restarts its own; it holds the
//! lock only for the seconds a start takes.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The folder under a Codex home where Codex keeps its managed daemon's lock, pid files and logs.
const CODEX_DAEMON_STATE_FOLDER: &str = "app-server-daemon";

/// The lock file's name in that folder.
const START_LOCK_FILE_NAME: &str = "daemon.lock";

/// Codex's start lock, held until this drops.
#[derive(Debug)]
pub(crate) struct CodexStartLock {
    // Held open, since closing the file lets go of the lock.
    _file: File,
}

/// The provider's lock file on the filesystem holding the Codex service.
pub(crate) fn start_lock_path(codex_home: &Path) -> PathBuf {
    codex_home
        .join(CODEX_DAEMON_STATE_FOLDER)
        .join(START_LOCK_FILE_NAME)
}

/// Takes Codex's start lock on `codex_home`, trying again every 50 ms until `deadline` passes.
/// Fails with `TimedOut` past the deadline, and with the folder's, the file's or the lock's other
/// errors.
pub(crate) async fn take_codex_start_lock(
    codex_home: &Path,
    deadline: Duration,
) -> io::Result<CodexStartLock> {
    let file =
        sidekicks_provider::start_lock::take_start_lock(&start_lock_path(codex_home), deadline)
            .await?;
    Ok(CodexStartLock { _file: file })
}
