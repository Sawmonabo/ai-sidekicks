//! The daemon's one MCP client, on `rmcp`: the connections a session's tool servers are reached
//! over, by stdio or at an address, each speaking either MCP Tasks protocol (2026-07-28 or
//! 2025-11-25); the `/` list's prompts read over those same connections; the resources a server
//! offers to attach, read over a connection made for the read; and the questions a server's task
//! asks, on the session's questions card.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::driver::commands::McpConnectionId;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::port::question::QuestionPort;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::outbound_http::outbound_client_builder;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
#[cfg(any(test, feature = "test-support"))]
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::binding::store::McpBindingKey;
use crate::client::connection::McpServerConnection;
use crate::client::connection::standing::{McpStandingConnection, McpStandingConnectionFeed};
use crate::client::prompts::PromptWatchers;
use crate::client::tasks::watches::TaskWatches;

mod calls;
mod connection;
pub mod dispatch;
pub(crate) mod http;
mod idle_window;
mod poll;
mod prompts;
pub mod proxy;
mod raw_copy;
mod requests;
pub mod resources;
mod stdio;
pub(crate) mod tasks;
#[cfg(test)]
mod test_server;

pub use stdio::{STDIO_SERVER_MODE, run_stdio_server};

/// The idle connections the HTTP client keeps per host: a server's standing event stream and one
/// request.
const IDLE_CONNECTIONS_PER_HOST: usize = 2;

/// A workflow's grant and working folder cannot be shared with a provider's child process.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ConnectionOwner {
    Session,
    Parallel(uuid::Uuid),
    Workflow {
        binding: Box<McpBindingKey>,
        sandboxed: bool,
        place: Option<Place>,
        working_folder: PathBuf,
    },
}

type StandingKey = (SessionId, String, ConnectionOwner);
type StandingConnections = HashMap<StandingKey, (McpStandingConnection, McpStandingConnectionFeed)>;

/// The standing connections of the sessions still open, and the sessions closed, of which none
/// opens again, so nothing made for one after its close is left open.
#[derive(Default)]
struct StandingState {
    connections: StandingConnections,
    fronts: HashMap<StandingKey, Weak<proxy::ConfiguredServer>>,
    /// Each session closed since the daemon started.
    closed_sessions: HashSet<SessionId>,
}

/// Why the client could not be made.
#[derive(Debug, thiserror::Error)]
pub enum McpClientError {
    /// The HTTP client every server at an address is reached through could not be built.
    #[error("the HTTP client for the tool servers could not be built")]
    HttpClient(#[source] reqwest::Error),
}

/// The client: each session's standing connection to each of its tool servers, whose feed holds
/// the live connection; the mark set when the daemon stops; the listeners of the servers'
/// prompts, the tasks they follow, and the one HTTP client every server at an address is reached
/// through.
pub struct McpClient {
    standing: Mutex<StandingState>,
    proxy: PortRegistration<Weak<proxy::ProxyServices>>,
    /// Set once the client stops, before any connection closes, so an end the stop caused is
    /// read as the stop.
    stopping: CancellationToken,
    /// The session closes under way and the restart sweep's resumes, which the stop waits for.
    closings: TaskTracker,
    /// One connection pool for every HTTP tool server of the daemon: at most two idle sockets per
    /// host, each closed by reqwest's 90 s idle timeout.
    http: reqwest::Client,
    prompt_watchers: Arc<PromptWatchers>,
    task_watches: Arc<TaskWatches>,
    /// The daemon's release version, which each connection declares to its server.
    release_version: ReleaseVersion,
    /// The program servers whose copy a resource read runs now, so each runs one copy at a time.
    resource_copies: KeyedLock<McpBindingKey>,
}

/// A test's view of one standing connection: a hold that keeps its close waiting, as a call under
/// way does, and its closed and stopping marks.
#[cfg(any(test, feature = "test-support"))]
pub struct McpStandingConnectionProbe(McpStandingConnection);

impl McpClient {
    /// A client asking its tasks' questions through `questions`, the drivers' questions card
    /// intake, and declaring `release_version`, the daemon's, to each server. Fails when its HTTP
    /// client cannot be built.
    pub fn new(
        questions: Arc<PortRegistration<Arc<dyn QuestionPort>>>,
        release_version: ReleaseVersion,
    ) -> Result<Self, McpClientError> {
        // No `timeout` or `read_timeout`: either would cut a quiet event stream; each request
        // keeps its own bound.
        let http = outbound_client_builder(IDLE_CONNECTIONS_PER_HOST)
            .build()
            .map_err(McpClientError::HttpClient)?;
        Ok(Self {
            standing: Mutex::new(StandingState::default()),
            proxy: PortRegistration::new("configured tool servers"),
            stopping: CancellationToken::new(),
            closings: TaskTracker::new(),
            http,
            prompt_watchers: Arc::new(PromptWatchers::default()),
            task_watches: Arc::new(TaskWatches::new(questions)),
            release_version,
            resource_copies: KeyedLock::new(),
        })
    }

