//! The daemon's tool servers as a provider reaches them in process, over its own control channel:
//! one rmcp server per connection, fed the messages the channel carries and answering through it.
//! Each request is stamped with the route and secret of the spawn that opened the connection, so
//! the server admits it against that spawn's entry exactly as it admits a request on the listener,
//! and a replaced spawn's connection is refused. A connection that opens with a handshake is told
//! of each change to the spawn's tool list on its own, since such a client opens no standing
//! stream.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::channel::{mpsc, oneshot};
use futures::future::{BoxFuture, ready};
use futures::{FutureExt as _, SinkExt as _, StreamExt as _};
use http::HeaderValue;
use http::header::AUTHORIZATION;
use http::request::Parts;
use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, GetExtensions as _, JsonRpcMessage, RequestId,
    ServerJsonRpcMessage,
};
use rmcp::{Peer, RoleServer, ServiceExt as _};
use serde_json::json;
use serde_json::value::RawValue;
use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_provider::port::in_process_tool_servers::InProcessOpening;
use sidekicks_provider::port::in_process_tool_servers::{
    InProcessToolServerError, InProcessToolServerOutbound, InProcessToolServers,
    SpawnInProcessToolServers, ToolServerSecretError,
};
use sidekicks_provider::port::tool_server_route::{
    FrontedConnection, FrontedServer, ToolServerSpawn,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::tools::entries::{
    SentListingMark, StandingStreamEvent, StandingStreamMarks, ToolServerClient, ToolServerEntries,
    ToolServerEntryGuard,
};
use crate::tools::server::{AgentToolServer, ToolServerPath};

/// Messages a connection holds in each direction before a sender waits: a bound in messages, not
/// bytes, to which each live sender adds one slot of its own.
const CONNECTION_BUFFER: usize = 8;

/// The requests a connection's server has yet to answer, by request id.
type PendingCalls = Mutex<HashMap<RequestId, PendingCall>>;

struct PendingCall {
    answer: oneshot::Sender<Box<RawValue>>,
    withdrawal: CancellationToken,
}

/// The daemon's server as a provider reaches it in process, each spawn's connection admitted by
/// that spawn's own entry.
pub struct InProcessAgentToolServers {
    /// Every live spawn's entry.
    entries: Arc<ToolServerEntries>,
    /// The server each connection is served by.
    server: AgentToolServer,
}

/// One spawn's connection to the daemon's server, and the entry that admits it.
struct SpawnToolServers {
    /// The server a new connection is served by.
    server: AgentToolServer,
    entries: Arc<ToolServerEntries>,
    channels: Mutex<HashMap<String, Arc<ServerChannel>>>,
    /// Keeps the spawn's entry in the table while the spawn holds its servers.
    entry: ToolServerEntryGuard,
}

struct ServerChannel {
    path: ToolServerPath,
    /// The route and secret stamped on each request, as the listener would hand them over.
    route: Parts,
    /// The spawn's own conversation as a client of its server, whose tool-list changes a
    /// handshake's connection is told of; `None` for a spawn replaced as it opened, whose
    /// connection is refused.
    client: Option<Arc<ToolServerClient>>,
    /// The connection, opened at the spawn's first message.
    connection: Mutex<Option<Connection>>,
}

/// One running rmcp server and the channels it reads and writes.
struct Connection {
    /// The provider's messages, as the server reads them.
    incoming: mpsc::Sender<ClientJsonRpcMessage>,
    /// The requests still waiting on the server's answer.
    pending: Arc<PendingCalls>,
    /// Serves the connection.
    _serving: AbortOnDropHandle<()>,
    /// Hands the server's answers to their requests and its own messages to the provider.
    _routing: AbortOnDropHandle<()>,
}

/// A request handed to the server and not yet answered: dropped before its answer, it tells the
/// server the call was canceled, which drops the call's work.
struct OpenCall {
    /// This occurrence alone can retire its pending entry.
    withdrawal: CancellationToken,
    /// Local loss still reaches the server if its notification queue fills.
    disconnected: CancellationToken,
    /// The request.
    id: RequestId,
    /// Where its answer is awaited.
    pending: Arc<PendingCalls>,
    /// Where the cancellation goes.
    incoming: mpsc::Sender<ClientJsonRpcMessage>,
    /// Whether its answer came.
    is_settled: bool,
}

impl InProcessAgentToolServers {
    /// The in-process servers over `server`, adding each spawn's entry to `entries`.
    pub fn new(entries: Arc<ToolServerEntries>, server: AgentToolServer) -> Self {
        Self { entries, server }
    }
}

impl InProcessToolServers for InProcessAgentToolServers {
    fn open(
        &self,
        spawn: ToolServerSpawn,
    ) -> Result<Arc<dyn SpawnInProcessToolServers>, ToolServerSecretError> {
        let token = BearerToken::mint().map_err(ToolServerSecretError)?;
        let path = ToolServerPath {
            session_id: spawn.session_id,
            conversation: spawn.conversation,
            server_name: DAEMON_TOOL_SERVER_NAME.to_owned(),
        };
        let route = request_parts(&path, &token);
        let entry = self
            .entries
            .insert(spawn, vec![(DAEMON_TOOL_SERVER_NAME, token)]);
        let channel = ServerChannel::new(&self.entries, path, route);
        Ok(Arc::new(SpawnToolServers {
            server: self.server.clone(),
            entries: self.entries.clone(),
            channels: Mutex::new(HashMap::from([(
                DAEMON_TOOL_SERVER_NAME.to_owned(),
                channel,
            )])),
            entry,
        }))
    }
}

fn request_parts(path: &ToolServerPath, token: &BearerToken) -> Parts {
    http::Request::builder()
        .uri(path.to_string())
        .header(AUTHORIZATION, token.header_value().as_str())
        .body(())
        .expect("a tool server's path and a hex secret make a request")
        .into_parts()
        .0
}

impl SpawnInProcessToolServers for SpawnToolServers {
    fn callback_check(&self) -> Option<sidekicks_provider::port::tool_server_route::CallbackCheck> {
        Some(self.entry.registration().callbacks(
            self.server.session_tools.into(),
            self.entries.browser.clone(),
        ))
    }

    fn refresh_browser_tools(&self) {
        self.entry.refresh_browser_tools();
    }

    fn front(
        &self,
        servers: Vec<FrontedServer>,
    ) -> BoxFuture<'_, Result<(), ToolServerSecretError>> {
        async move {
            let Some(proxy) = self.entries.proxy.as_ref() else {
                return Ok(());
            };
            let registration = self.entry.registration();
            let mut admitted = Vec::new();
            let mut added = Vec::new();
            let mut preserved = Vec::new();
            for server in servers {
                if server.provider_name.as_str() == DAEMON_TOOL_SERVER_NAME
                    || !proxy.signed_in(&server).await
                {
                    continue;
                }
                if let Some(existing) = lock(&self.channels).get(server.provider_name.as_str())
                    && existing
                        .external()
                        .is_some_and(|external| external.matches(&server))
                {
                    preserved.push(existing.path.server_name.clone());
                    continue;
                }
                let path = registration.path(&server, blake3::Hasher::new());
                let token = BearerToken::mint().map_err(ToolServerSecretError)?;
                let route = request_parts(&path, &token);
                added.push((
                    server.provider_name.as_str().to_owned(),
                    path.clone(),
                    route,
                ));
                admitted.push((server, path, token));
            }
            let mut channels = lock(&self.channels);
            registration.replace(proxy.as_ref(), admitted, &preserved);
            channels.retain(|name, channel| {
                name == DAEMON_TOOL_SERVER_NAME || preserved.contains(&channel.path.server_name)
            });
            for (name, path, route) in added {
                channels.insert(name, ServerChannel::new(&self.entries, path, route));
            }
            Ok(())
        }
        .boxed()
    }

    fn connection(&self, name: &str) -> Option<Arc<dyn FrontedConnection>> {
        lock(&self.channels).get(name)?.external().cloned()
    }

    fn server_names(&self) -> Vec<String> {
        let mut names = lock(&self.channels).keys().cloned().collect::<Vec<_>>();
        names.sort_unstable();
        names
    }

    fn handle(
        &self,
        server_name: String,
        message: Box<RawValue>,
        opening: Option<InProcessOpening>,
        outbound: Arc<dyn InProcessToolServerOutbound>,
    ) -> BoxFuture<'static, Result<Option<Box<RawValue>>, InProcessToolServerError>> {
        let Some(channel) = lock(&self.channels).get(&server_name).cloned() else {
            return ready(Err(InProcessToolServerError::ServerNotFound {
                server_name,
            }))
            .boxed();
        };
        let read = match serde_json::from_str::<ClientJsonRpcMessage>(message.get()) {
            Ok(read) => read,
            Err(error) => {
                return ready(Err(InProcessToolServerError::Failed(Box::new(error)))).boxed();
            }
        };
        let (mut incoming, pending) = channel.connection(&self.server, server_name, outbound);
        match read {
            JsonRpcMessage::Request(mut request) => {
                let extensions = request.request.extensions_mut();
                extensions.insert(channel.route.clone());
                let opening = opening.unwrap_or_default();
                let withdrawal = opening.withdrawal.clone();
                let disconnected = opening.disconnected.clone();
                extensions.insert(opening);
                let (answer, answered) = oneshot::channel();
                // Both the server and its reply channel correlate by id alone.
                // Refuse a collision before either one can replace the live call.
                {
                    let mut calls = lock(&pending);
                    let Entry::Vacant(slot) = calls.entry(request.id.clone()) else {
                        return ready(Err(InProcessToolServerError::Failed(
                            "a tool server request with this id is already pending".into(),
                        )))
                        .boxed();
                    };
                    slot.insert(PendingCall {
                        answer,
                        withdrawal: withdrawal.clone(),
                    });
                }
                let call = OpenCall {
                    disconnected,
                    withdrawal,
                    id: request.id.clone(),
                    pending,
                    incoming: incoming.clone(),
                    is_settled: false,
                };
                async move {
                    // A cancellation can reach the server before this future
                    // is first polled. Enqueue only the original admission.
                    {
                        let calls = lock(&call.pending);
                        if calls
                            .get(&call.id)
                            .is_some_and(|slot| slot.withdrawal == call.withdrawal)
                        {
                            incoming
                                .try_send(JsonRpcMessage::Request(request))
                                .map_err(|error| connection_closed(error.into_send_error()))?;
                        }
                    }
                    let reply = answered.await.map_err(|unanswered| {
                        InProcessToolServerError::Failed(Box::new(unanswered))
                    })?;
                    call.settle();
                    Ok(Some(reply))
                }
                .boxed()
            }
            other @ (JsonRpcMessage::Response(_)
            | JsonRpcMessage::Notification(_)
            | JsonRpcMessage::Error(_)) => {
                // rmcp drops a canceled request's reply, so the call waiting on it ends here.
                if let JsonRpcMessage::Notification(notification) = &other
                    && let ClientNotification::CancelledNotification(cancelled) =
                        &notification.notification
                    && let Some(request_id) = &cancelled.params.request_id
                {
                    // The fresh sender has a slot of its own. Queue this
                    // cancellation before releasing the id to another request.
                    let mut calls = lock(&pending);
                    if let Some(call) = calls.remove(request_id) {
                        call.withdrawal.cancel();
                    }
                    let sent = incoming
                        .try_send(other)
                        .map_err(|error| connection_closed(error.into_send_error()));
                    return ready(sent.map(|()| None)).boxed();
                }
                async move {
                    incoming.send(other).await.map_err(connection_closed)?;
                    Ok(None)
                }
                .boxed()
            }
        }
    }
}

