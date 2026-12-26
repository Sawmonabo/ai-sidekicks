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
use crate::service::process::{CodexListener, CodexProcessLaunch};
use crate::service::supervisor::CodexService;

/// The calibration child, held through its final trace and stopped before removing the folder.
pub(super) enum CalibrationChild {
    Native(ChildTree),
    Guest(
        uuid::Uuid,
        Arc<ChildEnds>,
        AbortOnDropHandle<io::Result<ChildExit>>,
    ),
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
            return Ok((
                Self::Guest(child.key, child.ends, child.exit),
                Box::new(child.error),
            ));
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

    /// Identifies the measured process before its socket can receive a request.
    pub(super) fn listener(&mut self) -> io::Result<CodexListener> {
        match self {
            Self::Native(child) => child
                .pin_leader()?
                .map(CodexListener::Native)
                .ok_or_else(|| io::Error::other("the calibration service has ended")),
            Self::Guest(key, ..) => Ok(CodexListener::Guest(*key)),
        }
    }

    /// Ends the measured process tree and awaits its exit, killing it after the grace period.
    pub(super) async fn stop(self, grace: Duration) -> io::Result<()> {
        match self {
            Self::Native(mut child) => stop_codex_child_tree(&mut child, grace).await,
            Self::Guest(_, ends, mut exit) => {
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
