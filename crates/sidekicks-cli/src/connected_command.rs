//! The run of a command that calls the daemon: a current-thread runtime of its own, built only
//! for that command so `--help` and `--version` start none, a connection to this machine's daemon,
//! and the person's Ctrl-C turned into a cancel of what the command waits on.

use anyhow::Context as _;
use sidekicks_client::daemon_connection::{DaemonConnection, DaemonEndpoint};
use sidekicks_client::error::ClientError;
use sidekicks_platforms::{CtrlCListener, DaemonInstance, ctrl_c};
use tokio_util::sync::CancellationToken;

use crate::exit_codes::{ProcessEnding, exit_code_for_failure};

/// Run `body` on the instance's daemon, giving it until the second Ctrl-C to clean up.
/// Propagate connection and command failures, or `ClientError::Canceled` on Ctrl-C
/// even if the operation already took effect.
pub(crate) fn run_connected<T>(
    instance: &DaemonInstance,
    body: impl AsyncFnOnce(&DaemonConnection, &CancellationToken) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    run_listening_for_ctrl_c(async |ctrl_c| {
        let endpoint = daemon_endpoint(instance)?;
        let connection = tokio::select! {
            biased;
            _ = ctrl_c.recv() => return Err(ClientError::Canceled.into()),
            connected = DaemonConnection::connect(endpoint) => connected?,
        };
        let cancel = CancellationToken::new();
        let outcome = tokio::select! {
            biased;
            () = cancel_on_ctrl_c(ctrl_c, &cancel) => Err(ClientError::Canceled.into()),
            outcome = body(&connection, &cancel) => outcome,
        };
        connection.close().await;
        if cancel.is_cancelled() {
            Err(ClientError::Canceled.into())
        } else {
            outcome
        }
    })
}

/// Resolves the run folder and connection address for the given daemon instance.
pub(crate) fn daemon_endpoint(instance: &DaemonInstance) -> anyhow::Result<DaemonEndpoint> {
    DaemonEndpoint::for_instance(instance)
        .context("could not find where the background service listens")
}

/// Runs `body` on the command's own runtime with the person's Ctrl-C taken first, so a Ctrl-C
/// from then on reaches `body` through the listener instead of ending the process. Where `body`
/// ends as canceled by a Ctrl-C, the runtime is left without waiting on its blocking work, since
/// the person asked the command to stop now. Fails as the runtime's start, the listener or `body`
/// does.
pub(crate) fn run_listening_for_ctrl_c<T>(
    body: impl AsyncFnOnce(&mut CtrlCListener) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the command's runtime")?;
    let outcome = runtime.block_on(async {
        let mut ctrl_c = ctrl_c().context("could not listen for Ctrl-C")?;
        body(&mut ctrl_c).await
    });
    if let Err(failure) = &outcome
        && matches!(exit_code_for_failure(failure), Ok(ProcessEnding::CtrlC))
    {
        runtime.shutdown_background();
    }
    outcome
}

/// Cancels `cancel` at the first Ctrl-C and answers at the second, so a command whose daemon is
/// slow to answer the cancel still ends when the person presses Ctrl-C again.
pub(crate) async fn cancel_on_ctrl_c(ctrl_c: &mut CtrlCListener, cancel: &CancellationToken) {
    // The listener answers `None` only once the runtime shuts down, which it cannot while the
    // command runs on it.
    ctrl_c.recv().await;
    cancel.cancel();
    ctrl_c.recv().await;
}

#[cfg(test)]
mod tests {
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use sidekicks_client::error::ClientError;

    use super::run_listening_for_ctrl_c;

    // Fails when a canceled command's runtime is dropped plainly: the drop then waits for the
    // blocking read still under way, so the command outlives the person's Ctrl-C by the read.
    #[test]
    fn a_canceled_run_does_not_wait_for_its_blocking_work() {
        let started = Instant::now();
        let ended = run_listening_for_ctrl_c(async |_ctrl_c| -> anyhow::Result<()> {
            let (has_started, started_reading) = tokio::sync::oneshot::channel();
            drop(tokio::task::spawn_blocking(move || {
                has_started
                    .send(())
                    .expect("the run waits for the read's start");
                sleep(Duration::from_secs(10));
            }));
            // The blocking work is under way before the cancel, as a stalled read would be.
            started_reading.await.expect("the read starts");
            Err(ClientError::Canceled.into())
        });
        assert!(ended.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the canceled run waited {:?}",
            started.elapsed()
        );
    }
}
