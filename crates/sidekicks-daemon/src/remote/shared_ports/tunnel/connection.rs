//! One socket and one cursor per direction. A poll of the socket and its cursor update
//! are indivisible with respect to takeover. No lock spans an await.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::preview::port::{
    PORT_TUNNEL_CHUNK, PORT_TUNNEL_GRACE_SECONDS, PORT_TUNNEL_WINDOW, PortTunnelId,
    PreviewPortTunnelFrame, PreviewPortTunnelOpened, PreviewPortTunnelWriteRequest,
    PreviewPortTunnelWriteResponse,
};
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::{HandlerContext, HandlerError, TransportId};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncRead as _, AsyncWrite as _, ReadBuf};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::super::loopback::PortStream;
use super::{Authority, Opening, closed, invalid_offset};

pub(super) struct Connection {
    id: PortTunnelId,
    authority: Authority,
    end: CancellationToken,
    state: Mutex<State>,
    attachment_changed: Notify,
    credit: Notify,
}

struct State {
    socket: Option<PortStream>,
    link: Option<Link>,
    detached_until: Option<Instant>,
    // Client to server. The client retains anything not yet written.
    written: SafeInt<0>,
    finished: bool,
    // Server to client. The tail starts at acknowledged. A resume moves the
    // send cursor back to the start of this tail, without touching the socket.
    acknowledged: SafeInt<0>,
    offered: SafeInt<0>,
    tail: VecDeque<u8>,
    eof: bool,
}

struct Link {
    transport: TransportId,
    subscription: SubscriptionId,
    stop: CancellationToken,
    // Receipts pass a blocked write, but a second attachment cannot.
    writer: Arc<tokio::sync::Mutex<()>>,
}

struct Output {
    connection: Arc<Connection>,
    subscription: SubscriptionId,
    stop: CancellationToken,
    sent_eof: bool,
}

