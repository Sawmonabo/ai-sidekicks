//! A child that leads a process tree of its own, so an end past its time limit reaches everything
//! it started, a hook's processes among them, while its wait and its output read end at its own
//! exit, whatever a process it left behind still holds. Its exit can be waited for without reaping
//! it, so an end after the exit lands while the exited child still holds its group's id.

use std::error::Error;
use std::io;
use std::process::ExitStatus;

#[cfg(unix)]
use nix::sys::signal::Signal;
use process_wrap::tokio::ChildWrapper;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

#[cfg(unix)]
use crate::posix::child_tree::{
    end_dropped_child_tree, read_ready_output, spawn_child_tree_process,
};
#[cfg(unix)]
use crate::posix::process::group::signal_unreaped_group;
#[cfg(windows)]
use crate::windows::child_tree::{
    end_child_tree_now, read_output_left_at_exit, spawn_child_tree_process,
};
use crate::{PinnedProcess, pin_child_process};

/// The most one read of a child's output takes.
pub(crate) const OUTPUT_READ_CHUNK: usize = 64 * 1024;

/// A started child leading a tree of its own: its standard streams as the command set them, its
/// wait on the child alone, and an end that reaches its whole tree. Dropped before the child is
/// reaped, it ends the tree.
pub struct ChildTree {
    // Held until the drop, which on macOS and Linux hands it to the end of its tree.
    process: Option<Box<dyn ChildWrapper>>,
    // The child pinned on the first wait for its exit, which reads the exit without reaping it.
    pinned: Option<PinnedProcess>,
    is_reaped: bool,
}

/// What a child that ran to its exit printed, and how it exited.
#[derive(Debug)]
pub struct ChildTreeOutput {
    /// How the child exited.
    pub status: ExitStatus,
    /// Its standard output, every byte as written.
    pub stdout: Vec<u8>,
    /// Its standard error, every byte as written.
    pub stderr: Vec<u8>,
}

/// Why a child's output could not be read to its exit.
#[derive(Debug, thiserror::Error)]
pub enum ChildTreeOutputError {
    /// One stream went past the bound the caller set.
    #[error("the child's output went past {bound} bytes")]
    TooLarge {
        /// The bound, in bytes, one stream may reach.
        bound: usize,
    },
    /// The write of its input, a read of its output or its wait failed.
    #[error("the child's input, output or exit could not be read")]
    Io(#[source] io::Error),
}

enum OutputConsumer<'a> {
    Chunks(&'a mut (dyn FnMut(&[u8]) -> Result<(), ChildTreeOutputError> + Send)),
    Writer {
        sink: &'a mut (dyn AsyncWrite + Send + Unpin),
        written: usize,
    },
}

impl OutputConsumer<'_> {
    // A leader may exit in the middle of a write. The pipe buffer and this cursor
    // both outlive the select so the final drain can resume at the exact byte.
    async fn consume(&mut self, bytes: &mut Vec<u8>) -> Result<(), ChildTreeOutputError> {
        match self {
            Self::Chunks(consume) => consume(bytes)?,
            Self::Writer { sink, written } => {
                while *written < bytes.len() {
                    let count = sink
                        .write(&bytes[*written..])
                        .await
                        .map_err(ChildTreeOutputError::Io)?;
                    if count == 0 {
                        return Err(ChildTreeOutputError::Io(io::ErrorKind::WriteZero.into()));
                    }
                    *written += count;
                }
                *written = 0;
            }
        }
        bytes.clear();
        Ok(())
    }
}

/// A child's output pipe as each system's read at its exit takes it.
#[cfg(unix)]
trait ChildPipe: AsyncRead + std::os::fd::AsFd + Unpin {}
#[cfg(unix)]
impl<Pipe: AsyncRead + std::os::fd::AsFd + Unpin> ChildPipe for Pipe {}

/// A child's output pipe as each system's read at its exit takes it.
#[cfg(windows)]
trait ChildPipe: AsyncRead + std::os::windows::io::AsRawHandle + Unpin {}
#[cfg(windows)]
impl<Pipe: AsyncRead + std::os::windows::io::AsRawHandle + Unpin> ChildPipe for Pipe {}