impl ServerChannel {
    fn new(entries: &ToolServerEntries, path: ToolServerPath, route: Parts) -> Arc<Self> {
        let client = entries
            .admitted_client(
                &path,
                route.headers.get(AUTHORIZATION).map(HeaderValue::as_bytes),
            )
            .map(Arc::new);
        Arc::new(Self {
            path,
            route,
            client,
            connection: Mutex::new(None),
        })
    }

    fn external(&self) -> Option<&Arc<dyn FrontedConnection>> {
        self.client.as_ref()?.external()
    }

    // The live connection, opened anew when there is none or its server has ended, its server's
    // own messages sent through `outbound`.
    fn connection(
        &self,
        server: &AgentToolServer,
        server_name: String,
        outbound: Arc<dyn InProcessToolServerOutbound>,
    ) -> (mpsc::Sender<ClientJsonRpcMessage>, Arc<PendingCalls>) {
        let mut connection = lock(&self.connection);
        if let Some(live) = connection
            .as_ref()
            .filter(|live| !live.incoming.is_closed())
        {
            return (live.incoming.clone(), Arc::clone(&live.pending));
        }
        let opened = open_connection(server.clone(), self.client.clone(), server_name, outbound);
        let handles = (opened.incoming.clone(), Arc::clone(&opened.pending));
        *connection = Some(opened);
        handles
    }
}

