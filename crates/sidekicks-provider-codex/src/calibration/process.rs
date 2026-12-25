//! The measured child. Its trace comes from stderr and its process tree belongs to the
//! kernel that launched it, including when the caller cancels the measurement.

use std::io;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::{ChildEnd, ChildExit, ChildTree};
use sidekicks_provider::child_ending::ChildEnds;
use sidekicks_provider::wsl;
use tokio::io::AsyncRead;
use tokio_util::task::AbortOnDropHandle;

use crate::service::command::{start_codex_child_tree, stop_codex_child_tree};
use crate::service::process::CodexProcessLaunch;
use crate::service::supervisor::CodexService;

/// The calibration child, held through its final trace and stopped before removing the folder.
pub(super) enum CalibrationChild {
    Native(ChildTree),
    Guest(Arc<ChildEnds>, AbortOnDropHandle<io::Result<ChildExit>>),
}

impl CalibrationChild {
    /// Starts Codex with no input or standard output to wait for.
    pub(super) async fn start(
        service: &CodexService,
        launch: CodexProcessLaunch,
    ) -> io::Result<(Self, Box<dyn AsyncRead + Send + Unpin>)> {
        let dependencies = service.dependencies();
        if let Some(guest) = launch.distribution.clone() {
            let child = wsl::launch(
                &dependencies.spawner,
                wsl::GuestLaunch::Provider(&guest),
                launch.into_guest(),
                None,
            )
            .await?;
            return Ok((Self::Guest(child.ends, child.exit), Box::new(child.error)));
        }
        let mut command = launch.into_command();
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = start_codex_child_tree(&dependencies.spawner, command).await?;
        let error = child
            .take_stderr()
            .expect("the calibration process's standard error is piped");
        Ok((Self::Native(child), Box::new(error)))
    }

    /// Ends the measured process tree and awaits its exit, killing it after the grace period.
    pub(super) async fn stop(self, grace: Duration) -> io::Result<()> {
        match self {
            Self::Native(mut child) => stop_codex_child_tree(&mut child, grace).await,
            Self::Guest(ends, mut exit) => {
                ends.ask(ChildEnd::Stop);
                let status = match tokio::time::timeout(grace, &mut exit).await {
                    Ok(status) => status,
                    Err(_elapsed) => {
                        ends.ask(ChildEnd::Kill);
                        exit.await
                    }
                };
                status??;
                Ok(())
            }
        }
    }
}
