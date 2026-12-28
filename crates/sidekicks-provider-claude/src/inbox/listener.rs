//! Each session's inbox, which the driver listens on for the session's whole life under one name,
//! and the daemon's own, which Claude Code's answers come back to. A connection to a session whose
//! process is up connects at once. New input waits for that process's relaunch to settle.
//! A sleeping or stopping session wakes for the first complete line, so a wake that
//! fails closes the connection having written nothing. A line the daemon's own inbox receives that
//! answers no forwarded frame is read as a receipt: an idle notice a terminal session's reply wait
//! awaits settles that wait, and every other receipt's readings are published to the session
//! message readings, once registered.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    DaemonRunFolder, LocalSocketAddress, LocalSocketListener, SocketPathEntry, Spawner,
    connect_socket, create_missing_private_folders, found_no_listener, local_socket_address,
    read_socket_path_entry,
};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::port::session_inbox_address::SessionInboxHost;
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionInboxRoute, SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_provider::port::session_wake::SessionWaker;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, ReadHalf,
};
use tokio::task::{JoinHandle, JoinSet};

use crate::inbox::address::{InboxPaths, fresh_process_socket, is_inbox_socket_name};
use crate::inbox::binding::Binding;
use crate::inbox::distribution::{self, Connection, DistributionInboxes, Listener, ProcessSocket};
use crate::inbox::forward::{ClaudeInboxForwarding, ClaudeReceiptRoute};
use crate::inbox::receipts::{
    ClaudeInboxReceipt, read_inbox_message, read_receipt, session_message_readings,
};
use crate::session::conversation_file::peer_replies::ClaudePeerReplies;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::idle_sleep::ClaudeIdleSleep;
use crate::session::slots::ClaudeSessionSlots;
use crate::session::state::LiveClaudeSession;

/// How long a connection to a sleeping session has to send its first complete line, as Claude
/// Code gives a sender.
const FIRST_LINE_LIMIT: Duration = Duration::from_secs(30);

/// How long the accept loop waits after an accept fails for a reason other than the one
/// connection, such as the process's open files running out, so a failing accept does not spin.
const ACCEPT_RETRY_WAIT: Duration = Duration::from_secs(1);

/// Leave further connects in the listener backlog while these frames are in flight.
const MAX_CONNECTIONS: usize = 64;

/// How long the sweep waits before it tries a refused socket again: macOS refuses a connect to a
/// live listener whose queue is full, so only a socket refused twice is taken as left.
const REFUSED_RECHECK_WAIT: Duration = Duration::from_millis(50);

/// Every session's inbox and the daemon's own, each listened on until released.
pub(crate) struct ClaudeSessionInboxes {
    /// The sent messages the hosted streams have yet to acknowledge.
    pub(super) hosted: Arc<crate::delivery::peer_arrival::ClaudeHostedMessages>,
    /// Supplies paths and publishes changes to the bound addresses.
    pub(super) addresser: Arc<dyn InboxPaths>,
    distributions: Option<Arc<DistributionInboxes>>,
    session_wakes: Arc<PortRegistration<Arc<dyn SessionWaker>>>,
    slots: ClaudeSessionSlots,
    idle_sleep: Arc<ClaudeIdleSleep>,
    // Made with the daemon's inbox, at the first session's bind.
    forwarding: OnceLock<Arc<ClaudeInboxForwarding>>,
    // Where the daemon's inbox publishes what its receipts tell, read at each receipt.
    session_message_readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
    // The reply waits of messages sent to terminal sessions, which their idle notices settle.
    peer_replies: Arc<ClaudePeerReplies>,
    // Bound once, so sessions starting together share one sweep and one bind.
    daemon_inbox: tokio::sync::OnceCell<(FilesystemPath, JoinHandle<()>)>,
    session_inboxes: Mutex<HashMap<SessionId, Binding>>,
}