impl OpenCall {
    // The answer came, so nothing is canceled.
    fn settle(mut self) {
        self.is_settled = true;
    }
}

impl Drop for OpenCall {
    fn drop(&mut self) {
        // An answer already taken off the table needs no cancellation.
        if self.is_settled {
            return;
        }
        self.disconnected.cancel();
        let notice = cancellation_of(&self.id);
        let mut pending = lock(&self.pending);
        if pending
            .get(&self.id)
            .is_none_or(|call| call.withdrawal != self.withdrawal)
        {
            return;
        }
        pending.remove(&self.id);
        let sent = notice.map(|frame| {
            self.incoming
                .try_send(frame)
                .map_err(mpsc::TrySendError::into_send_error)
        });
        drop(pending);
        let sent = match sent {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a dropped call's cancellation could not be composed"
                );
                return;
            }
        };
        if let Err(error) = sent {
            tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "a dropped call's cancellation did not reach its server"
            );
        }
    }
}

// Starts one rmcp server on a pair of channels, with the task that routes what it writes. Once a
// handshake opened it, the connection is told of every change to `client`'s tool list made after
// it opened, until it ends.
fn open_connection(
    server: AgentToolServer,
    client: Option<Arc<ToolServerClient>>,
    server_name: String,
    outbound: Arc<dyn InProcessToolServerOutbound>,
) -> Connection {
    let (incoming, from_provider) = mpsc::channel::<ClientJsonRpcMessage>(CONNECTION_BUFFER);
    let (to_provider, outgoing) = mpsc::channel::<ServerJsonRpcMessage>(CONNECTION_BUFFER);
    let pending = Arc::new(PendingCalls::default());
    // Taken before the client can list, so no change its listing missed goes untold.
    let watch = client.map(|client| {
        let marks = client.open_standing_stream(SentListingMark::Sent(Some(client.listing_mark())));
        (client, marks)
    });
    let serving = tokio::spawn(async move {
        match server.serve((to_provider, from_provider)).await {
            Ok(running) => {
                // Only a handshake gives the peer its info; a client that opens without one
                // hears of changes on the standing stream it opens itself.
                let handshake_watch = watch.filter(|_| running.peer().peer_info().is_some());
                let ended = if let Some((client, marks)) = handshake_watch {
                    let announcing = announce_tool_changes(&client, marks, running.peer().clone());
                    let waiting = running.waiting();
                    tokio::pin!(waiting);
                    tokio::select! {
                        ended = &mut waiting => ended,
                        () = announcing => waiting.await,
                    }
                } else {
                    running.waiting().await
                };
                if let Err(error) = ended {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "an in-process tool server's connection ended abnormally"
                    );
                }
            }
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "an in-process tool server's handshake failed"
            ),
        }
    });
    let routing = tokio::spawn(route_outgoing(
        outgoing,
        Arc::clone(&pending),
        server_name,
        outbound,
    ));
    Connection {
        incoming,
        pending,
        _serving: AbortOnDropHandle::new(serving),
        _routing: AbortOnDropHandle::new(routing),
    }
}

