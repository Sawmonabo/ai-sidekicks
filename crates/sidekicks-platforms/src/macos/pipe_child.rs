//! A pipe child's start on macOS: `posix_spawn` with the two pipe ends placed at descriptors 3 and
//! 4 by its file actions, never a `pre_exec`, which would make std fork the threaded daemon.

use std::io;
use std::os::fd::{AsFd as _, OwnedFd, RawFd};
use std::process::ExitStatus;

use nix::fcntl::{FcntlArg, fcntl};
use nix::sys::signal::Signal;

use crate::lasting_child::LastingCommand;
use crate::macos::pinned_process::PinnedProcess;
use crate::pin_child_process;
use crate::pipe_child::{PipeChild, PipeChildReader, PipeChildWriter};
use crate::posix::spawn::{
    SessionLeaderSpawn, SpawnStream, end_spawned_child, environment_entry, reap_spawned_child,
    spawn_session_leader,
};

// The descriptor the child reads on and the one it writes on.
const CHILD_READ_DESCRIPTOR: RawFd = 3;
const CHILD_WRITE_DESCRIPTOR: RawFd = 4;

/// A started pipe child, killed and reaped when this drops before [`Self::wait`] has seen its end.
#[derive(Debug)]
pub struct PipeChildProcess {
    process: PinnedProcess,
    // Set once the end is seen, before the reap begins: until this process reaps the child its id
    // stays the child's, so the drop's kill by id reaches no other process.
    is_reap_begun: bool,
}

impl PipeChildProcess {
    /// The child's process id.
    pub fn id(&self) -> u32 {
        self.process.id()
    }

    /// Waits with no thread for the child's end, then reaps it on a blocking thread, where the
    /// reap answers at once, and answers how it ended; a wait dropped once the end is seen still
    /// reaps it. Must be called within the runtime. Fails with the system's error from the wait
    /// for the end, which leaves the child to the drop, or from the reap.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.process.wait_for_end().await?;
        self.is_reap_begun = true;
        let id = self.process.id();
        tokio::task::spawn_blocking(move || reap_spawned_child(id))
            .await
            .map_err(io::Error::other)?
    }
}

impl Drop for PipeChildProcess {
    fn drop(&mut self) {
        if self.is_reap_begun {
            return;
        }
        if let Err(error) = end_spawned_child(self.process.id()) {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "a dropped pipe child could not be killed and reaped"
            );
        }
    }
}

/// Starts `command` through `posix_spawn` in a session of its own, its standard input and output
/// the null device, reading on descriptor 3 and writing on descriptor 4, and answers the parent's
/// halves of both pipes and the child. Runs on the daemon's spawner thread, which has the runtime
/// entered. The parent's copies of the child's ends close when this returns, whether the start
/// succeeded or not. Fails with the system's error from the pipes, the spawn, the pin (which kills
/// and reaps the child first) or the halves' registration with the runtime.
pub fn start_pipe_child(command: LastingCommand) -> io::Result<PipeChild> {
    let (child_reader, parent_writer) = io::pipe()?;
    let (parent_reader, child_writer) = io::pipe()?;
    // A source at 3 or 4 could be overwritten by the other end's placement before it is copied.
    let child_reader = above_placed_descriptors(OwnedFd::from(child_reader))?;
    let child_writer = above_placed_descriptors(OwnedFd::from(child_writer))?;
    let placed = [
        (child_reader.as_fd(), CHILD_READ_DESCRIPTOR),
        (child_writer.as_fd(), CHILD_WRITE_DESCRIPTOR),
    ];
    let started = spawn_session_leader(&SessionLeaderSpawn {
        program: &command.program,
        argument_zero: command.program.as_os_str(),
        arguments: &command.arguments,
        environment: command
            .environment
            .iter()
            .map(|(name, value)| environment_entry(name, value))
            .collect(),
        working_folder: Some(&command.working_folder),
        streams: [
            SpawnStream::NullDevice,
            SpawnStream::NullDevice,
            SpawnStream::Descriptor(command.error_output.as_fd()),
        ],
        inherited: None,
        placed: &placed,
        default_signals: &[Signal::SIGPIPE],
    });
    drop(child_reader);
    drop(child_writer);
    drop(command);
    let id = started?;
    let process = match pin_child_process(id) {
        Ok(process) => PipeChildProcess {
            process,
            is_reap_begun: false,
        },
        Err(error) => {
            // Nothing unpinned outlives the start, and nothing is left a zombie.
            if let Err(end_error) = end_spawned_child(id) {
                tracing::warn!(
                    error = &end_error as &(dyn std::error::Error + 'static),
                    "the unpinned pipe child could not be killed and reaped"
                );
            }
            return Err(error);
        }
    };
    Ok(PipeChild {
        process,
        writer: PipeChildWriter::from_owned_fd(OwnedFd::from(parent_writer))?,
        reader: PipeChildReader::from_owned_fd(OwnedFd::from(parent_reader))?,
    })
}

// `descriptor`, moved to a number above both placements when it sits at or below them, the copy
// close-on-exec as the original was.
fn above_placed_descriptors(descriptor: OwnedFd) -> io::Result<OwnedFd> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    if descriptor.as_raw_fd() > CHILD_WRITE_DESCRIPTOR {
        return Ok(descriptor);
    }
    let moved = fcntl(
        &descriptor,
        FcntlArg::F_DUPFD_CLOEXEC(CHILD_WRITE_DESCRIPTOR + 1),
    )?;
    // SAFETY: the call answered a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(moved) })
}
