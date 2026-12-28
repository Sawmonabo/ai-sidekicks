//! The run of a command that calls the daemon: a current-thread runtime of its own, built only
//! for that command so `--help` and `--version` start none, a connection to this machine's daemon,
//! and the person's Ctrl-C turned into a cancel of what the command waits on.

use std::ffi::OsString;

use anyhow::Context as _;
use sidekicks_client::daemon_connection::{ConnectionState, DaemonConnection, DaemonEndpoint};
use sidekicks_client::error::{ClientError, LinkFault};
use sidekicks_client::transport::json_rpc::CallScope;
use sidekicks_contracts::jsonrpc::message::ConnectionUnavailableReason;
use sidekicks_platforms::wsl::{GuestCli, HostCli};
use sidekicks_platforms::{CtrlCListener, DaemonInstance, can_open_browser_here, ctrl_c};
use tokio_util::sync::CancellationToken;

use crate::commands::one_line;
use crate::exit_codes::{ExitCode, ProcessEnding, exit_code_for_failure};

/// What the command may do if the installed distribution has no listener.
#[derive(Clone, Copy)]
pub(crate) enum MissingGateway {
    /// Ask Windows to start the distribution, then use its socket.
    Start,
    /// Report the host's own state without waking a distribution.
    Status {
        /// Request the host's status as JSON.
        json: bool,
    },
    /// Windows owns a sign-in when the service itself needs to start.
    Login {
        /// Require a pasted code even when the terminal can open a browser.
        no_browser: bool,
    },
    /// Windows owns a sign-out when the service itself needs to start.
    Logout,
    /// Windows owns this computer's switch even when the service is stopped.
    Reach {
        /// Requested Remote Control setting for this computer.
        enabled: bool,
        /// Request the host's receipt as JSON.
        json: bool,
    },
}

enum Destination {
    Service(DaemonConnection),
    Windows(HostCli, Vec<OsString>),
}

/// Resolve the host and its arguments before taking over the terminal. Only a
/// cancellation or a failed lookup, translation or launch returns.
pub(crate) fn run_on_host(
    guest: GuestCli,
    arguments: impl Future<Output = anyhow::Result<Vec<OsString>>>,
) -> anyhow::Result<ExitCode> {
    run_listening_for_ctrl_c(async move |ctrl_c| {
        let (host, arguments) = interruptible(ctrl_c, async {
            Ok((guest.host_cli().await?, arguments.await?))
        })
        .await?;
        Err(host.run(&arguments).into())
    })
}

/// Drop the operation on Ctrl-C, giving the signal priority over a simultaneous
/// result. Fails with `ClientError::Canceled` or the operation's own error.
pub(crate) async fn interruptible<T>(
    ctrl_c: &mut CtrlCListener,
    operation: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::select! {
        biased;
        _ = ctrl_c.recv() => Err(ClientError::Canceled.into()),
        result = operation => result,
    }
}

/// Start the terminal listener through the distribution's installed CLI.
/// Fails on cancellation or if Windows could not start the listener.
pub(crate) fn start_terminal_bridge(guest: GuestCli) -> anyhow::Result<ExitCode> {
    let (_, wake) = run_listening_for_ctrl_c(async |ctrl_c| {
        interruptible(ctrl_c, async { Ok(guest.start_gateway().await?) }).await
    })?;
    if !wake.status.success() {
        anyhow::bail!(bridge_failure(&wake));
    }
    Ok(ExitCode::Success)
}

fn bridge_failure(wake: &std::process::Output) -> String {
    let details = one_line(String::from_utf8_lossy(&wake.stderr).trim());
    let mut message = format!("the Windows CLI ended with {}", wake.status);
    if !details.is_empty() {
        message.push_str(": ");
        message.push_str(&details);
    }
    message
}

/// Run `body` on the instance's daemon, giving it until the second Ctrl-C to clean up.
/// Propagate connection and command failures, or `ClientError::Canceled` on Ctrl-C
/// even if the operation already took effect.
pub(crate) fn run_connected<T>(
    instance: &DaemonInstance,
    guest: Option<GuestCli>,
    missing: MissingGateway,
    body: impl AsyncFnOnce(&DaemonConnection, &CancellationToken) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    run_listening_for_ctrl_c(async |ctrl_c| {
        let endpoint = daemon_endpoint(instance, ctrl_c).await?;
        let connection = match interruptible(ctrl_c, connect(endpoint, guest, missing)).await? {
            Destination::Service(connection) => connection,
            Destination::Windows(host, arguments) => return Err(host.run(&arguments).into()),
        };
        let mut state = connection.state_changes();
        let outcome = with_cancellation(ctrl_c, async |cancel| {
            tokio::select! {
                biased;
                // Preserve a completed reply, including a command's uncertain-write warning.
                result = body(&connection, cancel) => result,
                // A prompt or local file read can be waiting without a pending RPC.
                _ = state.wait_for(|status| status.state == ConnectionState::Down) => {
                    Err(ClientError::link_down(LinkFault::Closed).into())
                }
            }
        })
        .await;
        connection.close().await;
        outcome
    })
}

