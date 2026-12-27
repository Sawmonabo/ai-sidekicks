//! Accept local byte streams and authenticated channels at the same lane boundary.
//! The carrier already decoded the channel's frames.

use std::error::Error;
use std::sync::Arc;

use bytes::BytesMut;
use futures::{Sink, Stream};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::framing::FramingError;
use sidekicks_contracts::jsonrpc::framing::frame::{Frame, FrameCodec};
use sidekicks_contracts::jsonrpc::framing::incoming::IncomingLanes;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_ipc::registry::{CallOrigin, TransportId};
use sidekicks_platforms::PinnedProcess;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::cancellation::CancelTable;
use super::{ConnectionClose, ConnectionReader, SLOTLESS_REPLIES_MAX};
use crate::daemon::process::method_inputs::wire_forms::device_id_of;
use crate::ipc::local_gateway::outbound::OutboundCalls;
use crate::ipc::local_gateway::writer::{Outbox, write_pieces};
use crate::ipc::local_gateway::{CONNECTION_CLOSE_WAIT, GatewayServices, next_transport_id};
use crate::remote::channel::Peer;
use crate::remote::direct;

/// Serves one accepted connection until it closes, its replies and streams going out through
/// `outbox`: the reader runs here, the writer on its own task. Every close reports exactly one
/// `on_disconnect` as the reading ends, then cancels every call in flight, drops the connection's
/// subscriptions, handshake state and heartbeats, and lets the writer send what lane 0 holds for
/// at most [`CONNECTION_CLOSE_WAIT`].
pub(crate) async fn serve_connection<S>(
    stream: S,
    outbox: Arc<Outbox>,
    transport: TransportId,
    caller_process: Option<PinnedProcess>,
    is_signed_build: bool,
    services: Arc<GatewayServices>,
    stop: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let origin = CallOrigin::Local(services.device_id.clone());
    let reader = ConnectionReader::new(
        transport,
        origin,
        caller_process,
        is_signed_build,
        services,
        outbox,
        CancellationToken::new(),
    );
    reader
        .serve(
            FramedRead::new(read_half, FrameCodec),
            FramedWrite::new(write_half, FrameCodec),
            |sink| Some(sink.write_buffer_mut()),
            stop,
        )
        .await;
}

/// Serve a verified peer for the lifetime of its channel. Neither the peer nor
/// its key comes from an IPC message. The carrier ends this future on revocation.
pub(crate) async fn serve_forwarded(
    peer: Peer,
    incoming: impl Stream<Item = Result<Frame, FramingError>> + Send + Unpin + 'static,
    outgoing: impl Sink<Frame, Error = FramingError> + Send + Unpin + 'static,
    services: Arc<GatewayServices>,
    commands: mpsc::Sender<direct::Command>,
    stop: CancellationToken,
) {
    if stop.is_cancelled() || !services.hooks.accepting() {
        return;
    }
    let channel_key = peer.channel_key();
    let origin = match peer.id() {
        PeerId::Device { device_id } => CallOrigin::ForwardedDevice {
            device_id: device_id.clone(),
            channel_key,
        },
        PeerId::Machine { machine_id } => {
            let device_id = match device_id_of(machine_id) {
                Ok(id) => id,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "Couldn't identify the connecting computer"
                    );
                    return;
                }
            };
            CallOrigin::ForwardedMachine {
                machine_id: machine_id.clone(),
                device_id,
                channel_key,
            }
        }
    };
    let mut reader = ConnectionReader::new(
        next_transport_id(),
        origin,
        None,
        false,
        services,
        Outbox::new(),
        // Revoke outstanding calls even before a dropped carrier's task is polled again.
        stop.child_token(),
    );
    reader.channel_methods = Some(Arc::new(direct::methods(commands)));
    reader.serve(incoming, outgoing, |_| None, stop).await;
}

impl ConnectionReader {
    fn new(
        transport: TransportId,
        origin: CallOrigin,
        caller_process: Option<PinnedProcess>,
        is_signed_build: bool,
        services: Arc<GatewayServices>,
        outbox: Arc<Outbox>,
        calls: CancellationToken,
    ) -> Self {
        let close = Arc::new(ConnectionClose::new(transport, Arc::clone(&services.hooks)));
        Self {
            transport,
            origin,
            channel_methods: None,
            caller_process,
            is_signed_build,
            services,
            outbound: Arc::new(OutboundCalls::new(Arc::clone(&outbox))),
            outbox,
            close,
            calls,
            call_slots: Arc::new(Semaphore::new(MAX_CALLS_IN_FLIGHT)),
            slotless_replies: Arc::new(Semaphore::new(SLOTLESS_REPLIES_MAX)),
            slotless_running: Arc::new(Semaphore::new(MAX_CALLS_IN_FLIGHT)),
            cancel_table: Arc::new(CancelTable::default()),
            incoming: IncomingLanes::default(),
            next_call: 0,
        }
    }

    async fn serve<W>(
        self,
        incoming: impl Stream<Item = Result<Frame, FramingError>> + Unpin,
        outgoing: W,
        pending: fn(&mut W) -> Option<&mut BytesMut>,
        stop: CancellationToken,
    ) where
        W: Sink<Frame, Error = FramingError> + Send + Unpin + 'static,
    {
        let mut writing = AbortOnDropHandle::new(tokio::spawn(write_pieces(
            Arc::clone(&self.outbox),
            outgoing,
            pending,
            Arc::clone(&self.close),
        )));
        self.read(incoming, &stop).await;
        match tokio::time::timeout(CONNECTION_CLOSE_WAIT, &mut writing).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(
                error = &error as &(dyn Error + 'static),
                "A connection's writer ended without finishing"
            ),
            Err(_elapsed) => writing.abort(),
        }
    }
}