/// Why a connection to a session's inbox reached no process of the session.
#[derive(Debug, thiserror::Error)]
enum ClaudeInboxRefusal {
    /// The wake answered, but no process of the session came up in time.
    #[error("the session has no process to pass the message to")]
    NoProcess,
    /// The session's process was started with no socket of its own.
    #[error("the session's process listens on no socket")]
    NoProcessSocket,
}

impl SessionInboxHost for ClaudeSessionInboxes {
    fn listen(
        self: Arc<Self>,
        session_id: SessionId,
        place: Option<WslPlace>,
    ) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if let Some(distributions) = &self.distributions {
                distributions.bind(&self, session_id, place.as_ref());
            }
            // The binding reports a failed attempt and owns the retries.
            let _attempt = self.bind_native(session_id).await;
        })
    }

    fn release(&self, session_id: SessionId) {
        lock(&self.session_inboxes).remove(&session_id);
        if let Some(distributions) = &self.distributions {
            distributions.release(session_id);
        }
    }
}

impl ClaudeSessionInboxes {
    /// The inboxes at the addresses `addresser` gives, waking a sleeping session through
    /// `session_wakes`, passing each connection to the process `slots` holds live, and publishing
    /// what each receipt the daemon's inbox reads tells to `session_message_readings`, as do the
    /// reply waits of messages sent to terminal sessions; a reading made before that is registered
    /// is dropped.
    pub(crate) fn new(
        addresser: Arc<dyn InboxPaths>,
        distributions: Option<Arc<DistributionInboxes>>,
        session_wakes: Arc<PortRegistration<Arc<dyn SessionWaker>>>,
        slots: ClaudeSessionSlots,
        idle_sleep: Arc<ClaudeIdleSleep>,
        session_message_readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
        hosted: Arc<crate::delivery::peer_arrival::ClaudeHostedMessages>,
    ) -> Self {
        Self {
            hosted,
            addresser,
            distributions,
            session_wakes,
            slots,
            idle_sleep,
            forwarding: OnceLock::new(),
            peer_replies: Arc::new(ClaudePeerReplies::new(Arc::clone(
                &session_message_readings,
            ))),
            session_message_readings,
            daemon_inbox: tokio::sync::OnceCell::new(),
            session_inboxes: Mutex::default(),
        }
    }