/// Only an absent socket is evidence of a stopped listener. Never switch clients
/// after a refusal, an uncertain handshake or a lost reply to the command.
async fn connect(
    endpoint: DaemonEndpoint,
    guest: Option<GuestCli>,
    missing: MissingGateway,
) -> anyhow::Result<Destination> {
    let first = DaemonConnection::connect(endpoint.clone()).await;
    let Some(guest) = guest else {
        return Ok(Destination::Service(first?));
    };
    if !matches!(&first, Err(error) if error.is_not_listening()) {
        return Ok(Destination::Service(first?));
    }
    if let MissingGateway::Status { json } = missing {
        let mut arguments = vec![OsString::from("daemon"), OsString::from("status")];
        if json {
            arguments.push("--json".into());
        }
        return Ok(Destination::Windows(guest.host_cli().await?, arguments));
    }

    // The terminal listener can fail after RPC has already bound. Try the socket
    // once more even if the Windows CLI reported that failure.
    let (host, wake) = guest.start_gateway().await?;
    match DaemonConnection::connect(endpoint).await {
        Ok(connection) => Ok(Destination::Service(connection)),
        Err(error) if error.is_not_listening() && !wake.status.success() => {
            // A refusal or a dropped link must never start the account service.
            if wake.status.code() == Some(i32::from(ExitCode::Unavailable.code()))
                && matches!(
                    serde_json::from_slice(&wake.stdout),
                    Ok(ConnectionUnavailableReason::NotListening)
                )
            {
                match missing {
                    MissingGateway::Login { no_browser } => {
                        let mut arguments =
                            vec![OsString::from("account"), OsString::from("login")];
                        if no_browser || !tokio::task::spawn_blocking(can_open_browser_here).await?
                        {
                            arguments.push("--no-browser".into());
                        }
                        return Ok(Destination::Windows(host, arguments));
                    }
                    MissingGateway::Logout => {
                        return Ok(Destination::Windows(
                            host,
                            vec!["account".into(), "logout".into()],
                        ));
                    }
                    MissingGateway::Reach { enabled, json } => {
                        let mut arguments = vec![
                            "device".into(),
                            "reach".into(),
                            crate::commands::on_off(enabled).into(),
                        ];
                        if json {
                            arguments.push("--json".into());
                        }
                        return Ok(Destination::Windows(host, arguments));
                    }
                    MissingGateway::Status { .. } | MissingGateway::Start => {
                        return Err(error.into());
                    }
                }
            }
            Err(anyhow::Error::from(error).context(bridge_failure(&wake)))
        }
        Err(error) => Err(error.into()),
    }
}

/// Resolve the instance's run folder off the command thread. Fails on Ctrl-C or
/// when the address cannot be read safely. Only the lookup can outlive a cancellation.
pub(crate) async fn daemon_endpoint(
    instance: &DaemonInstance,
    ctrl_c: &mut CtrlCListener,
) -> anyhow::Result<DaemonEndpoint> {
    interruptible(ctrl_c, async {
        let instance = instance.clone();
        tokio::task::spawn_blocking(move || DaemonEndpoint::for_instance(&instance))
            .await?
            .map(|endpoint| endpoint.with_call_scope(CallScope::CurrentLink))
            .context("could not find where the background service listens")
    })
    .await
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

/// Let the command clean up after the first Ctrl-C until the second. A prompt
/// answered at the same time as Ctrl-C must never authorize the next step.
/// Fails as the command does or with `ClientError::Canceled` on either Ctrl-C.
pub(crate) async fn with_cancellation<T>(
    ctrl_c: &mut CtrlCListener,
    body: impl AsyncFnOnce(&CancellationToken) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let cancel = CancellationToken::new();
    let interrupt = async {
        ctrl_c.recv().await;
        cancel.cancel();
        ctrl_c.recv().await;
    };
    let outcome = tokio::select! {
        biased;
        () = interrupt => return Err(ClientError::Canceled.into()),
        outcome = async {
            if cancel.is_cancelled() {
                return Err(ClientError::Canceled.into());
            }
            body(&cancel).await
        } => outcome,
    };
    if cancel.is_cancelled() {
        Err(ClientError::Canceled.into())
    } else {
        outcome
    }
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
