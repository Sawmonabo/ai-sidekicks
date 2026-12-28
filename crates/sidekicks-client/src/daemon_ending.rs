//! The one ending of the daemon for a stop or a restart, which the command line and the desktop's
//! main process share. It reads the process the daemon runs as and pins it, so no process given its
//! id later is ever signaled; asks the daemon to flush, then sends the stop or the restart and
//! gives the daemon's own drain its whole bound to end the process; only a process still running
//! after that is ended by the system. A failed send, broken link or refusal starts termination
//! immediately, with the rest of the drain included in the grace before the kill. A daemon
//! repairing its database file is stopped on the link it refused and waited for, within the drain
//! bound, until it closes that link and its listener disappears. Only an absent listener counts
//! as already stopped. Once the daemon ends, remove its stale `stopping` record from the
//! status file so a later reader cannot mistake it for a stop still under way.

use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures::future::Either;
use serde::Deserialize;
use sidekicks_contracts::daemon::idle_restart::{
    DaemonIdleRestartRequest, DaemonIdleRestartSubscribe,
};
use sidekicks_contracts::daemon::lifecycle::{
    DAEMON_STOP_DRAIN_BOUND_MS, DaemonFlush, DaemonRestart, DaemonStop,
};
use sidekicks_contracts::daemon::status::DaemonStatusRead;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_platforms::service::{SelectedService, scheduled_service};
use sidekicks_platforms::{ChildEnd, PinnedProcess, pin_identified_process};
use sidekicks_std::file::{BlockingStepError, run_on_blocking_thread};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use crate::daemon_connection::{
    DaemonConnection, DaemonConnector, DaemonEndpoint, LINK_REOPEN_BACKOFF_MS, OpenedConnection,
};
use crate::error::{ClientError, LinkFault};
use crate::service_status::{PendingStop, remove_stale_stopping};
use crate::transport::json_rpc::{CallScope, JsonRpcClient, RawReply, typed_request};
use crate::transport::link::LinkShared;
use crate::transport::subscription::Subscription;
use crate::{DAEMON_FLUSH_WAIT, DAEMON_KILL_GRACE};

/// Ends a pinned process: asks it to stop, then kills it once the grace passes without its exit.
/// Blocking; answers the end that took effect and fails with the system's error.
pub type ProcessEnding =
    Arc<dyn Fn(&PinnedProcess, Duration) -> io::Result<ChildEnd> + Send + Sync>;

/// What the daemon is asked to do before it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonEndingVerb {
    /// `daemon.stop`.
    Stop,
    /// `daemon.restart`; the caller starts the daemon again once it has ended.
    Restart,
}

/// The bounds the ending waits within and how it ends the daemon's process.
#[derive(Clone)]
pub struct DaemonEndingTerms {
    /// A restart chosen on a particular live process cannot follow a replacement.
    pub selected: Option<ProcessIdentity>,
    /// How long the flush may take before the ending goes on without its answer.
    pub flush_wait: Duration,
    /// How long after the stop or restart is sent the daemon's own drain may run.
    pub drain_bound: Duration,
    /// How long a process asked to stop has before it is killed.
    pub kill_grace: Duration,
    /// How the process still running after the drain is ended.
    pub end_process: ProcessEnding,
}

/// Which end took effect, so the caller can say what happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonEnd {
    /// The initial connection found no listener at the daemon's socket.
    NotRunning,
    /// A daemon repairing its database file took the stop or restart on the link it refused.
    StoppedWhileRepairing,
    /// The daemon's process ended by itself within the drain bound.
    Exited,
    /// The daemon's process was ended by the system: [`ChildEnd::Stop`] when it ended on the stop
    /// it was asked, [`ChildEnd::Kill`] when the kill ended it.
    Ended(ChildEnd),
    /// The process the daemon named is not running now, so nothing was waited on or ended; a daemon
    /// that speaks this client's protocol took the stop or restart, or closed its link instead.
    ProcessNotFound,
}

