//! Dispatch and reap receipts for short native commands. A queued spawner job
//! can outlive the task waiting for it, including during private folder cleanup.

use std::io;
use std::process::Stdio;
use std::time::Duration;

use sidekicks_platforms::{ChildTree, Spawner, is_native_spawn_refusal};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::account::WindowTurnReceipt;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until};

use crate::service::process::{CodexProcessLaunch, cancelled_by};

/// Keep a private read folder until the native tree is reaped or the native
/// spawn is known to have failed. A guest uses its own guest-side receipt.
pub(crate) struct ScratchFolder {
    folder: Option<ReadFolder>,
    native_dispatch: Option<oneshot::Receiver<()>>,
}

pub(super) enum CodexChildStart<'a> {
    Until(Instant),
    Tracked {
        dispatch: oneshot::Sender<()>,
        deadline: Option<Instant>,
        window: Option<WindowTurnReceipt>,
        refused: &'a mut bool,
    },
}

impl ScratchFolder {
    /// Own the folder before the first launch attempt.
    pub(crate) fn new(folder: ReadFolder) -> Self {
        Self {
            folder: Some(folder),
            native_dispatch: None,
        }
    }

    /// The original read folder before cleanup.
    pub(crate) fn folder(&mut self) -> &mut ReadFolder {
        self.folder.as_mut().expect("the run owns its folder")
    }

    /// Refuse a late dispatch. If dispatch won the race, keep the caller's
    /// existing settlement wait for the child. Fails with the start error.
    pub(crate) async fn start(
        &mut self,
        spawner: &Spawner,
        launch: CodexProcessLaunch,
        stdin: Stdio,
        stdout: Stdio,
        deadline: Instant,
        window: Option<WindowTurnReceipt>,
    ) -> io::Result<ChildTree> {
        let (dispatch, receipt) = oneshot::channel();
        let receipt = self.native_dispatch.insert(receipt);
        let mut refused = false;
        let result = {
            let cancel = launch.cancel.clone();
            let starting = start_codex_child_tree(
                spawner,
                launch,
                stdin,
                stdout,
                CodexChildStart::Tracked {
                    dispatch,
                    deadline: Some(deadline),
                    window,
                    refused: &mut refused,
                },
            );
            tokio::pin!(starting);
            let result = tokio::select! {
                biased;
                () = cancelled_by(cancel.as_ref()) => Err(io::ErrorKind::Interrupted),
                () = sleep_until(deadline) => Err(io::ErrorKind::TimedOut),
                result = &mut starting => Ok(result),
            };
            match result {
                Ok(result) => result,
                Err(reason) => {
                    receipt.close();
                    if receipt.is_empty() {
                        return Err(reason.into());
                    }
                    // A dispatched child must return to its owner for stop and reap.
                    starting.await
                }
            }
        };
        if refused {
            self.native_dispatch = None;
        }
        result
    }

    /// Allow normal cleanup after the tree's confirmed end.
    pub(crate) fn reaped(&mut self) {
        self.native_dispatch = None;
    }

    /// Take the folder for cleanup, leaving it on disk after an uncertain launch or exit.
    pub(crate) fn take_if_vacant(&mut self) -> Option<ReadFolder> {
        let folder = self.folder.take()?;
        if let Some(mut receipt) = self.native_dispatch.take() {
            // Close first so a concurrent spawner must leave a receipt or refuse to start.
            receipt.close();
            if receipt.try_recv().is_ok() {
                folder.leave_unremoved();
                return None;
            }
        }
        Some(folder)
    }
}

impl Drop for ScratchFolder {
    fn drop(&mut self) {
        drop(self.take_if_vacant());
    }
}

/// Start a native Codex child in its own tree with stderr piped. Refuse a canceled
/// launch or changed selection on the spawner thread and propagate spawn errors.
pub(super) async fn start_codex_child_tree(
    spawner: &Spawner,
    launch: CodexProcessLaunch,
    stdin: Stdio,
    stdout: Stdio,
    start: CodexChildStart<'_>,
) -> io::Result<ChildTree> {
    let cancel = launch.cancel.clone();
    let (mut command, check) = launch.into_command(spawner);
    command.stdin(stdin).stdout(stdout).stderr(Stdio::piped());
    let daemon_pid = std::process::id();
    let (dispatch, mut pending, deadline, refusal, window) = match start {
        CodexChildStart::Until(deadline) => {
            let (sender, receiver) = oneshot::channel();
            (sender, Some(receiver), Some(deadline), None, None)
        }
        CodexChildStart::Tracked {
            dispatch,
            deadline,
            refused,
            window,
        } => (dispatch, None, deadline, Some(refused), window),
    };
    let starting = spawner.run(move || {
        let mut refused = false;
        let child = ChildTree::start_with(command, daemon_pid, |native| {
            check()?;
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if let Some(window) = window {
                window.begin_turn()?;
            }
            dispatch.send(()).map_err(|()| io::ErrorKind::Interrupted)?;
            // A wrapper failure can follow a successful spawn. Only the native
            // call itself can prove that the program never ran.
            native
                .spawn()
                .inspect_err(|error| refused = is_native_spawn_refusal(error))
        });
        (child, refused)
    });
    tokio::pin!(starting);
    if let (Some(cancel), Some(receiver)) = (cancel, &mut pending) {
        tokio::select! {
            result = &mut starting => return result?.0,
            () = cancel.cancelled() => {
                receiver.close();
                if receiver.try_recv().is_err() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                // A dispatched command still belongs to the waiting caller.
            }
        }
    }
    let (child, refused) = starting.await?;
    if let Some(receipt) = refusal {
        *receipt = refused;
    }
    child
}

/// Ask the tree to stop, then kill any survivors and reap the child. Fails
/// with the ask's, wait's or end's error. Report a confirmed reap even if
/// an earlier stop request failed.
pub(crate) async fn stop_codex_child_tree(
    child: &mut ChildTree,
    grace: Duration,
    reaped: impl FnOnce(),
) -> io::Result<()> {
    let asked = child.ask_tree_to_stop().await;
    let waited = match asked {
        Ok(()) => tokio::time::timeout(grace, child.wait_for_exit())
            .await
            .unwrap_or(Ok(())),
        Err(error) => Err(error),
    };
    let ended = child.end_tree().await;
    if ended.is_ok() {
        reaped();
    }
    waited.and(ended)
}
