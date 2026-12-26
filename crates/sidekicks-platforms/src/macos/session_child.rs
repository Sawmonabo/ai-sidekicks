//! A session child's start on macOS, through `posix_spawn` with its own session, its output read
//! through a pipe and its reap, since no runtime reaps a child it did not spawn.

use std::io;
use std::os::fd::{AsFd as _, OwnedFd};

use nix::sys::signal::Signal;
use tokio::net::unix::pipe::Receiver;

use crate::posix::process::group;
use crate::posix::spawn::{
    SessionLeaderSpawn, SpawnStream, end_spawned_child, inherited_environment, spawn_session_leader,
};
use crate::session_child::SessionCommand;

/// A started session child: its output and an end for its whole group. Dropped, it kills the
/// child alone and reaps it, the reap on a blocking thread when a runtime is current.
pub struct SessionChild {
    output: Receiver,
    id: u32,
}

/// Starts `command` as a child leading a session of its own, through `posix_spawn`, which runs no
/// fork handler in the child: its environment the daemon's own with `command`'s entries set over
/// it, its standard output a pipe whose read end it answers. Runs on the daemon's spawner thread,
/// which has the runtime entered. Fails with the pipe's error or with the spawn's, a program that
/// cannot run among them, or `InvalidInput` for a NUL in one of `command`'s words.
pub fn start_session_child(command: &SessionCommand, _daemon_pid: u32) -> io::Result<SessionChild> {
    let (reader, writer) = io::pipe()?;
    let output = Receiver::from_owned_fd(OwnedFd::from(reader))?;
    let id = spawn_session_leader(&SessionLeaderSpawn {
        program: &command.program,
        argument_zero: &command.argument_zero,
        arguments: &command.arguments,
        environment: inherited_environment(&command.added_environment),
        working_folder: Some(&command.working_folder),
        streams: [
            SpawnStream::NullDevice,
            SpawnStream::Descriptor(writer.as_fd()),
            SpawnStream::NullDevice,
        ],
        inherited: None,
        placed: &[],
        default_signals: &[Signal::SIGPIPE],
    })?;
    // The child holds its own copy, so the output ends once it and what it started have ended.
    drop(writer);
    Ok(SessionChild { output, id })
}

impl SessionChild {
    /// The child's standard output, read until every process holding it has ended.
    pub fn output_mut(&mut self) -> &mut Receiver {
        &mut self.output
    }

    /// Kills the session child's process group while the child still holds its id, repeating
    /// until no member is left. A group already ended is no failure. Fails with `EPERM` when
    /// members refuse the kill or `TimedOut` naming those it leaves.
    pub async fn end_group(&mut self) -> io::Result<()> {
        group::signal_unreaped_group(Some(self.id), Signal::SIGKILL).await
    }
}

impl Drop for SessionChild {
    fn drop(&mut self) {
        if let Err(error) = end_spawned_child(self.id) {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the session child could not be killed and reaped"
            );
        }
    }
}
