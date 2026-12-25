//! A secret buffered before launch and inherited only by the designated child.

use std::io::{self, PipeWriter};
use std::os::fd::AsRawFd as _;

use command_fds::CommandFdExt as _;
use nix::fcntl::{FcntlArg, fcntl};
use tokio::process::Command;

use crate::posix::secret_pipe::{SecretPipe, make_secret_pipe};

impl SecretPipe {
    /// Starts a child with the full secret on an inherited pipe. Only the child clears
    /// close-on-exec. Fails if buffering the secret or starting the child fails.
    pub fn spawn_with_secret<T>(
        &self,
        mut command: Command,
        secret_variable: &str,
        secret: &[u8],
        spawn: impl FnOnce(Command) -> io::Result<T>,
    ) -> io::Result<T> {
        let reader = make_secret_pipe(secret)?;
        command.env(secret_variable, reader.as_raw_fd().to_string());
        command.preserved_fds(vec![reader]);
        spawn(command)
    }
}

/// Grows a small pipe to fit the secret. If the system cannot report capacity,
/// the nonblocking write still decides whether the whole secret fits. Fails
/// when the size is out of range or the kernel refuses the resize.
pub(crate) fn fit_secret(writer: &PipeWriter, bytes: usize) -> io::Result<()> {
    let needed =
        i32::try_from(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if let Ok(capacity) = fcntl(writer, FcntlArg::F_GETPIPE_SZ)
        && needed > capacity
    {
        fcntl(writer, FcntlArg::F_SETPIPE_SZ(needed)).map_err(io::Error::from)?;
    }
    Ok(())
}