// Tells `peer` once of each run of changes to `client`'s tool list since `marks`, until the
// spawn drops or the connection no longer takes a message.
async fn announce_tool_changes(
    client: &ToolServerClient,
    mut marks: StandingStreamMarks,
    peer: Peer<RoleServer>,
) {
    while let StandingStreamEvent::ToolsChanged = client.next_standing_event(&mut marks).await {
        if let Err(error) = peer.notify_tool_list_changed().await {
            tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "an in-process tool server's connection took no tool-list change"
            );
            return;
        }
    }
}

// Hands each answer the server writes to the request it answers and each notification to the
// provider; a request of the server's own, which no server sends, is dropped, since nothing would
// answer it. Once the server ends, every request still waiting fails.
async fn route_outgoing(
    mut outgoing: mpsc::Receiver<ServerJsonRpcMessage>,
    pending: Arc<PendingCalls>,
    server_name: String,
    outbound: Arc<dyn InProcessToolServerOutbound>,
) {
    while let Some(message) = outgoing.next().await {
        let answered = match &message {
            JsonRpcMessage::Response(response) => Some(Some(response.id.clone())),
            JsonRpcMessage::Error(error) => Some(error.id.clone()),
            JsonRpcMessage::Notification(_) => None,
            JsonRpcMessage::Request(_) => {
                tracing::warn!("an in-process tool server sent a request, which nothing answers");
                continue;
            }
        };
        let written = serde_json::value::to_raw_value(&message);
        match (answered, written) {
            (Some(id), written) => {
                let waiting = id.and_then(|id| lock(&pending).remove(&id));
                match (waiting, written) {
                    (Some(waiting), Ok(reply)) => {
                        if waiting.answer.send(reply).is_err() {
                            tracing::debug!("an answer came for a call its caller dropped");
                        }
                    }
                    // Dropping the waiting end fails the call.
                    (Some(_), Err(error)) => tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "an in-process tool server's answer could not be written"
                    ),
                    (None, _) => {
                        tracing::debug!("an answer came for no call the connection holds");
                    }
                }
            }
            (None, Ok(sent)) => {
                if let Err(error) = outbound.send(server_name.clone(), sent).await {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "an in-process tool server's message did not reach the provider"
                    );
                }
            }
            (None, Err(error)) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "an in-process tool server's message could not be written"
            ),
        }
    }
    lock(&pending).clear();
}

