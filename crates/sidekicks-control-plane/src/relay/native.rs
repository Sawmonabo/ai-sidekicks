//! On the single-process relay each connection has one reader and one writer. Waiting for
//! another socket's queue never holds the account index or prevents this socket draining.

use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use sidekicks_contracts::relay::forwarding::{PING, PONG, SILENCE_SECONDS};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use super::{Admission, Connection, End, Transfer};
use crate::account::Sockets;
use crate::account_store::SharedAccountStore;
use crate::server::log_internal_failure;
use crate::server::router::ControlPlaneRefusal;

#[cfg(feature = "self-host")]
mod ports;

const MAX_SILENCE: Duration = Duration::from_secs(SILENCE_SECONDS);

/// Bounded per-socket queue plus a separate stop signal that cuts through queued data.
#[derive(Clone)]
pub(crate) struct Outlet {
    messages: mpsc::Sender<Message>,
    end: watch::Sender<Option<End>>,
    #[cfg(feature = "self-host")]
    ports: ports::Ports,
}

impl Outlet {
    /// Only the first close decides the reason, even while the owner is still draining.
    pub(crate) fn close(&self, _: &Connection, end: End) {
        self.stop(end);
    }

    fn stop(&self, end: End) {
        self.end.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(end);
            true
        });
    }

    /// A control frame is ordered with the traffic it gates. If even that one frame
    /// cannot fit, refuse the overloaded connection instead of losing the change.
    pub(crate) fn announce(&self, socket: &Connection, open: bool) {
        if !socket
            .announcement(open)
            .is_ok_and(|bytes| self.messages.try_send(Message::Binary(bytes)).is_ok())
        {
            self.stop(End::Overloaded);
        }
    }
}

/// Called only once the socket has actually upgraded.
pub(crate) async fn serve<S: SharedAccountStore>(
    sockets: Sockets<S>,
    admission: Admission,
    mut stream: WebSocket,
) {
    // Even a queue of maximum-sized envelopes is bounded to just over 512 KiB.
    let (messages, mut output) = mpsc::channel(8);
    let (end, mut closed) = watch::channel(None);
    let outlet = Outlet {
        messages,
        end,
        #[cfg(feature = "self-host")]
        ports: ports::Ports::default(),
    };
    let socket = match sockets.connect(admission, outlet.clone()).await {
        Ok(socket) => socket,
        Err(error) => {
            let end = if matches!(
                error,
                ControlPlaneRefusal::MachineUnreachable | ControlPlaneRefusal::Internal(_)
            ) {
                End::Closed
            } else {
                End::Revoked
            };
            let _closed = timeout(Duration::from_secs(1), stream.send(close_message(end))).await;
            return;
        }
    };
    let (mut sink, mut input) = stream.split();
    let reason = {
        let reader = async {
            loop {
                let result = timeout(MAX_SILENCE, async {
                    match input.next().await {
                        Some(Ok(Message::Binary(bytes))) => {
                            forward(&sockets, &socket, &outlet, bytes).await
                        }
                        Some(Ok(Message::Text(text))) if text.as_str() == PING => outlet
                            .messages
                            .send(Message::Text(PONG.into()))
                            .await
                            .map_err(|_error| End::Closed),
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => Ok(()),
                        _ => Err(End::Closed),
                    }
                })
                .await;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(reason)) => break reason,
                    Err(_) => break End::Closed,
                }
            }
        };
        let writer = async {
            while let Some(message) = output.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
            End::Closed
        };
        tokio::select! {
            biased;
            _ = closed.changed() => (*closed.borrow()).unwrap_or(End::Closed),
            reason = reader => reason,
            reason = writer => reason,
        }
    };
    drop(output);
    if let Err(error) = sockets.disconnected(socket.user, [socket.route]).await {
        log_internal_failure(None, &error);
    }
    let _closed = timeout(Duration::from_secs(1), sink.send(close_message(reason))).await;
}

fn close_message(end: End) -> Message {
    let (code, reason) = end.close();
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

async fn forward<S: SharedAccountStore>(
    sockets: &Sockets<S>,
    socket: &Connection,
    source: &Outlet,
    bytes: Bytes,
) -> Result<(), End> {
    if source.end.borrow().is_some() {
        return Err(End::Closed);
    }
    let (device, bytes) = match socket.transfer(bytes).map_err(|_error| End::Closed)? {
        Transfer::ToDevice(route, bytes) => (Some(route), bytes),
        Transfer::ToMachine(bytes) => (None, bytes),
        Transfer::Close(route, reason) => {
            if let Some(device) = sockets.destination(socket, Some(route)) {
                device.stop(reason);
            }
            #[cfg(feature = "self-host")]
            source.ports.close(route);
            return Ok(());
        }
    };
    // Replies for a displaced device can race its Close. They never reach the new socket.
    let Some(recipient) = sockets.destination(socket, device) else {
        if device.is_none() {
            return Err(End::Closed);
        }
        #[cfg(feature = "self-host")]
        if let Some(route) = device {
            source.ports.deliver(route, bytes);
        }
        return Ok(());
    };
    let frame = Message::Binary(bytes);
    if device.is_some() {
        // The shared machine reader cannot wait on one stalled phone at the expense
        // of all other routes. End just the saturated socket and announce its close.
        if let Err(mpsc::error::TrySendError::Full(_)) = recipient.messages.try_send(frame) {
            recipient.stop(End::Overloaded);
        }
        return Ok(());
    }
    recipient
        .messages
        .send(frame)
        .await
        .map_err(|_error| End::Closed)
}
