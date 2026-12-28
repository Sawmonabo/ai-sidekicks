//! The local socket's server: the listener, which reads each connection's caller as it is accepted
//! and serves the connection with the services every call goes through, the hooks that watch the
//! listener and each connection, and the stop, which closes the listener first and then lets each
//! connection send what it holds for at most [`CONNECTION_CLOSE_WAIT`].

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use interprocess::local_socket::tokio::{Listener, Stream};
use interprocess::local_socket::traits::tokio::Listener as _;
use sidekicks_client::daemon_connection::HANDSHAKE_DEADLINE;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_ipc::presence::PresenceRegister;
use sidekicks_ipc::protocol_negotiation::{GuestAdmission, ProtocolNegotiator};
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::{Dispatch, MethodRegistry, TransportId};
use sidekicks_ipc::stream::subscriptions::Subscriptions;
use sidekicks_platforms::wsl::WslStream;
use sidekicks_platforms::{PinnedProcess, bind_socket_listener};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

pub(crate) use self::connection::serve_forwarded;
use self::page_host::PageHostRole;
use self::writer::Outbox;
use crate::bootstrap::SecureDefaults;

mod connection;
mod outbound;
pub(crate) mod page_host;
mod writer;

/// How long a closing connection may send what lane 0 already holds, a stop's own reply among
/// them, before it is cut. A local socket takes a reply at once; only a client that stopped
/// reading holds a connection this long.
pub(crate) const CONNECTION_CLOSE_WAIT: Duration = Duration::from_millis(500);

/// How long the listener waits after an accept fails for a reason other than the one connection,
/// such as the process's open files running out, so a failing accept does not spin.
const ACCEPT_RETRY_WAIT: Duration = Duration::from_secs(1);

/// The next connection's id; ids are never reused while the daemon runs.
static NEXT_TRANSPORT_ID: AtomicU64 = AtomicU64::new(1);

/// Why a connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SupervisionDisconnectReason {
    /// The client closed its end.
    ClientClose,
    /// The daemon closed it: the stop, or a message of its own it could not write.
    ServerClose,
    /// Reading or writing the stream failed; `on_error` reported the failure first.
    TransportError,
    /// The client sent a message past its cap, answered `connection.message.tooLarge`.
    OversizedBody,
    /// The client broke the framing any other way.
    MalformedFrame,
}

/// Watches the listener and each connection. Every connection ends with exactly one
/// `on_disconnect`, and no `on_error` for that connection follows it.
pub(crate) trait SupervisionHooks: Send + Sync {
    /// Existing connections can still finish writing a restart's final frame.
    fn accepting(&self) -> bool {
        true
    }

    /// The connection `transport` ended for `reason`: told as its reading ends, before its calls
    /// are canceled and its subscriptions end. Called on the connection's task, so it never waits.
    fn on_disconnect(&self, transport: TransportId, reason: SupervisionDisconnectReason);