// The notice that cancels the request `id`.
fn cancellation_of(id: &RequestId) -> Result<ClientJsonRpcMessage, serde_json::Error> {
    serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": id},
    }))
}

fn connection_closed(error: mpsc::SendError) -> InProcessToolServerError {
    InProcessToolServerError::Failed(Box::new(error))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use futures::FutureExt as _;
    use futures::future::BoxFuture;
    use serde_json::value::RawValue;
    use serde_json::{Value, json};
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_provider::driver::test_registry::first_provider;
    use sidekicks_provider::port::in_process_tool_servers::{
        InProcessToolServerError, InProcessToolServerOutbound, InProcessToolServers,
        SpawnInProcessToolServers,
    };
    use sidekicks_provider::port::tool_server_route::{ToolServerConversation, ToolServerSpawn};
    use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

    use super::InProcessAgentToolServers;
    use crate::tools::listener::tests::FIRST_SESSION;
    use crate::tools::server::tests::fixture;
    use crate::tools::session::{list, wait};

    /// The provider's channel, which takes every message the server sends of its own.
    struct Channel;

    impl InProcessToolServerOutbound for Channel {
        fn send(
            &self,
            _server_name: String,
            _message: Box<RawValue>,
        ) -> BoxFuture<'_, Result<(), InProcessToolServerError>> {
            async { Ok(()) }.boxed()
        }
    }

    /// Sends `message` to `servers`' daemon server and reads its reply, `Null` for none.
    async fn send(servers: &Arc<dyn SpawnInProcessToolServers>, message: &Value) -> Value {
        let raw = RawValue::from_string(message.to_string()).expect("the message is JSON");
        let reply = servers
            .handle(
                DAEMON_TOOL_SERVER_NAME.to_owned(),
                raw,
                None,
                Arc::new(Channel),
            )
            .await
            .expect("the server takes the message");
        reply.map_or(Value::Null, |reply| {
            serde_json::from_str(reply.get()).expect("the reply is JSON")
        })
    }

    /// The handshake, then its `initialized` notice; answers the handshake's reply.
    async fn connect(servers: &Arc<dyn SpawnInProcessToolServers>) -> Value {
        let handshake = send(
            servers,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"},
                },
            }),
        )
        .await;
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(send(servers, &initialized).await, Value::Null);
        handshake
    }

    fn list_tools(id: u64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"})
    }

    // A held call the provider cancels with `notifications/cancelled` alone, its call still
    // awaited, ends with an error and its work dropped. Killed by leaving the canceled request
    // waiting, since the server writes no answer for a canceled request.
    #[tokio::test]
    async fn a_cancel_notice_alone_ends_a_held_in_process_call() {
        let mut fixture = fixture();
        drop(fixture.spawns[0].1.take());
        let servers =
            InProcessAgentToolServers::new(Arc::clone(&fixture.entries), (fixture.server)());
        let session_id = SessionId::new(FIRST_SESSION).expect("the text is a UUID");
        let spawn = servers
            .open(ToolServerSpawn {
                session_id,
                conversation: ToolServerConversation::of_session(session_id),
                provider: first_provider(),
                dispatcher: Arc::clone(fixture.spawns[0].0.dispatcher()),
                bridge: sidekicks_provider::driver::native_helpers::BridgeListing::from_admission(
                    fixture.spawns[0].0.admission(),
                    None,
                ),
                hook_tools: None,
            })
            .expect("the system's random source reads");
        connect(&spawn).await;
        let call = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": wait::DESCRIPTION.name, "arguments": {}},
        });
        let raw = RawValue::from_string(call.to_string()).expect("the call is JSON");
        let held = spawn.handle(
            DAEMON_TOOL_SERVER_NAME.to_owned(),
            raw,
            None,
            Arc::new(Channel),
        );
        tokio::pin!(held);
        tokio::select! {
            () = fixture.ports.wait_started.notified() => {}
            answered = &mut held => panic!("the held call answered: {answered:?}"),
        }

        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 7},
        });
        assert_eq!(send(&spawn, &cancel).await, Value::Null);
        let ended = tokio::time::timeout(Duration::from_secs(10), held)
            .await
            .expect("the canceled call ends");

        // The server drops the call's work on its own task once it reads the notice.
        let is_dropped = tokio::time::timeout(Duration::from_secs(10), async {
            while !fixture.ports.is_wait_dropped.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        assert!(ended.is_err(), "the canceled call ends with an error");
        assert!(is_dropped.is_ok(), "the canceled call's work is dropped");
    }

    // A connection lists and calls the daemon's tools in process, a second handshake on it is
    // served, and once a later spawn of the conversation replaced its entry the earlier spawn's
    // connection is refused while the new one is served. Killed by the in-process path skipping the
    // entry's secret, which serves the replaced spawn's connection.
    #[tokio::test]
    async fn a_connection_lists_and_calls_in_process_and_a_replaced_spawns_is_refused() {
        let mut fixture = fixture();
        drop(fixture.spawns[0].1.take());
        let servers =
            InProcessAgentToolServers::new(Arc::clone(&fixture.entries), (fixture.server)());
        let session_id = SessionId::new(FIRST_SESSION).expect("the text is a UUID");
        let spawn = || ToolServerSpawn {
            session_id,
            conversation: ToolServerConversation::of_session(session_id),
            provider: first_provider(),
            dispatcher: Arc::clone(fixture.spawns[0].0.dispatcher()),
            bridge: sidekicks_provider::driver::native_helpers::BridgeListing::from_admission(
                fixture.spawns[0].0.admission(),
                None,
            ),
            hook_tools: None,
        };
        let first = servers
            .open(spawn())
            .expect("the system's random source reads");
        assert_eq!(first.server_names(), [DAEMON_TOOL_SERVER_NAME]);

        assert!(connect(&first).await["result"]["serverInfo"].is_object());
        assert!(
            connect(&first).await["result"].is_object(),
            "a second handshake on a live connection is served"
        );
        let listed = send(&first, &list_tools(2)).await;
        let tools = listed["result"]["tools"]
            .as_array()
            .expect("the listing holds tools");
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"] == list::DESCRIPTION.name)
        );
        let called = send(
            &first,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": list::DESCRIPTION.name, "arguments": {}},
            }),
        )
        .await;
        assert_eq!(called["id"], 3);
        assert_eq!(called["result"]["content"][0]["text"], "two sessions");

        let second = servers
            .open(spawn())
            .expect("the system's random source reads");
        let refused = send(&first, &list_tools(4)).await;
        assert!(refused["error"].is_object(), "{refused}");
        assert!(refused["result"].is_null());
        connect(&second).await;
        assert!(send(&second, &list_tools(5)).await["result"]["tools"].is_array());
    }
}
