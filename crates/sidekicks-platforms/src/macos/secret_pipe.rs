//! Keep the secret pipe's inheritance window private to one posix_spawn.
//! The daemon starts provider children on its spawner thread. Synchronous
//! system tools can also start on other threads and must share this gate.

use std::io;
use std::os::fd::AsRawFd as _;
use std::process::{Child, Command};
use std::sync::{Mutex, PoisonError};

use nix::fcntl::{FcntlArg, FdFlag, fcntl};

use crate::posix::secret_pipe::{SecretPipe, make_secret_pipe};

static INHERITANCE: Mutex<()> = Mutex::new(());

impl SecretPipe {
    /// Starts a child with the full secret on a pipe, leaving the standard
    /// library free to use posix_spawn. Fails on a pipe or launch error.
    pub fn spawn_with_secret<T>(
        &self,
        mut command: tokio::process::Command,
        secret_variable: &str,
        secret: &[u8],
        spawn: impl FnOnce(tokio::process::Command) -> io::Result<T>,
    ) -> io::Result<T> {
        let _guard = INHERITANCE.lock().unwrap_or_else(PoisonError::into_inner);
        let reader = make_secret_pipe(secret)?;
        command.env(secret_variable, reader.as_raw_fd().to_string());
        fcntl(&reader, FcntlArg::F_SETFD(FdFlag::empty()))?;
        spawn(command)
    }
}

/// Starts a synchronous system tool outside the daemon's spawner thread.
/// The tool's wait and any interaction happen after the guard drops.
pub(super) fn spawn_tool(mut command: Command) -> io::Result<Child> {
    let _guard = INHERITANCE.lock().unwrap_or_else(PoisonError::into_inner);
    command.spawn()
}