    /// The standing connection of `session_id` to `server_name`, made at its first use; one
    /// already closed, kept nowhere, once the session closed or the client stopped.
    pub(crate) fn standing_connection(
        &self,
        session_id: SessionId,
        server_name: &McpServerName,
    ) -> McpStandingConnection {
        self.standing_for((
            session_id,
            server_name.as_str().to_owned(),
            ConnectionOwner::Session,
        ))
    }

    fn standing_for(&self, key: StandingKey) -> McpStandingConnection {
        let mut standing = lock(&self.standing);
        match self.standing_entry(&mut standing, key) {
            Some((connection, _)) => connection.clone(),
            None => McpStandingConnection::already_closed(self.stopping.clone()),
        }
    }

    /// Publishes `connection` as the live connection of its session to its server, then closes
    /// the one it replaced, so a task's follow finds the new connection before the old one's
    /// close cuts it. The connection stays open until the session's connections close; one added
    /// after its session closed, or while the client stops, is closed at once.
    async fn publish_connection(
        &self,
        key: StandingKey,
        connection: McpServerConnection,
    ) -> Arc<McpServerConnection> {
        let connection = Arc::new(connection);
        let published = {
            let mut standing = lock(&self.standing);
            self.standing_entry(&mut standing, key)
                .map(|(_, feed)| feed.publish(Some(Arc::clone(&connection))))
        };
        match published {
            Some(Some(replaced)) => replaced.close().await,
            Some(None) => {}
            // Nothing would ever close it.
            None => connection.close().await,
        }
        connection
    }

    // A task may be waiting for another registration of this name after a restart.
    fn registration_changed(&self, key: &StandingKey) {
        let session_key = (key.0, key.1.clone(), ConnectionOwner::Session);
        if let Some((_, feed)) = lock(&self.standing).connections.get(&session_key) {
            feed.registration_changed();
        }
    }

    // A delayed policy check can fail after this opening replaced a previous feed.
    // A later opener owns any newer connection, even if its standing key is identical.
    fn withdraw(&self, key: &StandingKey, connection: &Arc<McpServerConnection>) {
        let removed = lock(&self.standing)
            .connections
            .get(key)
            .filter(|(_, feed)| {
                feed.current()
                    .is_some_and(|live| Arc::ptr_eq(&live, connection))
            })
            .and_then(|(_, feed)| feed.publish(None));
        if let Some(removed) = removed {
            self.registration_changed(key);
            self.closings.spawn(async move { removed.close().await });
        }
    }

    /// Publishes a test server into the session's default feed.
    #[cfg(test)]
    pub(crate) async fn add_connection(
        &self,
        connection: McpServerConnection,
    ) -> Arc<McpServerConnection> {
        let key = (
            connection.scope.session_id,
            connection.scope.server_name.as_str().to_owned(),
            ConnectionOwner::Session,
        );
        self.publish_connection(key, connection).await
    }

    /// Starts closing every standing connection of `session_id`, as [`Self::close_session`]
    /// does, and returns at once; the client's stop waits for the close.
    pub fn start_session_close(self: &Arc<Self>, session_id: SessionId) {
        let client = Arc::clone(self);
        self.closings
            .spawn(async move { client.close_session(session_id).await });
    }

    /// Closes every standing connection of `session_id` at once: marks each closed, waits for the
    /// work it tracks, then closes its live connection as [`McpServerConnection::close`] says.
    /// Never fails.
    pub(crate) async fn close_session(&self, session_id: SessionId) {
        let feeds: Vec<McpStandingConnectionFeed> = {
            let mut standing = lock(&self.standing);
            standing.closed_sessions.insert(session_id);
            standing
                .connections
                .extract_if(|(session, _, _), _| *session == session_id)
                .map(|(_, (_, feed))| feed)
                .collect()
        };
        close_feeds(feeds).await;
    }

    /// Stops the client: sets its stopping mark first, so an end the stop causes writes nothing,
    /// then closes every session's standing connections as [`Self::close_session`] does and
    /// waits for every session close under way. Never fails.
    pub async fn stop(&self) {
        self.stopping.cancel();
        let feeds: Vec<McpStandingConnectionFeed> = lock(&self.standing)
            .connections
            .drain()
            .map(|(_, (_, feed))| feed)
            .collect();
        self.closings.close();
        tokio::join!(close_feeds(feeds), self.closings.wait());
    }

    /// A probe over the standing connection of `session_id` to `server_name`, for a test to hold
    /// it in use and read its marks.
    #[cfg(any(test, feature = "test-support"))]
    pub fn probe_standing_connection(
        &self,
        session_id: SessionId,
        server_name: &McpServerName,
    ) -> McpStandingConnectionProbe {
        McpStandingConnectionProbe(self.standing_connection(session_id, server_name))
    }