    /// Wait for this address's first bind only. A failed bind is never a destination.
    pub(super) async fn bind_native(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> io::Result<FilesystemPath> {
        let ready = {
            let mut sessions = lock(&self.session_inboxes);
            if sessions.get(&session_id).is_none_or(Binding::is_finished) {
                let binding =
                    Binding::start(self, Some(session_id), None, move |owner| async move {
                        owner.bind_daemon_inbox().await?;
                        let address = owner.addresser.native_path(Some(&session_id));
                        let listener = bind_inbox(Path::new(address.as_str())).await?;
                        Ok((Listener::Native(listener), address))
                    });
                sessions.insert(session_id, binding);
            }
            sessions[&session_id].ready()
        };
        ready.await
    }

    /// Read the actual bound address, which may differ from the current login environment.
    pub(super) fn native_inbox(&self, session_id: &SessionId) -> Option<FilesystemPath> {
        lock(&self.session_inboxes).get(session_id)?.address()
    }

    /// Starts one session's listener in the place that owns its address.
    pub(super) fn serve_session(
        self: &Arc<Self>,
        listener: Listener,
        session_id: SessionId,
        address: &FilesystemPath,
    ) -> impl Future<Output = ()> + use<> {
        serve_session_inbox(
            Arc::downgrade(self),
            session_id,
            address.as_str().to_owned(),
            listener,
        )
    }

    /// Mints the address the daemon will forward to before the process starts. A failure is
    /// recorded and the process starts with no socket the inbox can reach.
    pub(crate) async fn mint_process_socket(
        &self,
        session_id: SessionId,
        guest: Option<(&Spawner, &WslPlace)>,
    ) -> Option<ProcessSocket> {
        let minted = if let Some((spawner, place)) = guest {
            ProcessSocket::in_guest(spawner, place).await
        } else {
            let address = self.addresser.native_path(Some(&session_id));
            let folder = Path::new(address.as_str())
                .parent()
                .expect("an inbox address sits in a folder");
            fresh_process_socket(folder).map(ProcessSocket::native)
        };
        minted
            .inspect_err(|error| {
                record_inbox_failure(Some(session_id), "naming the process's socket", error);
            })
            .ok()
    }

    /// Removes the socket file a process of the session left at `socket` once it is gone, so the
    /// fresh name each process takes leaves nothing behind; one already removed is no failure.
    pub(crate) async fn remove_process_socket(session_id: SessionId, socket: &ProcessSocket) {
        if socket.release_guest() {
            return;
        }
        let Some(LocalSocketAddress::File(socket)) = local_socket_address(socket) else {
            return;
        };
        if let Err(error) = remove_socket_file(socket).await {
            record_inbox_failure(Some(session_id), "removing the process's socket", &error);
        }
    }

    /// The live receipt address in the process's own socket namespace.
    pub(crate) fn daemon_inbox_in(&self, guest: Option<&WslPlace>) -> Option<FilesystemPath> {
        match guest {
            Some(place) => self.distributions.as_ref()?.bound_daemon_address(place),
            None => self
                .daemon_inbox
                .get()
                .and_then(|(address, serving)| (!serving.is_finished()).then(|| address.clone())),
        }
    }

    /// The return address in the same namespace as the receiver.
    pub(crate) async fn receipt_address(
        self: &Arc<Self>,
        guest: Option<&WslPlace>,
    ) -> io::Result<FilesystemPath> {
        match guest {
            Some(place) => {
                self.distributions
                    .as_ref()
                    .ok_or(io::ErrorKind::NotConnected)?
                    .daemon_address(self, place)
                    .await
            }
            None => self.bind_daemon_inbox().await,
        }
    }

    /// The reply waits of messages sent to terminal sessions, for a send to await its reply.
    pub(crate) fn peer_replies(&self) -> &Arc<ClaudePeerReplies> {
        &self.peer_replies
    }

    /// Release live observers without treating the process exit as a refusal.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        self.hosted.forget_session(session_id);
    }

    /// Stops listening on every inbox, the daemon's own included, for the driver's shutdown.
    pub(crate) fn release_all(&self) {
        self.peer_replies.release_all();
        lock(&self.session_inboxes).clear();
        if let Some((_, serving)) = self.daemon_inbox.get() {
            serving.abort();
        }
        if let Some(distributions) = &self.distributions {
            distributions.release_all();
        }
    }

    /// Listens on the daemon's inbox once; a bind running when another session's starts is waited
    /// for, and a failed one is left for the next session's to try again.
    pub(crate) async fn bind_daemon_inbox(&self) -> io::Result<FilesystemPath> {
        let (address, serving) = self
            .daemon_inbox
            .get_or_try_init(|| async {
                let address = self.addresser.native_path(None);
                let path = Path::new(address.as_str());
                if let Some(LocalSocketAddress::File(socket)) = local_socket_address(path)
                    && let Some(folder) = socket.parent()
                    && let Err(error) = remove_left_sockets(folder).await
                {
                    record_inbox_failure(None, "removing the sockets a stopped run left", &error);
                }
                let listener = bind_inbox(path).await?;
                let serving = tokio::spawn(self.serve_daemon(Listener::Native(listener)));
                Ok::<_, io::Error>((address, serving))
            })
            .await?;
        if serving.is_finished() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(address.clone())
    }

    /// Every daemon inbox shares the receipt routes for messages sent across places.
    pub(super) fn serve_daemon(&self, listener: Listener) -> impl Future<Output = ()> + use<> {
        let forwarding = self
            .forwarding
            .get_or_init(|| Arc::new(ClaudeInboxForwarding::new()));
        serve_daemon_inbox(
            Arc::clone(forwarding),
            Arc::clone(&self.session_message_readings),
            Arc::clone(&self.peer_replies),
            Arc::clone(&self.hosted),
            listener,
        )
    }

