//! One run of a helper program to its end through the shared bounded runner, the program started
//! as the system starts it, a command shim through its Node script.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use sidekicks_platforms::{ChildTreeOutput, ProgramStart, Spawner};
use sidekicks_std::child_run::{ChildRunError, run_child_to_end};
use tokio::process::Command;
use tokio_util::task::TaskTracker;

use crate::spawned_version::start_resolved_build;

/// What to run: the program, its arguments, its whole environment and the folder it runs in.
pub struct ProgramRunRequest {
    /// The program's path.
    pub program: PathBuf,
    /// The arguments, after any a command shim puts first.
    pub arguments: Vec<OsString>,
    /// The program's whole environment, set over a cleared one.
    pub environment: Vec<(String, String)>,
    /// The folder the program runs in, or the daemon's own when `None`.
    pub working_folder: Option<PathBuf>,
}

/// Runs `request` to its end and answers what it printed and how it exited, whatever the exit
/// status, which the caller reads, with standard input null and both outputs piped; it must exit
/// within `deadline`, each output stream held to `output_bound` bytes. On any failure its whole
/// tree is ended on a task `tree_ends` tracks, for a caller that must wait for it, or by its drop
/// on a blocking thread when `None`, so no process holds the caller past the deadline.
pub async fn run_program_to_end(
    spawner: &Spawner,
    request: ProgramRunRequest,
    deadline: Duration,
    output_bound: usize,
    tree_ends: Option<&TaskTracker>,
) -> Result<ChildTreeOutput, ChildRunError> {
    let build = move || program_command(request);
    run_child_to_end(spawner, build, None, deadline, output_bound, tree_ends).await
}

/// Builds a noninteractive command for a bounded read or an installer.
pub(crate) fn program_command(request: ProgramRunRequest) -> std::io::Result<Command> {
    let start = start_resolved_build(&request.program, &request.environment)?;
    Ok(resolved_command(
        &start,
        request.arguments,
        request.environment,
        request.working_folder,
    ))
}

/// Build a bounded read from the exact launcher and script selected before queueing.
pub(crate) fn resolved_command(
    start: &ProgramStart,
    arguments: Vec<OsString>,
    environment: Vec<(String, String)>,
    working_folder: Option<PathBuf>,
) -> Command {
    let mut command = Command::new(&start.program);
    command
        .args(&start.leading_arguments)
        .args(arguments)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(folder) = working_folder {
        command.current_dir(folder);
    }
    command
}