    /// The scope a new connection of `session_id` to `server_name` is opened in.
    pub(crate) fn connection_scope(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
    ) -> connection::McpConnectionScope {
        connection::McpConnectionScope {
            connection_id: McpConnectionId::try_from(mint_uuid_v7()).expect("a minted UUID"),
            sign_in: None,
            session_id,
            server_name,
            binding: None,
            workflow: None,
            sandbox: None,
            distribution: None,
            changed: None,
            route: None,
            opening_registration: None,
            opening: None,
            http: self.http.clone(),
            prompt_watchers: Arc::clone(&self.prompt_watchers),
            task_watches: Arc::clone(&self.task_watches),
            release_version: self.release_version.clone(),
        }
    }

    /// The connections offering prompts to `session_id`.
    fn session_connections(&self, session_id: SessionId) -> Vec<Arc<McpServerConnection>> {
        lock(&self.standing)
            .connections
            .iter()
            .filter(|((session, _, owner), _)| {
                *session == session_id && !matches!(owner, ConnectionOwner::Workflow { .. })
            })
            .filter_map(|(_, (_, feed))| feed.current())
            .filter(|connection| {
                connection
                    .scope
                    .route
                    .as_ref()
                    .is_none_or(|route| route.is_current())
            })
            .collect()
    }

    // Once the session closes, nothing would close a newly made feed.
    fn standing_entry<'a>(
        &self,
        standing: &'a mut StandingState,
        key: StandingKey,
    ) -> Option<&'a (McpStandingConnection, McpStandingConnectionFeed)> {
        if self.stopping.is_cancelled() || standing.closed_sessions.contains(&key.0) {
            return None;
        }
        Some(
            standing
                .connections
                .entry(key)
                .or_insert_with(|| McpStandingConnection::new(self.stopping.clone())),
        )
    }
}

#[cfg(any(test, feature = "test-support"))]
impl McpStandingConnectionProbe {
    /// Counts as work on the connection until the token drops, so its close waits for it.
    pub fn hold(&self) -> TaskTrackerToken {
        self.0.track()
    }

    /// Resolves once the connection's session closed or the client stopped.
    pub async fn closed(&self) {
        self.0.closed().await;
    }

    /// Whether the client is stopping.
    pub fn is_stopping(&self) -> bool {
        self.0.is_stopping()
    }
}

// Closes each feed at once, then each live connection the feeds took down, and waits for them all.
async fn close_feeds(feeds: Vec<McpStandingConnectionFeed>) {
    let connections = futures::future::join_all(feeds.iter().map(McpStandingConnectionFeed::close))
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    futures::future::join_all(connections.iter().map(|connection| connection.close())).await;
}

#[cfg(test)]
mod tests {
    use super::McpClient;
    use crate::client::connection::{McpConnectionStart, McpServerConnection};
    use crate::client::stdio::StdioProcess;
    use crate::client::test_server::{
        Reply, TEST_TOOL_TIMEOUT, method_not_found, start_test_server, test_client,
        v1_initialize_result,
    };
    use serde_json::json;
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::text::FreeFormText;

    // A new session and the server name `tracker`.
    fn session_and_name() -> (SessionId, McpServerName) {
        (
            SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id"),
            FreeFormText::new("tracker".to_owned()).expect("a short server name"),
        )
    }

    // A stdio connection of `client` to a server of no tools, in `session_id` to `name`, holding
    // `process` for its life.
    async fn open(
        client: &McpClient,
        session_id: SessionId,
        name: &McpServerName,
        process: Option<StdioProcess>,
    ) -> McpServerConnection {
        let (opened, _server) = start_test_server(
            client.connection_scope(session_id, name.clone()),
            Box::new(|method, _params| match method {
                "initialize" => Reply::Answer(json!({ "result": v1_initialize_result() })),
                "tools/list" => Reply::Answer(json!({ "result": { "tools": [] } })),
                _ => method_not_found(),
            }),
            McpConnectionStart::stdio(None, TEST_TOOL_TIMEOUT, process),
        )
        .await;
        opened.expect("the test server completes its start")
    }

    // Mutation: in `add_connection`, publish into a pair made after the session's close or the
    // client's stop, leaving the connection open with nothing to close it.
    #[tokio::test(start_paused = true)]
    async fn a_connection_added_after_its_sessions_close_or_the_stop_is_closed_at_once() {
        let (client, _card) = test_client();
        let (session_id, name) = session_and_name();
        client.close_session(session_id).await;

        let after_close = client
            .add_connection(open(&client, session_id, &name, None).await)
            .await;
        let (other_session, _) = session_and_name();
        let opened = open(&client, other_session, &name, None).await;
        client.stop().await;
        let after_stop = client.add_connection(opened).await;

        assert!(
            after_close.service.is_closed(),
            "closed after the session's"
        );
        assert!(after_stop.service.is_closed(), "closed after the stop");
        assert!(
            client.standing_connection(session_id, &name).is_closed(),
            "the closed session's standing connection reads closed"
        );
    }
}
