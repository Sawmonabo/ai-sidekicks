//! The wait for a daemon that is starting: the handshake is tried again after a pause that starts
//! at 50 ms and doubles to at most 1,000 ms, until it is answered or a deadline passes, so a daemon
//! still binding its socket or writing its token is waited for with about 14 connects in 10 s. A
//! daemon repairing its database file is alive and busy, so each of its answers moves the deadline
//! on; the caller's own future, such as a started child's exit, ends the wait first.

use std::future::Future;
use std::io;
use std::pin::pin;
use std::time::Duration;

use sidekicks_contracts::daemon::recovery::DaemonRepairingDetails;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use tokio::time::{Instant, sleep};

use super::{DaemonConnection, DaemonConnector};
use crate::error::{ClientError, LinkFault};

/// The first pause between handshakes; each pause after it doubles.
pub const FIRST_PAUSE: Duration = Duration::from_millis(50);

/// The longest pause between handshakes.
pub const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// How the wait for a starting daemon ended without failing.
pub enum HandshakeWaitEnd<T> {
    /// The daemon answered the handshake.
    Connected(DaemonConnection),
    /// The caller's future finished first, with its output.
    Ended(T),
}

/// Connects through `connector` again and again until the daemon answers the handshake, while
/// `deadline` has not passed since the wait began or since the daemon's latest `daemon.repairing`
/// answer (`HANDSHAKE_DEADLINE` where the caller sets none); hands each such answer's details to
/// `on_repairing` once, and ends as soon as `ended_early` finishes. If the deadline interrupts
/// a handshake, return `notConnected`. During backoff, return the last completed attempt's
/// failure. Other errors such as an unsafe run folder end the wait immediately.
pub async fn wait_for_handshake<C, F>(
    connector: C,
    deadline: Duration,
    mut on_repairing: impl FnMut(DaemonRepairingDetails),
    ended_early: F,
) -> Result<HandshakeWaitEnd<F::Output>, ClientError>
where
    C: DaemonConnector + Clone,
    F: Future,
{
    let mut ended_early = pin!(ended_early);
    let mut gives_up = pin!(sleep(deadline));
    let mut pause = FIRST_PAUSE;
    loop {
        let failure = tokio::select! {
            outcome = DaemonConnection::connect(connector.clone()) => match outcome {
                Ok(connection) => return Ok(HandshakeWaitEnd::Connected(connection)),
                Err(failure) => failure,
            },
            output = &mut ended_early => return Ok(HandshakeWaitEnd::Ended(output)),
            () = &mut gives_up => return Err(ClientError::not_connected(LinkFault::Silent)),
        };
        if let ClientError::Remote(refusal) = &failure
            && let Some(details) = refusal.repairing_details()
        {
            gives_up.as_mut().reset(Instant::now() + deadline);
            on_repairing(details);
        } else if !is_not_ready_yet(&failure) {
            return Err(failure);
        }
        tokio::select! {
            biased;
            output = &mut ended_early => return Ok(HandshakeWaitEnd::Ended(output)),
            () = &mut gives_up => return Err(failure),
            () = sleep(pause) => {}
        }
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// Whether to keep retrying during a bounded startup wait, including when the daemon
/// is replacing its token. For evidence that no listener exists before starting or
/// stopping a service, use [`ClientError::is_not_listening`].
pub fn is_not_ready_yet(failure: &ClientError) -> bool {
    match failure {
        ClientError::Unavailable { .. } => true,
        ClientError::Token { source, .. } => source.kind() == io::ErrorKind::NotFound,
        ClientError::Remote(refusal) => refusal.is_refusal(RefusalCode::AuthTokenInvalid),
        ClientError::Reply { .. }
        | ClientError::Request { .. }
        | ClientError::Canceled
        | ClientError::ScheduledService(_)
        | ClientError::RunFolder(_) => false,
    }
}