/// Starts `command` as a child of the daemon `daemon_pid` leading a tree of its own: on macOS and
/// Linux the leader of a process group of its own, prepared as `prepare_child_command` prepares
/// it; on Windows in a job of its own that opens no console window and that closing the daemon's
/// handle does not end. Runs on the daemon's spawner thread. Fails with the spawn's error, or on
/// Windows the job's.
pub fn start_child_tree(command: Command, daemon_pid: u32) -> io::Result<ChildTree> {
    ChildTree::start_with(command, daemon_pid, Command::spawn)
}

impl ChildTree {
    /// As [`start_child_tree`], with the caller performing the native spawn after
    /// preparation and before job setup can fail on an already running child.
    /// Fails with the spawn's or wrapper's error.
    pub fn start_with(
        command: Command,
        daemon_pid: u32,
        spawn: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> io::Result<Self> {
        spawn_child_tree_process(command, daemon_pid, spawn).map(Self::from_process)
    }

    /// Takes ownership of a freshly spawned group or job leader, including a recorded child.
    pub fn from_process(process: Box<dyn ChildWrapper>) -> Self {
        Self {
            process: Some(process),
            pinned: None,
            is_reaped: false,
        }
    }

    /// Writes `input` to the child's standard input, if the command piped it, and closes it; reads
    /// its standard output and error, each up to `bound` bytes; and waits for the child alone. The
    /// reads end at the child's exit with what it wrote, so a process it left holding a stream
    /// stretches nothing. An input the child exits without reading is no failure: the exit tells
    /// it. The child is reaped only once its output is read, so on a failure an exited child still
    /// holds its group's id for the caller's [`end_tree`](Self::end_tree). Fails with `TooLarge`
    /// when a stream passes `bound`, else with the write's, a read's or the wait's error; the tree
    /// is left running either way.
    pub async fn wait_with_output(
        &mut self,
        input: Option<Vec<u8>>,
        bound: usize,
    ) -> Result<ChildTreeOutput, ChildTreeOutputError> {
        let (stdout, stderr) = self.read_output_until_exit(input, bound).await?;
        let status = self.wait().await.map_err(ChildTreeOutputError::Io)?;
        Ok(ChildTreeOutput {
            status,
            stdout,
            stderr,
        })
    }

    /// Exchanges the child's input and bounded output and waits for its exit without reaping it.
    /// The caller can then end survivors while the leader still holds the group's id.
    /// Fails on an input, output or wait error, or if either output exceeds the bound.
    pub async fn read_output_until_exit(
        &mut self,
        input: Option<Vec<u8>>,
        bound: usize,
    ) -> Result<(Vec<u8>, Vec<u8>), ChildTreeOutputError> {
        let mut pipe = self.take_stdout();
        let mut stdout = Vec::new();
        let stderr = self
            .read_output_into(input, bound, &mut pipe, &mut stdout)
            .await?;
        Ok((stdout, stderr))
    }

    /// As [`Self::read_output_until_exit`], reading the pipe taken by [`Self::take_stdout`].
    /// Keep the pipe and bytes even on cancellation or failure, so the caller can drain
    /// what was written during stop. The last line may be incomplete. Returns standard error,
    /// failing with the same I/O and size errors as the owned read.
    pub async fn read_output_into(
        &mut self,
        input: Option<Vec<u8>>,
        bound: usize,
        stdout: &mut Option<ChildStdout>,
        stdout_bytes: &mut Vec<u8>,
    ) -> Result<Vec<u8>, ChildTreeOutputError> {
        self.exchange(input, bound, stdout, stdout_bytes, None)
            .await
    }

    /// Deliver chunks from piped standard output through the leader's exit. The consumer
    /// owns any partial records and their limits. Standard error and the output still in the
    /// pipe at exit each keep to `bound`. Fails on a missing pipe, I/O, wait or consumer error.
    pub async fn stream_output_until_exit(
        &mut self,
        input: Option<Vec<u8>>,
        bound: usize,
        mut consume: impl FnMut(&[u8]) -> Result<(), ChildTreeOutputError> + Send,
    ) -> Result<Vec<u8>, ChildTreeOutputError> {
        self.drain(input, bound, OutputConsumer::Chunks(&mut consume))
            .await
    }

    /// Stream standard output to a writer with backpressure, through the leader's exit.
    /// Flush it before returning standard error. Fails on the same errors as
    /// [`Self::stream_output_until_exit`] or if the writer fails.
    pub async fn write_output_until_exit(
        &mut self,
        input: Option<Vec<u8>>,
        bound: usize,
        sink: &mut (dyn AsyncWrite + Send + Unpin),
    ) -> Result<Vec<u8>, ChildTreeOutputError> {
        let stderr = self
            .drain(input, bound, OutputConsumer::Writer { sink, written: 0 })
            .await?;
        sink.flush().await.map_err(ChildTreeOutputError::Io)?;
        Ok(stderr)
    }

    async fn drain(
        &mut self,
        input: Option<Vec<u8>>,
        bound: usize,
        mut consume: OutputConsumer<'_>,
    ) -> Result<Vec<u8>, ChildTreeOutputError> {
        let mut stdout = self.take_stdout();
        if stdout.is_none() {
            return Err(ChildTreeOutputError::Io(io::ErrorKind::InvalidInput.into()));
        }
        let mut bytes = Vec::new();
        self.exchange(input, bound, &mut stdout, &mut bytes, Some(&mut consume))
            .await
    }

    async fn exchange(
        &mut self,
        input: Option<Vec<u8>>,
        bound: usize,
        stdout: &mut Option<ChildStdout>,
        stdout_bytes: &mut Vec<u8>,
        mut consume: Option<&mut OutputConsumer<'_>>,
    ) -> Result<Vec<u8>, ChildTreeOutputError> {
        let process = self.process();
        let stdin = process.stdin().take();
        let mut stderr = process.stderr().take();
        let mut stderr_bytes = Vec::new();
        let is_output_read_to_end = {
            let output = async {
                // A full output pipe can stop the child from ever reading its input.
                tokio::try_join!(
                    async {
                        write_input(stdin, input)
                            .await
                            .map_err(ChildTreeOutputError::Io)
                    },
                    read_chunks(stdout.as_mut(), stdout_bytes, bound, consume.as_deref_mut()),
                    read_bounded_to_end(stderr.as_mut(), &mut stderr_bytes, bound),
                )
            };
            let exited = self.wait_for_exit();
            tokio::pin!(output, exited);
            tokio::select! {
                biased;
                read = &mut output => {
                    read?;
                    exited.await.map_err(ChildTreeOutputError::Io)?;
                    true
                }
                exited = &mut exited => {
                    exited.map_err(ChildTreeOutputError::Io)?;
                    false
                }
            }
        };
        // What the child wrote before its exit is in the pipes now; read it without waiting for
        // an end of file a process it left behind can hold off.
        if !is_output_read_to_end {
            // Pending bytes for the writer were already read before exit.
            let pending = if consume.is_some() {
                stdout_bytes.len()
            } else {
                0
            };
            read_left_at_exit(stdout.as_mut(), stdout_bytes, bound.saturating_add(pending)).await?;
            read_left_at_exit(stderr.as_mut(), &mut stderr_bytes, bound).await?;
            if let Some(consume) = consume
                && !stdout_bytes.is_empty()
            {
                consume.consume(stdout_bytes).await?;
            }
        }
        Ok(stderr_bytes)
    }

    /// Take the piped standard input once for a request and reply protocol.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.process().stdin().take()
    }