    // Carries one connection to the session's process, waking the session first where it sleeps;
    // a message the wake or the hand-off loses reads not delivered by its id.
    async fn carry(
        self: &Arc<Self>,
        session_id: SessionId,
        session_inbox: &str,
        origin: Option<(Spawner, WslPlace)>,
        connection: Connection,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let forwarding = Arc::clone(
            self.forwarding
                .get()
                .expect("the daemon's inbox is bound before any session's"),
        );
        let (from_sender, mut to_sender) = tokio::io::split(connection);
        let mut from_sender = BufReader::new(from_sender);
        let awake = self
            .slots
            .live_session(session_id)
            .filter(|_| !self.idle_sleep.is_asleep(session_id));
        let (live, held_line) = if let Some(live) = awake {
            (live, None)
        } else {
            let router = self.session_message_readings.require_port()?;
            let first_line = loop {
                let Some(line) = read_first_line(&mut from_sender).await? else {
                    return Ok(());
                };
                match router.route_inbox(session_id, None).await {
                    Ok(SessionInboxRoute::Forward) => break line,
                    Ok(SessionInboxRoute::Consumed) => {}
                    Err(error) => {
                        self.publish_unhanded(session_id, &line);
                        return Err(error.into());
                    }
                }
                if let Some(message) = read_inbox_message(&line, origin.is_some()) {
                    // A translated frame can wait through a pause or a whole turn.
                    drop(line);
                    router.route_inbox(session_id, Some(message)).await?;
                }
            };
            match self.wake_for_message(session_id).await {
                Ok(live) => (live, Some(first_line)),
                Err(error) => {
                    self.publish_unhanded(session_id, &first_line);
                    return Err(error);
                }
            }
        };
        let connected: Result<_, Box<dyn Error + Send + Sync>> = async {
            let socket = live
                .messaging_socket
                .as_ref()
                .ok_or(ClaudeInboxRefusal::NoProcessSocket)?;
            let sender = self
                .receipt_address(origin.as_ref().map(|(_, place)| place))
                .await?;
            let receiver = self.receipt_address(socket.place()).await?;
            Ok((socket.connect().await?, sender, receiver))
        }
        .await;
        let (process, sender, receiver) = match connected {
            Ok(process) => process,
            Err(error) => {
                let lost = match held_line {
                    Some(line) => Some(line),
                    None => read_first_line(&mut from_sender).await?,
                };
                if let Some(line) = lost {
                    self.publish_unhanded(session_id, &line);
                }
                return Err(error);
            }
        };
        let (mut from_process, mut to_process) = tokio::io::split(process);
        let inbound = async {
            let mut line = held_line.unwrap_or_default();
            loop {
                if line.is_empty() && read_inbox_line(&mut from_sender, &mut line).await? == 0 {
                    break;
                }
                // Hosted and direct peers can both start a turn. Wait only on this
                // process's own relaunch, with the whole frame read and no locks held.
                // Process replies and control messages keep flowing independently.
                if let Some(ready) = &live.inbox_ready {
                    ready.wait().await;
                }
                // A connected sender can write again long after the receiver
                // was selected or woken. Verify the same live process before
                // installing a receipt route or handing over this input.
                let router = self
                    .session_message_readings
                    .require_port()
                    .map_err(io::Error::other)?;
                match router.route_inbox(session_id, None).await {
                    Ok(SessionInboxRoute::Forward)
                        if self
                            .slots
                            .live_session(session_id)
                            .is_some_and(|now| Arc::ptr_eq(&now, &live)) => {}
                    route => {
                        self.publish_unhanded(session_id, &line);
                        return Err(route.err().map_or_else(
                            || io::Error::from(io::ErrorKind::NotConnected),
                            io::Error::other,
                        ));
                    }
                }
                let text = line.strip_suffix(b"\n").unwrap_or(&line);
                if let Some(mut forwarded) = forwarding.forward_line(
                    text,
                    session_inbox,
                    origin.as_ref(),
                    sender.as_str(),
                    receiver.as_str(),
                ) {
                    forwarded.push(b'\n');
                    to_process.write_all(&forwarded).await?;
                }
                line.clear();
            }
            to_process.shutdown().await
        };
        let outbound = tokio::io::copy(&mut from_process, &mut to_sender);
        tokio::try_join!(inbound, outbound)?;
        Ok(())
    }

