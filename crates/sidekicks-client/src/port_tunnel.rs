//! Forward one accepted connection to a shared port. A lost opening has no known tunnel to
//! resume and must never open another server socket. Once open, both directions retain only
//! their unacknowledged bytes, independent of which carrier holds the authenticated link.

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use sidekicks_contracts::jsonrpc::message::ConnectionUnavailableReason;
use sidekicks_contracts::preview::port::{
    PORT_TUNNEL_CHUNK, PORT_TUNNEL_GRACE_SECONDS, PortTunnelId, PreviewPortRequest,
    PreviewPortShareListFrame, PreviewPortTunnelClose, PreviewPortTunnelFrame,
    PreviewPortTunnelOffset, PreviewPortTunnelOpen, PreviewPortTunnelOpened,
    PreviewPortTunnelRequest, PreviewPortTunnelResume, PreviewPortTunnelWrite,
    PreviewPortTunnelWriteRequest,
};
use sidekicks_contracts::wire::attachment;
use sidekicks_contracts::wire::integer::{Port, SafeInt};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::time::{error::Elapsed, timeout};
use tokio_util::sync::CancellationToken;

use crate::error::ClientError;
use crate::transport::json_rpc::JsonRpcClient;
use crate::transport::link::LinkShared;
use crate::transport::subscription::Subscription;

const GRACE: Duration = Duration::from_secs(PORT_TUNNEL_GRACE_SECONDS);

type Output = Subscription<PreviewPortTunnelFrame>;

/// Why one accepted connection could not finish.
#[derive(Debug, thiserror::Error)]
pub enum TunnelError {
    /// The connecting application's socket failed.
    #[error("the local connection failed")]
    Local(#[from] io::Error),
    /// The service refused a request, the client canceled it or the link failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The peer changed tunnels or reported a position outside the retained bytes.
    #[error("the shared port returned an invalid byte position")]
    Position,
    /// The peer ended the stream before the two sockets finished.
    #[error("the shared port closed")]
    Closed,
    /// No response to a resume or close arrived within the reconnect grace.
    #[error("the shared port did not answer in time")]
    Timeout(#[from] Elapsed),
}

struct Tunnel<'a> {
    client: &'a JsonRpcClient,
    id: PortTunnelId,
    // Only the output pump advances this. The independent input pump includes the
    // latest cumulative receipt even while output is blocked on the local socket.
    received: AtomicU64,
}

struct Upload<R> {
    reader: R,
    committed: SafeInt<0>,
    pending: Option<Bytes>,
    finished: bool,
}

struct Download<W> {
    writer: W,
    finished: bool,
}

/// Forward an accepted socket using this signed-in machine's client for one destination.
/// Returns after both halves finish or fails on refusal, socket error, cancellation or loss
/// beyond the grace period. A cancellation also asks the current responder to close.
pub fn forward<S>(
    client: JsonRpcClient,
    listed: &Subscription<PreviewPortShareListFrame>,
    port: Port,
    socket: S,
    stop: CancellationToken,
) -> impl Future<Output = Result<(), TunnelError>> + use<S>
where
    S: AsyncRead + AsyncWrite,
{
    // Only the link that confirmed the share can accept a new opening. A
    // previously acknowledged tunnel can still resume on a replacement link.
    let opening = (!stop.is_cancelled()).then(|| {
        client.issue_subscription::<PreviewPortTunnelOpen>(
            &PreviewPortRequest { port },
            Some(listed.link()),
        )
    });
    async move {
        let (opened, output) = stop
            .run_until_cancelled(opening.ok_or(ClientError::Canceled)?)
            .await
            .ok_or(ClientError::Canceled)??;
        let tunnel = Tunnel {
            client: &client,
            id: opened.tunnel_id,
            received: AtomicU64::new(0),
        };
        tunnel.forward(socket, opened, output, &stop).await
    }
}

impl Tunnel<'_> {
    async fn forward<S>(
        &self,
        socket: S,
        mut opened: PreviewPortTunnelOpened,
        mut output: Output,
        stop: &CancellationToken,
    ) -> Result<(), TunnelError>
    where
        S: AsyncRead + AsyncWrite,
    {
        let (reader, writer) = tokio::io::split(socket);
        let mut upload = Upload {
            reader,
            committed: SafeInt::ZERO,
            pending: None,
            finished: false,
        };
        let mut download = Download {
            writer,
            finished: false,
        };
        loop {
            let link = Arc::clone(output.link());
            let transfer = async {
                if opened.tunnel_id != self.id {
                    return Err(TunnelError::Position);
                }
                upload.resume(opened.received_offset)?;
                let finished = CancellationToken::new();
                let send = async {
                    upload.send(self, &link).await?;
                    finished.cancel();
                    Ok::<(), TunnelError>(())
                };
                let receive = download.receive(self, &mut output, &link, &finished);
                tokio::try_join!(send, receive).map(drop)
            };
            let result = tokio::select! {
                biased;
                () = stop.cancelled() => Some(Err(ClientError::Canceled.into())),
                () = link.socket_closed() => None,
                result = transfer => Some(result),
            };
            match result {
                None => {}
                Some(Err(TunnelError::Client(ClientError::Unavailable { .. })))
                    if link.fault().is_some() => {}
                Some(done) => {
                    // Keep the subscription attached until close, even on a local failure.
                    // When both fail, report the cause that led us to close.
                    drop(upload);
                    drop(download);
                    return done.and(self.close(&link).await);
                }
            }
            drop(output);
            (opened, output) = tokio::select! {
                biased;
                () = stop.cancelled() => return Err(ClientError::Canceled.into()),
                result = timeout(GRACE, self.resume()) => result??,
            };
        }
    }