impl Connection {
    pub(super) fn new(
        id: PortTunnelId,
        socket: PortStream,
        authority: Authority,
        end: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            authority,
            end,
            state: Mutex::new(State {
                socket: Some(socket),
                link: None,
                detached_until: None,
                written: SafeInt::ZERO,
                finished: false,
                acknowledged: SafeInt::ZERO,
                offered: SafeInt::ZERO,
                tail: VecDeque::new(),
                eof: false,
            }),
            attachment_changed: Notify::new(),
            credit: Notify::new(),
        })
    }

    // No network read is needed to observe an unshare, revocation or grace expiry.
    pub(super) async fn serve(&self) {
        tokio::select! {
            () = self.end.cancelled() => {}
            () = self.authority.revoked() => {}
            () = self.expire() => {}
        }
        self.end.cancel();
        let mut state = lock(&self.state);
        state.socket = None;
        state.tail = VecDeque::new();
    }

    async fn expire(&self) {
        loop {
            let deadline = lock(&self.state).detached_until;
            if let Some(until) = deadline {
                tokio::select! {
                    () = self.attachment_changed.notified() => {}
                    () = tokio::time::sleep_until(until) => {
                        let state = lock(&self.state);
                        if state.detached_until == Some(until) {
                            self.end.cancel();
                            return;
                        }
                    }
                }
            } else {
                self.attachment_changed.notified().await;
            }
        }
    }

    fn active(&self) -> bool {
        !self.end.is_cancelled() && self.authority.active()
    }

    pub(super) fn attach(
        self: &Arc<Self>,
        context: &HandlerContext,
        subscription: SubscriptionId,
        resume: Option<SafeInt<0>>,
    ) -> Result<Opening, HandlerError> {
        let mut state = lock(&self.state);
        if !self.active()
            || !self.authority.owns(&context.origin)
            || context.cancellation.is_cancelled()
            || state
                .detached_until
                .is_some_and(|until| Instant::now() >= until)
        {
            return Err(closed());
        }
        if let Some(position) = resume {
            // Gateway transport ids increase on each connection. A delayed request from
            // the old link cannot reclaim a socket, even if teardown is still in flight.
            if state
                .link
                .as_ref()
                .is_none_or(|link| context.transport_id.0 <= link.transport.0)
            {
                return Err(closed());
            }
            if position < state.acknowledged {
                return Err(invalid_offset());
            }
            state.release(position)?;
            state.offered = position;
        }
        let stop = self.end.child_token();
        if let Some(previous) = state.link.replace(Link {
            transport: context.transport_id,
            subscription,
            stop: stop.clone(),
            writer: Arc::default(),
        }) {
            previous.stop.cancel();
        }
        state.detached_until = None;
        self.attachment_changed.notify_one();
        Ok((
            PreviewPortTunnelOpened {
                subscription_id: subscription,
                tunnel_id: self.id,
                received_offset: state.written,
            },
            Box::new(Output {
                connection: Arc::clone(self),
                subscription,
                stop,
                sent_eof: false,
            }),
        ))
    }

    fn check(&self, state: &State, context: &HandlerContext) -> Result<(), HandlerError> {
        if self.active()
            && self.authority.owns(&context.origin)
            && state.link.as_ref().is_some_and(|link| {
                link.transport == context.transport_id && !link.stop.is_cancelled()
            })
        {
            Ok(())
        } else {
            Err(closed())
        }
    }

    pub(super) fn close(&self, context: &HandlerContext) -> Result<(), HandlerError> {
        let mut state = lock(&self.state);
        self.check(&state, context)?;
        self.end.cancel();
        state.socket = None;
        Ok(())
    }

    pub(super) async fn write(
        &self,
        context: &HandlerContext,
        request: PreviewPortTunnelWriteRequest,
    ) -> Result<PreviewPortTunnelWriteResponse, HandlerError> {
        let (stop, _writer, attachment) = {
            let mut state = lock(&self.state);
            self.check(&state, context)?;
            let write = if let Some(bytes) = request.bytes {
                if request.offset != state.written {
                    return Err(invalid_offset());
                }
                if state.finished && !bytes.as_bytes().is_empty() {
                    return Err(closed());
                }
                let link = state.link.as_ref().ok_or_else(closed)?;
                let writer = Arc::clone(&link.writer)
                    .try_lock_owned()
                    .map_err(|_busy| invalid_offset())?;
                Some((link.stop.clone(), writer, bytes))
            } else {
                None
            };
            if state.release(request.received_offset)? {
                self.credit.notify_one();
            }
            let Some(write) = write else {
                return Ok(PreviewPortTunnelWriteResponse {
                    received_offset: state.written,
                });
            };
            write
        };
        // A canceled call may have written a prefix. The next resume reports exactly
        // that count. Even a lost FIN response can be repeated at the final offset.
        let mut remaining = attachment.as_bytes();
        tokio::select! {
            biased;
            () = context.cancellation.cancelled() => Err(HandlerError::Canceled),
            () = stop.cancelled() => Err(closed()),
            result = poll_fn(|cx| {
                let mut state = lock(&self.state);
                self.check(&state, context)?;
                let written = state.poll_write(cx, &mut remaining);
                if matches!(&written, Poll::Ready(Err(_))) {
                    self.end.cancel();
                }
                written
            }) => result.map(|received_offset| PreviewPortTunnelWriteResponse { received_offset }),
        }
    }
}