    // Wakes the sleeping session for a message and answers its live process once the wake, or a
    // restart under way, brought it up. Fails as the wake fails, and with `NoProcess` where no
    // process came up within the first line's bound.
    async fn wake_for_message(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<LiveClaudeSession>, Box<dyn Error + Send + Sync>> {
        self.session_wakes
            .require_port()?
            .wake_for_message(session_id)
            .await?;
        // A restart or a wake still bringing the process up is waited out, so the line reaches
        // the process it brings up.
        tokio::time::timeout(
            FIRST_LINE_LIMIT,
            self.slots.live_after_transitions(session_id),
        )
        .await
        .ok()
        .flatten()
        .ok_or_else(|| Box::from(ClaudeInboxRefusal::NoProcess))
    }

    // Reads the message the frame `line` carries as not delivered, the hand-off having lost it;
    // a line naming no message reads nothing.
    fn publish_unhanded(&self, session_id: SessionId, line: &[u8]) {
        let message_id = serde_json::from_slice::<serde_json::Value>(line)
            .ok()
            .and_then(|frame| frame.get("msg_id")?.as_str().map(str::to_owned));
        if let (Some(message_id), Some(publisher)) =
            (message_id, self.session_message_readings.port())
            && self.hosted.forget_for(session_id, &message_id)
        {
            publisher.publish(SessionMessageReading::NotDelivered { message_id });
        }
    }
}

// Allow the JSON message budget plus its newline. An extra payload byte closes this
// connection without allocating for or draining the rest of the frame.
async fn read_inbox_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> io::Result<usize> {
    let read = reader
        .take(MAX_MESSAGE_BYTES as u64 + 1)
        .read_until(b'\n', line)
        .await?;
    if read > MAX_MESSAGE_BYTES && !line.ends_with(b"\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the inbox frame exceeds the message byte limit",
        ));
    }
    Ok(read)
}

// Reads the sender's first line within its bound; `None` where none came whole in time.
async fn read_first_line(
    from_sender: &mut BufReader<ReadHalf<Connection>>,
) -> io::Result<Option<Vec<u8>>> {
    let mut first_line = Vec::new();
    let Ok(read) = tokio::time::timeout(
        FIRST_LINE_LIMIT,
        read_inbox_line(from_sender, &mut first_line),
    )
    .await
    else {
        return Ok(None);
    };
    read?;
    Ok(first_line.ends_with(b"\n").then_some(first_line))
}

/// Removes only socket files. A regular file or a link with an inbox name stays untouched.
pub(super) fn remove_if_socket(path: &Path) -> io::Result<()> {
    if let SocketPathEntry::Socket(_) = read_socket_path_entry(path)?
        && let Err(error) = std::fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    Ok(())
}

async fn remove_socket_file(path: &Path) -> io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || remove_if_socket(&path))
        .await
        .map_err(io::Error::other)?
}

/// Sweeps a stopped run's sockets after two refused connections. Fails if the folder cannot
/// be listed, and records individual failures without removing the corresponding socket.
pub(super) async fn remove_left_sockets(folder: &Path) -> io::Result<()> {
    let mut entries = match tokio::fs::read_dir(folder).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut refused = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_name().to_str().is_some_and(is_inbox_socket_name) {
            continue;
        }
        let socket = entry.path();
        if is_refused(&socket).await {
            refused.push(socket);
        }
    }
    if refused.is_empty() {
        return Ok(());
    }
    tokio::time::sleep(REFUSED_RECHECK_WAIT).await;
    for socket in refused {
        if !is_refused(&socket).await {
            continue;
        }
        if let Err(error) = remove_socket_file(&socket).await {
            record_inbox_failure(None, "removing a socket a run left", &error);
        }
    }
    Ok(())
}