    /// Takes the child's standard output, if the command piped it and it was not taken before, so
    /// the caller reads it as the child writes it.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.process().stdout().take()
    }

    /// Takes the child's standard error, if the command piped it and it was not taken before, so
    /// the caller reads it as the child writes it.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.process().stderr().take()
    }

    /// Asks the child's whole tree to stop, as [`ask_child_tree_to_stop`] asks. Fails with the
    /// system's error.
    pub async fn ask_tree_to_stop(&mut self) -> io::Result<()> {
        ask_child_tree_to_stop(self.process()).await
    }

    /// Waits for the child alone to exit and reaps it, so the drop no longer ends its tree; a
    /// process it left behind runs on. A child already reaped, by an end among others, answers its
    /// exit at once. Dropped before the exit, the wait leaves the tree to the drop. Fails with the
    /// wait's error.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.process().inner_mut().wait().await?;
        self.is_reaped = true;
        Ok(status)
    }

    /// Waits for the child alone to exit without reaping it, so an exited child keeps holding its
    /// group's id until [`end_tree`](Self::end_tree) has ended what it left behind; no thread
    /// waits. A child already exited, or already reaped, answers at once. Must be called within
    /// the runtime. Fails with the system's error from the child's pin or its wait.
    pub async fn wait_for_exit(&mut self) -> io::Result<()> {
        match self.pin_leader()? {
            Some(pinned) => pinned.wait_for_end().await,
            None => Ok(()),
        }
    }

    /// Pins the unreaped leader for an identity check. A missing leader has already
    /// exited or been reaped. Fails when the system cannot pin a live process.
    pub fn pin_leader(&mut self) -> io::Result<Option<PinnedProcess>> {
        if self.is_reaped {
            return Ok(None);
        }
        if self.pinned.is_none() {
            // Only a reaped child has no id, and an unreaped child's id is no other process's.
            let Some(id) = self.process().id() else {
                return Ok(None);
            };
            match pin_child_process(id) {
                Ok(pinned) => self.pinned = Some(pinned),
                // macOS pins only a running process, so an exited child is not found.
                #[cfg(unix)]
                Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32) => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(self.pinned.clone())
    }

    /// Ends the child's whole tree, every process it started that is still in its group or job,
    /// and reaps the child. Called after [`wait_for_exit`](Self::wait_for_exit), it ends what the
    /// exited child left behind while the child still holds its group's id, so no other group
    /// that took the id is reached; a child already reaped has nothing ended on macOS and Linux.
    /// Fails with the system's error from the end or the wait.
    pub async fn end_tree(&mut self) -> io::Result<()> {
        self.end_tree_with_status().await.map(drop)
    }

    /// As [`Self::end_tree`], returning the leader's exit status from the same reap.
    pub async fn end_tree_with_status(&mut self) -> io::Result<ExitStatus> {
        end_child_tree(self.process()).await?;
        self.wait().await
    }

    /// Ends a tree whose terminal can lead a separate session. On Windows the job includes
    /// every session. Always reap the launcher even if ending a descendant failed.
    pub async fn end_terminal_tree(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        let descendants = match self.process().id() {
            Some(id) => crate::process::tree::end_descendants(id).await,
            None => Ok(()),
        };
        self.end_tree().await?;
        #[cfg(unix)]
        descendants?;
        Ok(())
    }

    fn process(&mut self) -> &mut dyn ChildWrapper {
        self.process
            .as_deref_mut()
            .expect("a child tree holds its process until it drops")
    }
}