    async fn close(&self, link: &Arc<LinkShared>) -> Result<(), TunnelError> {
        let closing = self.client.call_current_on::<PreviewPortTunnelClose>(
            &PreviewPortTunnelRequest { tunnel_id: self.id },
            link,
        );
        timeout(GRACE, closing).await??;
        Ok(())
    }

    async fn resume(&self) -> Result<(PreviewPortTunnelOpened, Output), ClientError> {
        let request = PreviewPortTunnelOffset {
            tunnel_id: self.id,
            received_offset: self.received(),
        };
        loop {
            // The ordinary client holds a subscribe for the next link. Retry only if that
            // link itself broke in flight. A refusal or abandoned client ends the tunnel.
            match self
                .client
                .subscribe::<PreviewPortTunnelResume>(&request)
                .await
            {
                Err(ClientError::Unavailable {
                    reason: ConnectionUnavailableReason::Unreachable,
                    ..
                }) => {}
                result => return result,
            }
        }
    }

    fn received(&self) -> SafeInt<0> {
        SafeInt::new(self.received.load(Ordering::Relaxed))
            .expect("only checked positions are published")
    }

    async fn write(
        &self,
        link: &Arc<LinkShared>,
        offset: SafeInt<0>,
        bytes: Option<Bytes>,
    ) -> Result<SafeInt<0>, ClientError> {
        let request = PreviewPortTunnelWriteRequest {
            tunnel_id: self.id,
            received_offset: self.received(),
            offset,
            bytes: bytes.map(|bytes| attachment::Bytes::new(bytes).expect("one bounded read")),
        };
        let receipt = self
            .client
            .call_current_on::<PreviewPortTunnelWrite>(&request, link)
            .await?;
        Ok(receipt.received_offset)
    }
}

impl<R: AsyncRead + Unpin> Upload<R> {
    fn resume(&mut self, offset: SafeInt<0>) -> Result<(), TunnelError> {
        let count = offset
            .get()
            .checked_sub(self.committed.get())
            .ok_or(TunnelError::Position)?;
        if count != 0 {
            let tail = self.pending.take().ok_or(TunnelError::Position)?;
            if count > SafeInt::from_usize(tail.len()).get() {
                return Err(TunnelError::Position);
            }
            let skip = usize::try_from(count).expect("at most the retained bytes");
            if skip < tail.len() {
                self.pending = Some(tail.slice(skip..));
            }
            self.committed = offset;
        }
        // FIN has no bytes. Only its own write reply confirms it, so an unanswered FIN
        // goes again at the same offset even when the peer committed the entire prefix.
        Ok(())
    }

    async fn send(
        &mut self,
        tunnel: &Tunnel<'_>,
        link: &Arc<LinkShared>,
    ) -> Result<(), TunnelError> {
        while !self.finished {
            if self.pending.is_none() {
                // Keep no read buffer in the suspended future for an idle socket.
                let bytes = poll_fn(|cx| {
                    let mut chunk = [0; PORT_TUNNEL_CHUNK];
                    let mut buffer = ReadBuf::new(&mut chunk);
                    ready!(Pin::new(&mut self.reader).poll_read(cx, &mut buffer))?;
                    Poll::Ready(io::Result::Ok(Bytes::copy_from_slice(buffer.filled())))
                })
                .await?;
                self.pending = Some(bytes);
            }
            let bytes = self.pending.as_ref().expect("a pending attachment or FIN");
            let next = advance(self.committed, bytes.len())?;
            if tunnel
                .write(link, self.committed, Some(bytes.clone()))
                .await?
                != next
            {
                return Err(TunnelError::Position);
            }
            self.finished = bytes.is_empty();
            self.committed = next;
            self.pending = None;
        }
        Ok(())
    }
}

impl<W: AsyncWrite + Unpin> Download<W> {
    async fn receive(
        &mut self,
        tunnel: &Tunnel<'_>,
        output: &mut Output,
        link: &Arc<LinkShared>,
        sent: &CancellationToken,
    ) -> Result<(), TunnelError> {
        loop {
            let frame = tokio::select! {
                () = sent.cancelled(), if self.finished => return Ok(()),
                next = output.next() => next.ok_or(TunnelError::Closed)??,
            };
            let mut bytes = frame.bytes.as_bytes();
            if frame.offset != tunnel.received() || self.finished && !bytes.is_empty() {
                return Err(TunnelError::Position);
            }
            if bytes.is_empty() {
                if !self.finished {
                    self.writer.shutdown().await?;
                    self.finished = true;
                }
                continue;
            }
            let mut position = frame.offset;
            advance(position, bytes.len())?;
            while !bytes.is_empty() {
                // A disconnect may interrupt the next write. Resume from the prefix that
                // this socket already accepted, even when no receipt reached the server.
                let count = self.writer.write(bytes).await?;
                if count == 0 {
                    return Err(io::Error::from(io::ErrorKind::WriteZero).into());
                }
                position = advance(position, count)?;
                tunnel.received.store(position.get(), Ordering::Relaxed);
                bytes = &bytes[count..];
            }
            tunnel.write(link, SafeInt::ZERO, None).await?;
        }
    }
}

fn advance(position: SafeInt<0>, count: usize) -> Result<SafeInt<0>, TunnelError> {
    SafeInt::new(position.get() + SafeInt::from_usize(count).get()).ok_or(TunnelError::Position)
}