// Whether a connect to `socket` is refused; a connection made is closed at once, and any other
// failure is logged and reads as not refused, so the socket is kept.
async fn is_refused(socket: &Path) -> bool {
    match connect_socket(socket).await {
        Ok(connection) => {
            drop(connection);
            false
        }
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => true,
        Err(error) => {
            record_inbox_failure(None, "reaching a socket a run left", &error);
            false
        }
    }
}

/// Binds an inbox, making a missing folder private and replacing an abandoned socket file.
pub(super) async fn bind_inbox(path: &Path) -> io::Result<LocalSocketListener> {
    let Some(LocalSocketAddress::File(path)) = local_socket_address(path) else {
        return DaemonRunFolder::bind_bridge(path);
    };
    if let Some(folder) = path.parent() {
        create_missing_private_folders(folder)?;
    }
    match DaemonRunFolder::bind_bridge(path) {
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            match connect_socket(path).await {
                Err(connect_error) if found_no_listener(&connect_error) => {
                    remove_socket_file(path).await?;
                    DaemonRunFolder::bind_bridge(path)
                }
                Ok(_) | Err(_) => Err(error),
            }
        }
        bound => bound,
    }
}

// A native listener can retry in place. The guest's binding task must renew its lease
// once an accept and its retry have both failed.
async fn accept_connection(
    listener: &mut Listener,
    session: Option<SessionId>,
) -> Option<Connection> {
    loop {
        match listener.accept().await {
            Ok(connection) => return Some(connection),
            Err(error) => record_inbox_failure(session, "accepting an inbox connection", &error),
        }
        if matches!(listener, Listener::Guest { .. }) {
            return None;
        }
        tokio::time::sleep(ACCEPT_RETRY_WAIT).await;
    }
}

// Accepts each connection to one session's inbox and carries it on its own task, until the
// listener's task is aborted, which ends every connection with it.
async fn serve_session_inbox(
    inboxes: Weak<ClaudeSessionInboxes>,
    session_id: SessionId,
    session_inbox: String,
    mut listener: Listener,
) {
    let session_inbox: Arc<str> = session_inbox.into();
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = accept_connection(&mut listener, Some(session_id)),
                if connections.len() < MAX_CONNECTIONS => {
                let Some(connection) = accepted else {
                    return;
                };
                let Some(inboxes) = inboxes.upgrade() else {
                    return;
                };
                let session_inbox = Arc::clone(&session_inbox);
                let origin = listener.origin();
                connections.spawn(async move {
                    let carried = inboxes
                        .carry(session_id, &session_inbox, origin, connection)
                        .await;
                    if let Err(error) = carried {
                        record_inbox_failure(
                            Some(session_id),
                            "passing an inbox connection to the session's process",
                            &*error,
                        );
                    }
                });
            }
            Some(ended) = connections.join_next() => {
                if let Err(error) = ended {
                    record_inbox_failure(Some(session_id), "carrying an inbox connection", &error);
                }
            }
        }
    }
}