/// Asks `child`, which leads a tree of its own as [`start_child_tree`] or
/// [`wrap_leading_child_command`](crate::wrap_leading_child_command) starts it, to stop with its
/// whole tree. On macOS and Linux sends `SIGTERM` to its group so each process
/// may clean up. On Windows, where no process can be asked
/// ([`CAN_SIGNAL_A_STOP`](crate::CAN_SIGNAL_A_STOP) is false), the job's end at once. A tree
/// already gone, or a child already reaped, is no failure. Fails with the system's error.
pub async fn ask_child_tree_to_stop(child: &mut dyn ChildWrapper) -> io::Result<()> {
    #[cfg(unix)]
    return signal_unreaped_group(child.id(), Signal::SIGTERM).await;
    #[cfg(windows)]
    return end_child_tree_now(child);
}

/// Kills every process of `child`'s tree, as [`ask_child_tree_to_stop`] reaches it, without reaping
/// `child`: on macOS and Linux `SIGKILL` to its group, an unreaped child
/// keeping the group's id so the kill reaches no other group; on Windows the job's end. A child
/// already reaped has nothing killed on macOS and Linux. Fails with the system's error.
pub async fn end_child_tree(child: &mut dyn ChildWrapper) -> io::Result<()> {
    #[cfg(unix)]
    return signal_unreaped_group(child.id(), Signal::SIGKILL).await;
    #[cfg(windows)]
    return end_child_tree_now(child);
}

