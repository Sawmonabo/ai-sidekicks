//! A pipe child's start on Linux: the command [`wrap_child_command`] prepares, with the two pipe
//! ends mapped to descriptors 3 and 4 by `command-fds`, whose `pre_exec` runs before the
//! parent-death one.

use std::io;
use std::os::fd::OwnedFd;
use std::process::{ExitStatus, Stdio};

use command_fds::{CommandFdExt as _, FdMapping};
use process_wrap::tokio::ChildWrapper;
use tokio::process::Command;

use crate::lasting_child::LastingCommand;
use crate::pipe_child::{PipeChild, PipeChildReader, PipeChildWriter};
use crate::posix::child_command::wrap_child_command;

/// A started pipe child, killed when this drops.
#[derive(Debug)]
pub struct PipeChildProcess {
    child: Box<dyn ChildWrapper>,
    id: u32,
}

impl PipeChildProcess {
    /// The child's process id.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Waits for the child's exit and answers how it ended. Fails with the system's error from the
    /// wait.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }
}

/// Starts `command` as a child of this process armed to end with it, its standard input and output
/// the null device, reading on descriptor 3 and writing on descriptor 4, and answers the parent's
/// halves of both pipes and the child. Runs on the daemon's spawner thread, which has the runtime
/// entered. The parent's copies of the child's ends close when this returns, whether the start
/// succeeded or not. Fails with the system's error from the pipes, the start or the halves'
/// registration with the runtime.
pub fn start_pipe_child(command: LastingCommand) -> io::Result<PipeChild> {
    let (child_reader, parent_writer) = io::pipe()?;
    let (parent_reader, child_writer) = io::pipe()?;
    let mut child_command = Command::new(&command.program);
    child_command
        .args(&command.arguments)
        .env_clear()
        .envs(command.environment)
        .current_dir(&command.working_folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(command.error_output));
    child_command
        .fd_mappings(vec![
            FdMapping {
                parent_fd: OwnedFd::from(child_reader),
                child_fd: 3,
            },
            FdMapping {
                parent_fd: OwnedFd::from(child_writer),
                child_fd: 4,
            },
        ])
        .map_err(io::Error::other)?;
    // The wrap owns the child's ends and closes them as it drops, after the spawn either way.
    let mut wrap = wrap_child_command(child_command, std::process::id());
    let spawned = wrap.spawn();
    drop(wrap);
    let child = spawned?;
    let id = child
        .id()
        .ok_or_else(|| io::Error::other("the started child has no process id"))?;
    let process = PipeChildProcess { child, id };
    Ok(PipeChild {
        process,
        writer: PipeChildWriter::from_owned_fd(OwnedFd::from(parent_writer))?,
        reader: PipeChildReader::from_owned_fd(OwnedFd::from(parent_reader))?,
    })
}
