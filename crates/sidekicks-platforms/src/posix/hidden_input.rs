//! Keep terminal mode scoped to the prompt, including when the command loses its service.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::thread::{self, JoinHandle};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::termios::{
    FlushArg, LocalFlags, SetArg, SpecialCharacterIndices, Termios, tcflush, tcgetattr, tcsetattr,
};
use nix::unistd::pipe;
use secrecy::zeroize::Zeroizing;
use tokio::sync::oneshot;

/// A hidden terminal prompt. Dropping it stops its reader before restoring echo.
pub struct HiddenInput {
    tty: File,
    saved: Option<Termios>,
    stop: Option<OwnedFd>,
    worker: Option<JoinHandle<()>>,
}

impl HiddenInput {
    /// Turn off echo before showing the prompt. Fails if the terminal cannot be configured.
    pub fn open() -> io::Result<Self> {
        let tty = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open("/dev/tty")?;
        let saved = tcgetattr(&tty)?;
        let mut hidden = saved.clone();
        // As in the password editor, handle Ctrl-C as input. Other control characters
        // must not suspend or terminate the process while echo is disabled.
        hidden
            .local_flags
            .remove(LocalFlags::ECHO | LocalFlags::ECHONL | LocalFlags::ICANON | LocalFlags::ISIG);
        hidden.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
        hidden.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        tcsetattr(&tty, SetArg::TCSANOW, &hidden)?;
        Ok(Self {
            tty,
            saved: Some(saved),
            stop: None,
            worker: None,
        })
    }

    /// Run the password editor and restore the terminal. Fails on editor or terminal errors.
    pub async fn read(
        mut self,
        edit: impl FnOnce(Box<dyn Read>) -> io::Result<Zeroizing<String>> + Send + 'static,
    ) -> io::Result<Zeroizing<String>> {
        let (canceled, stop) = pipe()?;
        self.stop = Some(stop);
        let input = Input {
            tty: self.tty.try_clone()?,
            canceled,
        };
        let (send, reply) = oneshot::channel();
        self.worker = Some(
            thread::Builder::new()
                .name("hidden terminal input".into())
                .spawn(move || drop(send.send(edit(Box::new(input)))))?,
        );
        let result = reply.await.map_err(io::Error::other)?;
        self.finish()?;
        result
    }

    fn finish(&mut self) -> io::Result<()> {
        drop(self.stop.take());
        let joined = self.worker.take().map(JoinHandle::join);
        if let Some(saved) = &self.saved {
            // Discard any unconsumed pasted secret before returning the terminal to the shell.
            let flushed = tcflush(&self.tty, FlushArg::TCIFLUSH);
            loop {
                match tcsetattr(&self.tty, SetArg::TCSANOW, saved) {
                    Ok(()) => break,
                    Err(Errno::EINTR) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            self.saved = None;
            flushed?;
        }
        if matches!(joined, Some(Err(_))) {
            return Err(io::Error::other("the terminal reader panicked"));
        }
        Ok(())
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not finish hidden terminal input"
            );
        }
    }
}

struct Input {
    tty: File,
    canceled: OwnedFd,
}

impl Read for Input {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let mut events = [
                PollFd::new(self.canceled.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.tty.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut events, PollTimeout::NONE) {
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            if events[0].any() != Some(false) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // A different reader can win after poll. Never block outside the cancelable wait.
            match self.tty.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Ok(0) => return Err(io::ErrorKind::BrokenPipe.into()),
                Ok(count) if buffer[..count].contains(&3) => {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                result => return result,
            }
        }
    }
}