/// Drains standard output already written at exit without waiting for pipes left to descendants.
pub async fn read_stdout_left_at_exit(
    stdout: &mut ChildStdout,
    into: &mut Vec<u8>,
    bound: usize,
) -> Result<(), ChildTreeOutputError> {
    read_left_at_exit(Some(stdout), into, bound).await
}

/// Reads into `into` what `stderr`, a child's standard error taken with
/// [`take_stderr`](ChildTree::take_stderr), holds once the child has exited, without waiting for an
/// end of file a process it left behind can hold off; a read of it dropped at the exit loses
/// nothing. Fails with `TooLarge` once `into` passes `bound`, else with the read's error.
pub async fn read_stderr_left_at_exit(
    stderr: &mut ChildStderr,
    into: &mut Vec<u8>,
    bound: usize,
) -> Result<(), ChildTreeOutputError> {
    read_left_at_exit(Some(stderr), into, bound).await
}

impl Drop for ChildTree {
    fn drop(&mut self) {
        if self.is_reaped {
            return;
        }
        #[cfg(unix)]
        let ended = self.process.take().map_or(Ok(()), end_dropped_child_tree);
        #[cfg(windows)]
        let ended = end_child_tree_now(self.process());
        if let Err(error) = ended {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a dropped child's tree could not be ended"
            );
        }
    }
}

// Reads what `stream` holds at its child's exit: what the pipe holds now on macOS and Linux, and on
// Windows the read tokio left under way, canceled with its bytes kept, then what the pipe holds.
#[cfg_attr(
    unix,
    expect(
        clippy::unused_async,
        reason = "only Windows' read awaits, its cancel of the read left under way"
    )
)]
async fn read_left_at_exit(
    stream: Option<&mut impl ChildPipe>,
    into: &mut Vec<u8>,
    bound: usize,
) -> Result<(), ChildTreeOutputError> {
    #[cfg(unix)]
    return read_ready_output(stream.map(|stream| &*stream), into, bound);
    #[cfg(windows)]
    return read_output_left_at_exit(stream, into, bound).await;
}

// Writes `input` to the child and closes its standard input. A child that exits without reading
// it closes the pipe, which is no failure here.
async fn write_input(stdin: Option<ChildStdin>, input: Option<Vec<u8>>) -> io::Result<()> {
    let (Some(mut stdin), Some(input)) = (stdin, input) else {
        return Ok(());
    };
    match stdin.write_all(&input).await {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        written => written,
    }
}

/// Reads `stream` to its end into `into`, one chunk at most per read; no stream reads nothing.
/// Fails with `TooLarge` once it passes `bound` bytes, else with the read's error; a dropped read
/// keeps what it read in `into`.
pub async fn read_bounded_to_end(
    stream: Option<&mut (impl AsyncRead + Unpin)>,
    into: &mut Vec<u8>,
    bound: usize,
) -> Result<(), ChildTreeOutputError> {
    read_chunks(stream, into, bound, None).await
}

async fn read_chunks(
    stream: Option<&mut (impl AsyncRead + Unpin)>,
    into: &mut Vec<u8>,
    bound: usize,
    mut consume: Option<&mut OutputConsumer<'_>>,
) -> Result<(), ChildTreeOutputError> {
    let Some(stream) = stream else {
        return Ok(());
    };
    loop {
        into.reserve(OUTPUT_READ_CHUNK);
        let count = (&mut *stream)
            .take(u64::try_from(OUTPUT_READ_CHUNK).expect("a chunk's size fits in 64 bits"))
            .read_buf(into)
            .await
            .map_err(ChildTreeOutputError::Io)?;
        if count == 0 {
            return Ok(());
        }
        if let Some(consume) = consume.as_mut() {
            consume.consume(into).await?;
        } else {
            check_output_bound(into, bound)?;
        }
    }
}

/// Fails with `TooLarge` once `read` has passed `bound` bytes.
pub(crate) fn check_output_bound(read: &[u8], bound: usize) -> Result<(), ChildTreeOutputError> {
    if read.len() > bound {
        return Err(ChildTreeOutputError::TooLarge { bound });
    }
    Ok(())
}