impl State {
    fn release(&mut self, through: SafeInt<0>) -> Result<bool, HandlerError> {
        if through > self.offered {
            return Err(invalid_offset());
        }
        // A later receipt may have overtaken a write on the same transport.
        if through <= self.acknowledged {
            return Ok(false);
        }
        let count =
            usize::try_from(through.get() - self.acknowledged.get()).expect("at most one window");
        self.tail.drain(..count);
        if self.tail.capacity() > PORT_TUNNEL_CHUNK && self.tail.len() <= self.tail.capacity() / 4 {
            self.tail.shrink_to(self.tail.len().max(PORT_TUNNEL_CHUNK));
        }
        self.acknowledged = through;
        Ok(true)
    }

    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        remaining: &mut &[u8],
    ) -> Poll<Result<SafeInt<0>, HandlerError>> {
        let mut socket = Pin::new(self.socket.as_mut().ok_or_else(closed)?);
        if remaining.is_empty() {
            if !self.finished {
                ready!(socket.as_mut().poll_shutdown(cx)).map_err(socket_failure)?;
                self.finished = true;
            }
        } else {
            advance(self.written, remaining.len())?;
            while !remaining.is_empty() {
                let n =
                    ready!(socket.as_mut().poll_write(cx, remaining)).map_err(socket_failure)?;
                if n == 0 {
                    return Poll::Ready(Err(closed()));
                }
                self.written = advance(self.written, n)?;
                *remaining = &remaining[n..];
            }
        }
        Poll::Ready(Ok(self.written))
    }

    // None here means the replay window is full. Never pull more data until the client
    // has actually delivered part of the tail, even when the transport still has credit.
    fn poll_frame(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<PreviewPortTunnelFrame>, HandlerError>> {
        let offset = self.offered;
        let sent =
            usize::try_from(offset.get() - self.acknowledged.get()).expect("at most one window");
        let bytes = if sent < self.tail.len() {
            let (first, second) = self.tail.as_slices();
            let pending = if sent < first.len() {
                &first[sent..]
            } else {
                &second[sent - first.len()..]
            };
            bytes::Bytes::copy_from_slice(&pending[..pending.len().min(PORT_TUNNEL_CHUNK)])
        } else if self.eof {
            bytes::Bytes::new()
        } else if sent == PORT_TUNNEL_WINDOW {
            return Poll::Ready(Ok(None));
        } else {
            let mut chunk = [0; PORT_TUNNEL_CHUNK];
            let available = chunk.len().min(PORT_TUNNEL_WINDOW - sent);
            let mut buffer = ReadBuf::new(&mut chunk[..available]);
            let socket = Pin::new(self.socket.as_mut().ok_or_else(closed)?);
            ready!(socket.poll_read(cx, &mut buffer)).map_err(socket_failure)?;
            self.eof = buffer.filled().is_empty();
            self.tail.extend(buffer.filled());
            bytes::Bytes::copy_from_slice(buffer.filled())
        };
        self.offered = advance(offset, bytes.len())?;
        Poll::Ready(Ok(Some(PreviewPortTunnelFrame {
            offset,
            bytes: Bytes::new(bytes).expect("a read or replay fits the port window"),
        })))
    }
}

impl Feed for Output {
    type Emission = PreviewPortTunnelFrame;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        Box::pin(async move {
            let connection = &self.connection;
            let read = async {
                if gate.ready().await.is_err() {
                    return Ok(None);
                }
                // EOF only half-closes TCP. Keep the reverse direction and its cancellation
                // attached until the client explicitly closes or loses this subscription.
                if self.sent_eof {
                    self.stop.cancelled().await;
                    return Ok(None);
                }
                loop {
                    let frame = poll_fn(|cx| {
                        let mut state = lock(&connection.state);
                        if !connection.active() || self.stop.is_cancelled() {
                            return Poll::Ready(Err(closed()));
                        }
                        let result = state.poll_frame(cx);
                        if matches!(&result, Poll::Ready(Err(_))) {
                            connection.end.cancel();
                        }
                        result
                    })
                    .await?;
                    if let Some(frame) = frame {
                        self.sent_eof = frame.bytes.as_bytes().is_empty();
                        return Ok(Some(frame));
                    }
                    connection.credit.notified().await;
                }
            };
            self.stop
                .run_until_cancelled(read)
                .await
                .unwrap_or(Ok(None))
        })
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.stop.cancel();
        let mut state = lock(&self.connection.state);
        if state
            .link
            .as_ref()
            .is_some_and(|link| link.subscription == self.subscription)
        {
            state.tail.shrink_to_fit();
            state.detached_until =
                Some(Instant::now() + Duration::from_secs(PORT_TUNNEL_GRACE_SECONDS));
            self.connection.attachment_changed.notify_one();
        }
    }
}

fn advance(offset: SafeInt<0>, amount: usize) -> Result<SafeInt<0>, HandlerError> {
    SafeInt::new(offset.get() + u64::try_from(amount).expect("a window fits in u64"))
        .ok_or_else(invalid_offset)
}

fn socket_failure(error: io::Error) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