// Reads every line written to the daemon's inbox, passing each answer to a forwarded frame on to
// that frame's sender, settling each awaited idle notice's reply wait in `peer_replies`, and
// publishing what each other receipt tells to `readings`, once registered.
async fn serve_daemon_inbox(
    forwarding: Arc<ClaudeInboxForwarding>,
    readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
    peer_replies: Arc<ClaudePeerReplies>,
    hosted: Arc<crate::delivery::peer_arrival::ClaudeHostedMessages>,
    mut listener: Listener,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = accept_connection(&mut listener, None),
                if connections.len() < MAX_CONNECTIONS => {
                let Some(connection) = accepted else {
                    return;
                };
                let forwarding = Arc::clone(&forwarding);
                let readings = Arc::clone(&readings);
                let peer_replies = Arc::clone(&peer_replies);
                let hosted = Arc::clone(&hosted);
                connections.spawn(async move {
                    let passed =
                        pass_answers(&forwarding, &readings, &peer_replies, &hosted, connection);
                    if let Err(error) = passed.await {
                        record_inbox_failure(None, "reading the daemon's inbox", &error);
                    }
                });
            }
            Some(ended) = connections.join_next() => {
                if let Err(error) = ended {
                    record_inbox_failure(None, "reading the daemon's inbox", &error);
                }
            }
        }
    }
}

// Passes each answer one connection to the daemon's inbox carries to the sender of the frame it
// answers. Of each other line that is a receipt, an idle notice a reply wait in `peer_replies`
// awaits settles that wait, and any other receipt's readings are published to `readings`, read at
// each receipt so a publisher registered after the bind still takes them; a receipt read before
// then is dropped, and a line of neither kind has nowhere to go, logged once for the connection.
// Fails as the connection cannot be read.
async fn pass_answers(
    forwarding: &ClaudeInboxForwarding,
    readings: &PortRegistration<Arc<dyn SessionMessageReadingPublisher>>,
    peer_replies: &ClaudePeerReplies,
    hosted: &crate::delivery::peer_arrival::ClaudeHostedMessages,
    connection: Connection,
) -> io::Result<()> {
    let mut lines = BufReader::new(connection);
    let mut line = Vec::new();
    let mut is_unread_logged = false;
    while read_inbox_line(&mut lines, &mut line).await? > 0 {
        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        if let Some((route, mut answer)) = forwarding.route_answer(text) {
            answer.push(b'\n');
            // A sender that stopped listening misses its answer; the next ones still go.
            if let Err(error) = write_answer(&route, &answer).await {
                record_inbox_failure(None, "passing an answer to its sender", &error);
            }
        } else if let Some(receipt) = read_receipt(text) {
            let is_awaited_notice = match &receipt {
                ClaudeInboxReceipt::IdleNotice { orig_msg_id, .. } => {
                    peer_replies.take_idle_notice(orig_msg_id).await
                }
                ClaudeInboxReceipt::MessageStatus { .. } | ClaudeInboxReceipt::FarReply(_) => false,
            };
            if !is_awaited_notice && let Some(publisher) = readings.port() {
                for reading in session_message_readings(receipt) {
                    if let SessionMessageReading::Refused { message_id, .. }
                    | SessionMessageReading::NotDelivered { message_id } = &reading
                    {
                        hosted.forget(message_id);
                        peer_replies.refused(message_id);
                    }
                    publisher.publish(reading);
                }
            }
        } else if !is_unread_logged {
            is_unread_logged = true;
            tracing::debug!("the daemon's inbox received a line that is no answer and no receipt");
        }
        line.clear();
    }
    Ok(())
}

// Writes one answer to the sender listening at `sender_socket`.
async fn write_answer(route: &ClaudeReceiptRoute, answer: &[u8]) -> io::Result<()> {
    if let Some((spawner, place)) = &route.guest {
        return distribution::write_answer(spawner, place, &route.sender_socket, answer).await;
    }
    let mut sender = connect_socket(&route.sender_socket).await?;
    sender.write_all(answer).await?;
    sender.shutdown().await
}

/// Records a listener or forwarding failure without disrupting other sessions.
pub(super) fn record_inbox_failure(
    session_id: Option<SessionId>,
    step: &str,
    error: &(dyn Error + 'static),
) {
    record_unheard_claude_failure(
        DriverDiagnosticKind::SessionInboxFailed,
        session_id,
        step,
        error,
    );
}

#[cfg(test)]
mod tests;