    /// The connection `transport` failed: its caller could not be read, or its stream faulted.
    fn on_error(&self, transport: TransportId, error: &(dyn Error + 'static));

    /// The listener failed to accept a connection.
    fn on_listener_error(&self, error: &(dyn Error + 'static));
}

/// What every connection serves its calls through.
pub(crate) struct GatewayServices {
    /// The device every connection on this socket comes from; `None` while the service repairs its
    /// database file, which holds the device's row.
    pub(crate) device_id: Option<DeviceId>,
    /// The whole dispatch chain, its gates included.
    pub(crate) dispatch: Arc<dyn Dispatch>,
    /// The frozen registry, which says which methods subscribe.
    pub(crate) registry: Arc<MethodRegistry>,
    /// The handshake state, dropped per connection as it closes.
    pub(crate) negotiator: Arc<ProtocolNegotiator>,
    /// The open subscriptions, ended per connection as it closes.
    pub(crate) subscriptions: Arc<Subscriptions>,
    /// The devices' heartbeats, each connection's dropped as it closes.
    pub(crate) presence: Arc<PresenceRegister>,
    /// The listener's and the connections' observers.
    pub(crate) hooks: Arc<dyn SupervisionHooks>,
    /// Which connection's main the daemon's calls to a page reach, ended as it closes.
    pub(crate) page_host: Arc<PageHostRole>,
}

/// The local socket's listener, serving each connection on its own task until the stop.
pub(crate) struct LocalGateway {
    /// The same connection tasks and shutdown drain serve accepted guest sockets.
    pub(crate) guests: GuestGateway,
    stop: CancellationToken,
    accepting: JoinHandle<()>,
}

/// Delivers a caller checked by a distribution to the local listener's connection set.
#[derive(Clone)]
pub(crate) struct GuestGateway(mpsc::Sender<GuestConnection>);

struct GuestConnection {
    stream: WslStream,
    place: WslPlace,
    caller: GuestAdmission,
    // Hold the distribution's capacity slot until connection cleanup ends.
    done: oneshot::Sender<()>,
}

impl GuestGateway {
    /// Keep the caller's admission on its private stream, separate from all client frames.
    pub(crate) async fn serve(&self, mut stream: WslStream, place: WslPlace) -> io::Result<()> {
        let caller = tokio::time::timeout(HANDSHAKE_DEADLINE, stream.read_reply()).await??;
        let (done, ended) = oneshot::channel();
        self.0
            .send(GuestConnection {
                stream,
                place,
                caller,
                done,
            })
            .await
            // Retain the channel failure without holding the private stream or admission.
            .map_err(|error| {
                io::Error::new(io::ErrorKind::BrokenPipe, RedactedError::new(&error))
            })?;
        ended.await.map_err(io::Error::other)
    }
}

impl GuestConnection {
    async fn serve(self, services: Arc<GatewayServices>, stop: CancellationToken) {
        let Self {
            stream,
            place,
            caller,
            done,
        } = self;
        if done.is_closed() {
            return;
        }
        let transport = next_transport_id();
        let negotiator = Arc::clone(&services.negotiator);
        negotiator.register_guest(transport, place, caller);
        let serving = connection::serve_connection(
            stream,
            Outbox::new(),
            transport,
            None,
            false,
            services,
            stop,
        );
        tokio::pin!(serving);
        // Partial frames and latched refusals cannot keep all the distribution's slots.
        if tokio::time::timeout(HANDSHAKE_DEADLINE, &mut serving)
            .await
            .is_err()
            && negotiator.handshake_completed(transport)
        {
            serving.await;
        }
        let _ended = done.send(());
    }
}

impl LocalGateway {
    /// Binds the socket at the path `secure_defaults` checked, never replacing a socket file
    /// already there, and starts accepting. Fails with `AddrInUse` when a daemon listens there or
    /// a stopped one left its file, and with the bind's error otherwise.
    pub(crate) fn start(
        services: Arc<GatewayServices>,
        caller_process_reader: Arc<dyn CallerProcessReader>,
        secure_defaults: &SecureDefaults,
    ) -> io::Result<Self> {
        let listener = bind_socket_listener(secure_defaults.local_ipc_path())?;
        let stop = CancellationToken::new();
        let (guests, guest_calls) = mpsc::channel(1);
        let accepting = tokio::spawn(accept_connections(
            listener,
            guest_calls,
            services,
            caller_process_reader,
            stop.clone(),
        ));
        Ok(Self {
            guests: GuestGateway(guests),
            stop,
            accepting,
        })
    }

    /// Closes the listener, then each connection, each of which reports `ServerClose` and sends
    /// what lane 0 holds within [`CONNECTION_CLOSE_WAIT`]; resolves once every connection ended.
    pub(crate) async fn stop(self) {
        self.stop.cancel();
        if let Err(error) = self.accepting.await {
            report_task_end(&error);
        }
    }
}

/// Accepts connections until the stop, then closes the listener before it closes them.
async fn accept_connections(
    listener: Listener,
    mut guests: mpsc::Receiver<GuestConnection>,
    services: Arc<GatewayServices>,
    caller_process_reader: Arc<dyn CallerProcessReader>,
    stop: CancellationToken,
) {
    let connections_stop = CancellationToken::new();
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            Some(joined) = connections.join_next() => {
                if let Err(error) = joined {
                    report_task_end(&error);
                }
            }
            Some(guest) = guests.recv() => {
                if services.hooks.accepting() {
                    connections.spawn(guest.serve(Arc::clone(&services), connections_stop.clone()));
                }
            }
            accepted = listener.accept() => match accepted {
                Ok(_) if !services.hooks.accepting() => {}
                Ok(stream) => {
                    let transport = next_transport_id();
                    let reader = Arc::clone(&caller_process_reader);
                    let is_signed_build = reader.admits_by_signature();
                    let services = Arc::clone(&services);
                    let stop = connections_stop.clone();
                    connections.spawn(async move {
                        let Some((stream, caller_process)) =
                            read_caller(reader, stream, transport, &services).await
                        else {
                            return;
                        };
                        connection::serve_connection(
                            stream,
                            Outbox::new(),
                            transport,
                            caller_process,
                            is_signed_build,
                            services,
                            stop,
                        )
                        .await;
                    });
                }
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "The local socket failed to accept a connection"
                    );
                    services.hooks.on_listener_error(&error);
                    if !is_connection_error(&error) {
                        tokio::select! {
                            () = stop.cancelled() => break,
                            () = tokio::time::sleep(ACCEPT_RETRY_WAIT) => {}
                        }
                    }
                }
            },
        }
    }
    drop(listener);
    drop(guests);
    connections_stop.cancel();
    while let Some(joined) = connections.join_next().await {
        if let Err(error) = joined {
            report_task_end(&error);
        }
    }
}

/// Reads the caller at the other end of `stream`. A caller nobody can name is refused at its
/// handshake, and only a failed read is logged and reported; `None` when the read could not run,
/// which loses the connection and reports its one disconnect.
async fn read_caller(
    reader: Arc<dyn CallerProcessReader>,
    stream: Stream,
    transport: TransportId,
    services: &GatewayServices,
) -> Option<(Stream, Option<PinnedProcess>)> {
    let report = |error: &io::Error| {
        tracing::warn!(
            transport = transport.0,
            error = error as &(dyn Error + 'static),
            "The caller of a local connection could not be read"
        );
        services.hooks.on_error(transport, error);
    };
    match reader.read_peer_process(stream).await {
        Ok((stream, Ok(caller_process))) => Some((stream, caller_process)),
        Ok((stream, Err(error))) => {
            report(&error);
            Some((stream, None))
        }
        Err(error) => {
            report(&error);
            services
                .hooks
                .on_disconnect(transport, SupervisionDisconnectReason::TransportError);
            None
        }
    }
}

/// A new connection's id.
fn next_transport_id() -> TransportId {
    TransportId(NEXT_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed))
}

/// Whether an accept failed for its one connection only, so the next accept goes ahead at once.
fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

fn report_task_end(error: &JoinError) {
    tracing::error!(
        error = error as &(dyn Error + 'static),
        "A task of the local socket ended without finishing"
    );
}

#[cfg(test)]
mod tests;
