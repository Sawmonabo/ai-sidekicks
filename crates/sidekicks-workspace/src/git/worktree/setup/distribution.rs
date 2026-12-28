//! Setup files and command processes stay on the checkout's disk. Only project variable
//! overrides cross the private channel. The distribution supplies its login shell and environment.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{Spawner, command_shell};
use sidekicks_std::error_description::describe_error;

use super::steps::{
    CommandEnd, RunningCommand, SetupCommand, StepOutcome, copy_setup_file, run_started_command,
};
use super::{MadeWorktree, SHELL_UNREAD_REASON};
use crate::wsl::{Request, Work, require_absolute};

/// One step from a project setup, including the folders selected by the worktree creator.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Copy a project setup file into the new checkout.
    Copy {
        /// Source repository root in the distribution.
        checkout: PathBuf,
        /// New worktree receiving the file.
        tree: PathBuf,
        /// Project-relative name used at both ends.
        path: FilesystemPath,
    },
    /// Run one setup step with the distribution's shell and environment.
    Command {
        /// Working directory for this command.
        tree: PathBuf,
        /// Project command passed to the shell.
        line: String,
        /// Optional limit on the command's running time.
        time_limit: Option<Duration>,
    },
}

/// Copies one project file in the worktree's own place. A failed copy stops the card.
pub(super) async fn copy_file(
    spawner: &Spawner,
    made: &MadeWorktree,
    path: FilesystemPath,
) -> StepOutcome {
    let Some(Place::Wsl(place)) = &made.place else {
        return copy_setup_file(&made.repository_root, &made.tree_path, &path).await;
    };
    let request = Request(Work::Setup(Task::Copy {
        checkout: made.repository_root.clone(),
        tree: made.tree_path.clone(),
        path,
    }));
    wsl::request(spawner, place, &request)
        .await
        .unwrap_or_else(|error| StepOutcome::failed(describe_error(&error)))
}

/// Forwards an end request and waits for the distribution to reap the command before releasing
/// the tree. A disconnect fails the step and any removal waiting for the process.
pub(super) async fn command(
    spawner: &Spawner,
    place: &WslPlace,
    tree: &Path,
    line: &str,
    time_limit: Option<Duration>,
    environment: &[(String, String)],
    running: &RunningCommand,
) -> io::Result<StepOutcome> {
    let request = Request(Work::Setup(Task::Command {
        tree: tree.to_owned(),
        line: line.to_owned(),
        time_limit,
    }));
    let mut stream = tokio::select! {
        biased;
        () = running.is_end_asked.cancelled() => {
            return Ok(StepOutcome::stopped(running.asked_end().expect("an end was asked").reason));
        }
        opened = wsl::open(spawner, place, &request) => opened?,
    };
    stream.reply(environment).await?;
    tokio::select! {
        outcome = stream.read_reply() => outcome,
        () = running.is_end_asked.cancelled() => {
            let end = running.asked_end().expect("an end was asked");
            stream.reply(&end).await?;
            stream.read_reply().await
        }
    }
}

/// Runs one step in the distribution. Losing the owning stream drops the child tree with it.
pub(crate) async fn serve(spawner: &Spawner, task: Task, mut stream: WslStream) -> io::Result<()> {
    let outcome = match task {
        Task::Copy {
            checkout,
            tree,
            path,
        } => {
            require_absolute(&checkout)?;
            require_absolute(&tree)?;
            copy_setup_file(&checkout, &tree, &path).await
        }
        Task::Command {
            tree,
            line,
            time_limit,
        } => {
            require_absolute(&tree)?;
            let mut environment = wsl::guest_environment(spawner)?.snapshot().to_vec();
            environment.extend(stream.read_reply::<Vec<(String, String)>>().await?);
            let shell = command_shell().map_err(|error| {
                io::Error::new(error.kind(), format!("{SHELL_UNREAD_REASON}: {error}"))
            })?;
            let command = SetupCommand {
                spawner,
                shell: &shell,
                line: &line,
                tree: &tree,
                environment,
                time_limit,
            };
            let running = RunningCommand::new();
            let command = run_started_command(command, &running);
            tokio::pin!(command);
            let (outcome, ended) = tokio::select! {
                outcome = &mut command => outcome,
                end = stream.read_reply::<CommandEnd>() => {
                    running.ask_end(end?);
                    command.await
                }
            };
            ended?;
            outcome
        }
    };
    stream.reply(&outcome).await
}
