//! Monitor the active link. Only a reconnecting client owns a retry schedule.

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::daemon::lifecycle::DaemonPing;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep_until};

use super::{
    ConnectionState, ConnectionStatus, DaemonConnector, LINK_REOPEN_BACKOFF_MS, LINK_REOPEN_WINDOW,
    LOST_AFTER, QUIET_AFTER, open_link,
};
use crate::error::{ClientError, LinkFault};
use crate::transport::json_rpc::JsonRpcClient;
use crate::transport::link::Link;

/// Watch the first link through loss. Without a retry handle, fail every waiting call
/// immediately. Otherwise hold calls through each reconnect window until it succeeds or expires.
pub(super) async fn supervise<C: DaemonConnector>(
    client: JsonRpcClient,
    connector: C,
    first_link: Link,
    state: Arc<watch::Sender<ConnectionStatus>>,
    retry: Option<Arc<Notify>>,
) {
    let mut link = first_link;
    loop {
        let fault = watch_link(&client, &link, &state).await;
        let Some(retry) = &retry else {
            client.abandon(fault);
            state.send_modify(|status| status.state = ConnectionState::Down);
            return;
        };
        state.send_modify(|status| {
            status.state = ConnectionState::Reconnecting {
                was_silent: matches!(fault, LinkFault::Silent),
            };
        });
        let (status, reopened) = loop {
            match reopen_on_schedule(&client, &connector, &fault).await {
                Ok(opened) => break opened,
                Err(LinkFault::DeviceChanged) => {
                    client.abandon(LinkFault::DeviceChanged);
                    state.send_modify(|status| status.state = ConnectionState::DeviceChanged);
                    return;
                }
                Err(cause) => {
                    client.abandon(cause);
                    state.send_modify(|status| status.state = ConnectionState::Down);
                    retry.notified().await;
                }
            }
        };
        link = reopened;
        state.send_replace(status);
    }
}

/// Tries to open the link after each wait of [`LINK_REOPEN_BACKOFF_MS`], then after its last wait
/// again and again, while the attempt starts within [`LINK_REOPEN_WINDOW`]; answers the first link
/// that opens. A changed device ends the wait immediately. Expiry keeps the original fault.
async fn reopen_on_schedule<C: DaemonConnector>(
    client: &JsonRpcClient,
    connector: &C,
    fault: &LinkFault,
) -> Result<(ConnectionStatus, Link), LinkFault> {
    let gives_up_at = Instant::now() + LINK_REOPEN_WINDOW;
    let mut waits = LINK_REOPEN_BACKOFF_MS.iter().copied();
    let last_wait = LINK_REOPEN_BACKOFF_MS[LINK_REOPEN_BACKOFF_MS.len() - 1];
    loop {
        let wait = waits.next().unwrap_or(last_wait);
        let attempt_at = Instant::now() + Duration::from_millis(wait);
        if attempt_at >= gives_up_at {
            sleep_until(gives_up_at).await;
            return Err(fault.clone());
        }
        sleep_until(attempt_at).await;
        match open_link(client, connector).await {
            Ok(opened) => return Ok(opened),
            Err(ClientError::Canceled) if connector.scheduled_start().is_some() => {
                return Err(fault.clone());
            }
            Err(ClientError::Unavailable {
                cause: LinkFault::DeviceChanged,
                ..
            }) => return Err(LinkFault::DeviceChanged),
            Err(error) => tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "The connection to the background service could not be opened again"
            ),
        }
    }
}

/// Watches one link until it ends, answering why: after [`QUIET_AFTER`] with no frame it reports
/// the link quiet and sends `daemon.ping`, which takes no call slot; a frame, the ping's answer or
/// the daemon's refusal of it reports it open again, and once [`LOST_AFTER`] has passed with no
/// frame it closes the link as silent.
async fn watch_link(
    client: &JsonRpcClient,
    link: &Link,
    state: &watch::Sender<ConnectionStatus>,
) -> LinkFault {
    loop {
        tokio::select! {
            fault = link.ended() => return fault,
            () = sleep_until(link.last_frame_at() + QUIET_AFTER) => {}
        }
        // A frame that came while the timer ran moves the deadline on, and shows the link live.
        if Instant::now() < link.last_frame_at() + QUIET_AFTER {
            state.send_if_modified(|status| {
                let changed = status.state != ConnectionState::Open;
                status.state = ConnectionState::Open;
                changed
            });
            continue;
        }
        state.send_modify(|status| status.state = ConnectionState::Quiet);
        let ping = pin!(client.call_on::<DaemonPing>(&EmptyPayload {}, link.shared()));
        tokio::select! {
            fault = link.ended() => return fault,
            answer = ping => {
                match answer {
                    // A refusal is the daemon's own frame, so the link is live too.
                    Ok(EmptyPayload {}) | Err(ClientError::Remote(_)) => {
                        state.send_modify(|status| status.state = ConnectionState::Open);
                    }
                    // The link's end, which the next round reads, is the failure that counts.
                    Err(error) => tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "The link watch's ping failed"
                    ),
                }
            }
            () = sleep_until(link.last_frame_at() + LOST_AFTER) => {
                if Instant::now() >= link.last_frame_at() + LOST_AFTER {
                    link.close(LinkFault::Silent);
                    return LinkFault::Silent;
                }
                // A frame came while the timer ran: the link is live, and watched afresh.
                state.send_modify(|status| status.state = ConnectionState::Open);
            }
        }
    }
}