/// What the shared ending observed, before any service-manager or status cleanup.
pub struct DaemonEnding {
    /// Which end took effect.
    pub end: DaemonEnd,
    /// The selected service's manual stop, for callers resuming after their own stop.
    pub manual_stop: Option<String>,
}

/// Why the ending failed.
#[derive(Debug, thiserror::Error)]
pub enum DaemonEndingError {
    /// A call to the daemon failed: the connect, the status read, a stop or restart the daemon
    /// refused while its process could not be followed, or one sent on a repairing link.
    #[error("A call to the background service failed")]
    Client(#[from] ClientError),
    /// The daemon's status names no process identity this client reads.
    #[error("The background service's status names no process it runs as")]
    Identity(#[source] serde_json::Error),
    /// The daemon's process could not be pinned.
    #[error("The background service's process could not be read")]
    Pin(#[source] io::Error),
    /// The wait for the daemon's process to end failed.
    #[error("The wait for the background service's process to end failed")]
    Wait(#[source] io::Error),
    /// The system could not end the daemon's process.
    #[error("The background service's process could not be ended")]
    End(#[source] io::Error),
    /// The task ending the daemon's process stopped before it answered.
    #[error("The ending of the background service's process stopped")]
    EndTask(#[source] tokio::task::JoinError),
    /// The daemon repairing its database file took the stop or restart, but still held its link
    /// open or answered at its socket once the drain bound passed.
    #[error(
        "The background service took the request but still answered {} ms later",
        waited.as_millis()
    )]
    RepairingNotEnded {
        /// How long the ending waited.
        waited: Duration,
    },
    /// The daemon ended, but the status file's `stopping` record of a process that has ended could
    /// not be read or removed.
    #[error("The background service's record of its stop could not be cleared")]
    StaleStopRecord(#[source] BlockingStepError),
    /// The supervisor's record of the last deliberate stop could not be checked or written.
    #[error("The last stop of the background service could not be recorded")]
    ManualStop(#[source] BlockingStepError),
}

/// Ends the daemon at `endpoint` with `verb`, within `terms`, then removes its run folder's
/// `stopping` record where that record's process has ended; answers which end took effect. Fails
/// as [`DaemonEndingError`] names, including a failed connection unless the listener is absent.
pub async fn end_daemon(
    endpoint: DaemonEndpoint,
    verb: DaemonEndingVerb,
    terms: &DaemonEndingTerms,
) -> Result<DaemonEnding, DaemonEndingError> {
    let mut previous = if verb == DaemonEndingVerb::Stop {
        let endpoint = endpoint.clone();
        run_on_blocking_thread(move || {
            PendingStop::select(endpoint.checked_folder().map_err(io::Error::other)?)
        })
        .await
        .map_err(DaemonEndingError::ManualStop)?
    } else {
        None
    };
    let (end, manual_stop) = match end_reached_daemon(&endpoint, verb, terms, &mut previous).await?
    {
        EndingStep::Complete(end) => {
            // Complete a missing record after an orderly exit, repair or absent listener.
            let stop = if let Some(previous) = previous {
                let endpoint = endpoint.clone();
                let accepted = previous.accepted;
                let recorded = run_on_blocking_thread(move || {
                    previous.record(endpoint.checked_folder().map_err(io::Error::other)?)
                })
                .await
                .map_err(DaemonEndingError::ManualStop)?;
                // An absent listener still needs the requested Stop published,
                // but cannot authorize automatically resuming a linked restore.
                recorded.filter(|_| accepted)
            } else {
                None
            };
            (end, stop)
        }
        EndingStep::Terminate { process, kill_at } => {
            let stop = previous.map(|pending| (endpoint.clone(), pending));
            let (end, recorded) = end_process(terms, process, kill_at, stop).await?;
            (DaemonEnd::Ended(end), recorded)
        }
    };
    run_on_blocking_thread(move || {
        remove_stale_stopping(endpoint.checked_folder().map_err(io::Error::other)?)
    })
    .await
    .map_err(DaemonEndingError::StaleStopRecord)?;
    Ok(DaemonEnding { end, manual_stop })
}

/// Ends `process`, a daemon that never answered, through `terms`' ending at once, with a grace that
/// still covers the drain it may be running; answers the end that took effect. Fails as
/// [`DaemonEndingError::End`] and [`DaemonEndingError::EndTask`] name.
pub async fn end_unanswered_process(
    terms: &DaemonEndingTerms,
    process: PinnedProcess,
) -> Result<ChildEnd, DaemonEndingError> {
    end_process(
        terms,
        process,
        Instant::now() + terms.drain_bound + terms.kill_grace,
        None,
    )
    .await
    .map(|(end, _)| end)
}

/// Open the restart wait only on the caller's selected process. Recheck its
/// identity on the same socket that will take the request. A lost socket,
/// changed responder or failed status read must never restart a replacement.
pub async fn open_idle_restart(
    client: &JsonRpcClient,
    selected: &ProcessIdentity,
    params: &DaemonIdleRestartRequest,
) -> Result<(RawReply, Subscription<RawReply>), DaemonEndingError> {
    let link = client.current_link()?;
    let identity = timeout(
        crate::daemon_connection::HANDSHAKE_DEADLINE,
        read_process_identity(client, Some(&link)),
    )
    .await
    .map_err(|error| DaemonEndingError::Wait(io::Error::new(io::ErrorKind::TimedOut, error)))??;
    require_process(&identity, selected)?;
    let request = typed_request::<DaemonIdleRestartSubscribe>(params)?;
    Ok(client.subscribe_raw_on(request, Some(&link)).await?)
}

/// Finish the restart that closed admission on `process`. The service is
/// already draining, so never send a second restart or record a manual stop.
/// Return `None` for an orderly exit or the system's ending after the bound.
/// Fail if waiting for or ending this exact process failed.
pub async fn finish_idle_restart(
    terms: &DaemonEndingTerms,
    process: PinnedProcess,
) -> Result<Option<ChildEnd>, DaemonEndingError> {
    let drain_at = Instant::now() + terms.drain_bound;
    if let Ok(ended) = tokio::time::timeout_at(drain_at, process.wait_for_end()).await {
        ended.map_err(DaemonEndingError::Wait)?;
        return Ok(None);
    }
    end_process(terms, process, drain_at + terms.kill_grace, None)
        .await
        .map(|(end, _)| Some(end))
}

/// The real bounds, and the daemon's process ended alone, the lasting sessions it started spared.
impl Default for DaemonEndingTerms {
    fn default() -> Self {
        Self {
            selected: None,
            flush_wait: DAEMON_FLUSH_WAIT,
            drain_bound: Duration::from_millis(DAEMON_STOP_DRAIN_BOUND_MS),
            kill_grace: DAEMON_KILL_GRACE,
            end_process: Arc::new(PinnedProcess::stop_sparing_lasting_sessions),
        }
    }
}

/// An ending completed on the selected connection or requiring system termination.
enum EndingStep {
    Complete(DaemonEnd),
    Terminate {
        process: PinnedProcess,
        kill_at: Instant,
    },
}

/// Recheck the pre-dial selection on the answering link before sending a Stop.
async fn require_selected(
    endpoint: &DaemonEndpoint,
    previous: &mut Option<PendingStop>,
) -> Result<(), DaemonEndingError> {
    let endpoint = endpoint.clone();
    let selected = previous.take();
    *previous = Some(
        run_on_blocking_thread(move || {
            let selected = selected.ok_or_else(|| {
                io::Error::other("The background service appeared during the stop.")
            })?;
            selected.require_selected(endpoint.checked_folder().map_err(io::Error::other)?)?;
            Ok(selected)
        })
        .await
        .map_err(DaemonEndingError::ManualStop)?,
    );
    Ok(())
}

fn require_process(
    identity: &ProcessIdentity,
    selected: &ProcessIdentity,
) -> Result<(), DaemonEndingError> {
    if identity != selected {
        return Err(DaemonEndingError::Pin(io::Error::other(
            "The selected service changed before restart.",
        )));
    }
    Ok(())
}

/// Ends the daemon `endpoint` reaches with `verb`, within `terms`; answers which end took effect.
/// Fails as [`end_daemon`] does, the status file aside.
async fn end_reached_daemon(
    endpoint: &DaemonEndpoint,
    verb: DaemonEndingVerb,
    terms: &DaemonEndingTerms,
    previous: &mut Option<PendingStop>,
) -> Result<EndingStep, DaemonEndingError> {
    let connection = match DaemonConnection::connect_or_repairing(endpoint.clone()).await {
        Ok(OpenedConnection::Open(connection)) => connection,
        // The repairing daemon ends on either verb by itself; it has no process to follow here, so
        // the ending waits for its link to close and its socket to stop answering, within the
        // drain bound, before a start that follows can meet it.
        Ok(OpenedConnection::Repairing(repairing)) => {
            if terms.selected.is_some() {
                return Err(DaemonEndingError::Pin(io::Error::other(
                    "A repairing service cannot confirm the selected restart.",
                )));
            }
            if verb == DaemonEndingVerb::Stop {
                require_selected(endpoint, previous).await?;
            }
            let ending = async {
                match verb {
                    DaemonEndingVerb::Stop => {
                        repairing.stop().await?;
                        if let Some(pending) = previous {
                            pending.accepted = true;
                        }
                    }
                    DaemonEndingVerb::Restart => repairing.restart().await?,
                }
                wait_until_not_answering(endpoint).await
            };
            return match timeout(terms.drain_bound, ending).await {
                Ok(ended) => ended
                    .map(|()| EndingStep::Complete(DaemonEnd::StoppedWhileRepairing))
                    .map_err(DaemonEndingError::from),
                Err(_elapsed) => Err(DaemonEndingError::RepairingNotEnded {
                    waited: terms.drain_bound,
                }),
            };
        }
        Err(error) if error.is_not_listening() => {
            return Ok(EndingStep::Complete(DaemonEnd::NotRunning));
        }
        Err(error) => return Err(error.into()),
    };
    let client = connection.client().clone();
    let link = client.current_link()?;
    let identity = timeout(
        crate::daemon_connection::HANDSHAKE_DEADLINE,
        read_process_identity(&client, Some(&link)),
    )
    .await
    .map_err(|error| {
        tracing::debug!(
            error = &error as &dyn std::error::Error,
            "The service did not confirm its identity before shutdown"
        );
        ClientError::not_connected(LinkFault::Silent)
    })??;
    if let Some(selected) = &terms.selected {
        require_process(&identity, selected)?;
    }
    // Pinned before the flush, so a daemon that ends meanwhile is still followed and a process
    // given its id afterwards is never signaled.
    let process = pin_identified_process(&identity).map_err(DaemonEndingError::Pin)?;
    if verb == DaemonEndingVerb::Stop {
        require_selected(endpoint, previous).await?;
    }
    let compatible = connection.initialize_response().compatible;
    if compatible {
        flush(&client, Some(&link), terms.flush_wait).await;
    }
    let drain_at = Instant::now() + terms.drain_bound;
    let kill_at = drain_at + terms.kill_grace;
    let answered = if compatible {
        let mut answer = pin!(send(&client, &link, verb));
        let mut ended = pin!(async {
            match &process {
                Some(process) => process.wait_for_end().await,
                None => std::future::pending().await,
            }
        });
        let mut drained_at = pin!(sleep_until(drain_at));
        let mut answered = None;
        loop {
            tokio::select! {
                // Take a ready acknowledgment before a simultaneous process exit.
                biased;
                reply = &mut answer, if answered.is_none() => {
                    if let Some(pending) = previous.as_mut() {
                        pending.accepted = reply.is_ok();
                    }
                    answered = Some(reply);
                    if process.is_none() {
                        break;
                    }
                }
                end = &mut ended => {
                    end.map_err(DaemonEndingError::Wait)?;
                    client.abandon(LinkFault::Closed);
                    return Ok(EndingStep::Complete(DaemonEnd::Exited));
                }
                // Check for an already completed exit before forcing a failed call.
                () = std::future::ready(()), if matches!(answered, Some(Err(_))) => break,
                () = &mut drained_at => break,
            }
        }
        answered
    } else {
        // An incompatible daemon refuses every mutating call.
        None
    };
    drop(connection);
    client.abandon(LinkFault::Closed);

    let Some(process) = process else {
        return match answered {
            // A link that ended before the answer is the daemon leaving.
            None | Some(Ok(()) | Err(ClientError::Unavailable { .. })) => {
                Ok(EndingStep::Complete(DaemonEnd::ProcessNotFound))
            }
            Some(Err(error)) => Err(error.into()),
        };
    };
    Ok(EndingStep::Terminate { process, kill_at })
}

/// Checks a scheduled launch after the handshake. A competing detached process can answer on
/// the same socket, so compare its identity with a fresh manager read before reporting success.
/// Fails if the user service disappeared, changed, or is not the one answering.
pub async fn verify_scheduled_service(
    client: &JsonRpcClient,
    selected: SelectedService,
) -> io::Result<()> {
    let responder = timeout(
        crate::daemon_connection::HANDSHAKE_DEADLINE,
        read_process_identity(client, None),
    )
    .await
    .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
    .map_err(io::Error::other)?;
    verify_scheduled_responder(selected, responder)
        .await
        .map(drop)
}

/// Checks the selected registration and answering process. During a reconnect the status
/// request must use the candidate link alone, before any queued calls can reach it.
pub(crate) async fn verify_responder_on(
    client: &JsonRpcClient,
    selected: Option<SelectedService>,
    desktop: Option<&ReleaseVersion>,
    link: &Arc<LinkShared>,
) -> io::Result<(ProcessIdentity, bool)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DesktopStatus {
        process_identity: ProcessIdentity,
        version: ReleaseVersion,
    }
    let (responder, different_release) = if let Some(expected) = desktop {
        let status: DesktopStatus = read_status(client, Some(link))
            .await
            .map_err(io::Error::other)?;
        (status.process_identity, &status.version != expected)
    } else {
        (
            read_process_identity(client, Some(link))
                .await
                .map_err(io::Error::other)?,
            false,
        )
    };
    let verified = if let Some(selected) = selected {
        verify_scheduled_responder(selected, responder).await?
    } else {
        responder
    };
    Ok((verified, different_release))
}

async fn verify_scheduled_responder(
    selected: SelectedService,
    responder: ProcessIdentity,
) -> io::Result<ProcessIdentity> {
    let schedule = scheduled_service().ok_or(io::ErrorKind::Unsupported)?;
    tokio::task::spawn_blocking(move || {
        let startup = schedule.service.read()?;
        selected.check(&startup)?;
        startup.process.verify(&responder)?;
        Ok(responder)
    })
    .await
    .map_err(io::Error::other)?
}

/// The process the daemon runs as, read from its status as that one member alone, so a daemon on a
/// protocol this client cannot speak, whose other members may not read here, still names it.
async fn read_process_identity(
    client: &JsonRpcClient,
    link: Option<&Arc<LinkShared>>,
) -> Result<ProcessIdentity, DaemonEndingError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct StatusProcess {
        process_identity: ProcessIdentity,
    }
    Ok(read_status::<StatusProcess>(client, link)
        .await?
        .process_identity)
}

/// Read the lifecycle fields needed across protocol versions. Fail if the selected
/// link is lost or the service cannot provide those fields.
pub(crate) async fn read_status<T: serde::de::DeserializeOwned>(
    client: &JsonRpcClient,
    link: Option<&Arc<LinkShared>>,
) -> Result<T, DaemonEndingError> {
    let request = typed_request::<DaemonStatusRead>(&EmptyPayload {})?;
    let reply = match link {
        Some(link) => client.call_raw_on(request, link).await?,
        None => {
            client
                .call_raw(CallScope::Client, request, &CancellationToken::new())
                .await?
        }
    };
    serde_json::from_str(reply.json.get()).map_err(DaemonEndingError::Identity)
}

/// Asks the daemon `connector` reaches to make every pending write durable, waiting at most
/// `flush_wait`, for a caller about to end it some other way than [`end_daemon`]. An absent
/// listener or a daemon repairing its database file has nothing to flush. A flush that
/// fails or takes longer is logged as the ending's is. Fails as the connect fails otherwise.
pub async fn flush_daemon<C: DaemonConnector>(
    connector: C,
    flush_wait: Duration,
) -> Result<(), ClientError> {
    match DaemonConnection::connect_or_repairing(connector).await {
        Ok(OpenedConnection::Open(connection)) => {
            flush(connection.client(), None, flush_wait).await;
            connection.close().await;
            Ok(())
        }
        Ok(OpenedConnection::Repairing(_)) => Ok(()),
        Err(error) if error.is_not_listening() => Ok(()),
        Err(error) => Err(error),
    }
}

/// Asks the daemon to make every pending write durable, waiting at most `flush_wait`; a flush that
/// fails or takes longer is logged and the ending goes on, since the daemon's drain writes too.
async fn flush(client: &JsonRpcClient, link: Option<&Arc<LinkShared>>, flush_wait: Duration) {
    let answer = match link {
        Some(link) => Either::Left(client.call_on::<DaemonFlush>(&EmptyPayload {}, link)),
        None => Either::Right(client.call::<DaemonFlush>(&EmptyPayload {})),
    };
    match timeout(flush_wait, answer).await {
        Ok(Ok(_flushed)) => {}
        Ok(Err(error)) => tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "The background service's flush before its stop failed"
        ),
        Err(_elapsed) => {
            tracing::warn!("The background service did not flush within the wait before its stop");
        }
    }
}

/// Wait for the listener to disappear using the reconnect schedule, repeating
/// its last interval. Any other connection failure ends the wait with that error.
async fn wait_until_not_answering<C: DaemonConnector>(connector: &C) -> Result<(), ClientError> {
    let last_wait = LINK_REOPEN_BACKOFF_MS[LINK_REOPEN_BACKOFF_MS.len() - 1];
    let mut waits = LINK_REOPEN_BACKOFF_MS.iter().copied();
    loop {
        match connector.open_stream().await {
            Err(error) if error.is_not_listening() => return Ok(()),
            Err(error) => return Err(error),
            Ok(_answering) => {}
        }
        let wait = waits.next().unwrap_or(last_wait);
        sleep(Duration::from_millis(wait)).await;
    }
}

/// Sends `verb`; settles once the daemon took it.
async fn send(
    client: &JsonRpcClient,
    link: &Arc<LinkShared>,
    verb: DaemonEndingVerb,
) -> Result<(), ClientError> {
    let answer = match verb {
        DaemonEndingVerb::Stop => {
            Either::Left(client.call_on::<DaemonStop>(&EmptyPayload {}, link))
        }
        DaemonEndingVerb::Restart => {
            Either::Right(client.call_on::<DaemonRestart>(&EmptyPayload {}, link))
        }
    };
    answer.await.map(|_accepted| ())
}

/// Commit a deliberate Stop before signaling. The same blocking operation owns
/// both steps, even when Ctrl-C drops the caller while the signal is in flight.
async fn end_process(
    terms: &DaemonEndingTerms,
    process: PinnedProcess,
    kill_at: Instant,
    stop: Option<(DaemonEndpoint, PendingStop)>,
) -> Result<(ChildEnd, Option<String>), DaemonEndingError> {
    let ending = Arc::clone(&terms.end_process);
    tokio::task::spawn_blocking(move || {
        let recorded = if let Some((endpoint, pending)) = stop {
            endpoint
                .checked_folder()
                .map_err(io::Error::other)
                .and_then(|run| pending.record(run))
                .map_err(|error| DaemonEndingError::ManualStop(BlockingStepError::Step(error)))?
        } else {
            None
        };
        let end = ending(&process, kill_at.saturating_duration_since(Instant::now()))
            .map_err(DaemonEndingError::End)?;
        Ok((end, recorded))
    })
    .await
    .map_err(DaemonEndingError::EndTask)?
}
