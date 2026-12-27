//! A session's connection to one tool server across its Reconnects: the live connection, which
//! the client publishes each time it opens one, so an answer given after a Reconnect reaches the
//! new connection; the marks that say the session closed or the client is stopping; and the work
//! that uses it, which the session's close waits for.

use std::sync::{Arc, Weak};

use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::session::id::SessionId;
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::client::McpClient;
use crate::client::connection::McpServerConnection;
use crate::client::tasks::{McpServerEndpoint, McpTaskGeneration};

/// A session's connection to one tool server, which reads the live connection at each use. Every
/// clone reads the same publications and marks.
#[derive(Clone)]
pub(crate) struct McpStandingConnection {
    // Only a restart must match the registered caller across parallel slots.
    recovery: Option<Arc<RecoveryTarget>>,
    live: watch::Receiver<Option<Arc<McpServerConnection>>>,
    /// Set when the session's connections close.
    closed: CancellationToken,
    /// The client's one mark, set when the daemon stops.
    stopping: CancellationToken,
    /// The feed's tracker, which the session's close waits on.
    tracker: TaskTracker,
}

struct RecoveryTarget {
    client: Weak<McpClient>,
    session: SessionId,
    server: McpServerName,
}

/// Where the client publishes a standing connection's live connection, and closes it.
pub(crate) struct McpStandingConnectionFeed {
    live: watch::Sender<Option<Arc<McpServerConnection>>>,
    closed: CancellationToken,
    /// The work that uses the standing connection, which its close waits for.
    tracker: TaskTracker,
}

/// Why a standing connection has no live connection of the endpoint asked for.
#[derive(Debug, thiserror::Error)]
pub(crate) enum McpConnectionAbsence {
    /// No connection is published.
    #[error("the tool server is not connected in this session")]
    NotConfigured,
    /// The task's endpoint or protocol has no unique match.
    #[error("the original tool server connection and task protocol could not be matched")]
    Reconfigured,
}

/// How a wait for the connection that replaces another ends.
pub(crate) enum McpReplacement {
    /// A new live connection of the endpoint asked for.
    Replaced(Arc<McpServerConnection>),
    /// The session's connections closed.
    SessionClosed,
    /// The client is stopping, or is gone.
    ClientStopping,
}

impl McpClient {
    /// The session feed supplies the stop, close and publication signals. Registration
    /// order on restart says nothing about which caller owns the task.
    pub(in crate::client) fn recovery_connection(
        self: &Arc<Self>,
        session: SessionId,
        server: &McpServerName,
    ) -> McpStandingConnection {
        let mut standing = self.standing_connection(session, server);
        standing.recovery = Some(Arc::new(RecoveryTarget {
            client: Arc::downgrade(self),
            session,
            server: server.clone(),
        }));
        standing
    }
}

impl RecoveryTarget {
    fn resolve(
        &self,
        endpoint: &McpServerEndpoint,
        generation: McpTaskGeneration,
    ) -> Result<Arc<McpServerConnection>, McpConnectionAbsence> {
        let client = self
            .client
            .upgrade()
            .ok_or(McpConnectionAbsence::NotConfigured)?;
        let mut missing = McpConnectionAbsence::NotConfigured;
        let mut found = None;
        for candidate in client.session_connections(self.session) {
            if candidate.scope.server_name != self.server
                || candidate.service.is_closed()
                || candidate.registration().is_err()
            {
                continue;
            }
            if !candidate.matches_task_server(endpoint, generation) {
                missing = McpConnectionAbsence::Reconfigured;
                continue;
            }
            if found.replace(candidate).is_some() {
                return Err(McpConnectionAbsence::Reconfigured);
            }
        }
        found.ok_or(missing)
    }
}

impl McpServerConnection {
    fn matches_task_server(
        &self,
        endpoint: &McpServerEndpoint,
        generation: McpTaskGeneration,
    ) -> bool {
        self.endpoint.as_ref() == Some(endpoint) && self.task_generation == Some(generation)
    }
}

impl McpStandingConnection {
    /// A standing connection with no live connection yet, reading the client's `stopping` mark,
    /// and the feed that publishes one.
    pub(crate) fn new(stopping: CancellationToken) -> (Self, McpStandingConnectionFeed) {
        let (sender, receiver) = watch::channel(None);
        let closed = CancellationToken::new();
        let tracker = TaskTracker::new();
        (
            Self {
                recovery: None,
                live: receiver,
                closed: closed.clone(),
                stopping,
                tracker: tracker.clone(),
            },
            McpStandingConnectionFeed {
                live: sender,
                closed,
                tracker,
            },
        )
    }

    /// A standing connection already closed, with no live connection and no feed, reading the
    /// client's `stopping` mark: what a session closed, or a stopping client, hands out.
    pub(crate) fn already_closed(stopping: CancellationToken) -> Self {
        let (standing, feed) = Self::new(stopping);
        feed.closed.cancel();
        feed.tracker.close();
        standing
    }

    /// Counts the caller's work as using the standing connection until the token drops, so the
    /// session's close waits for it before closing the live connection. Take it before reading
    /// the closed mark: a close that marks after the read waits for the token.
    pub(crate) fn track(&self) -> TaskTrackerToken {
        self.tracker.token()
    }

    /// Whether the session's connections closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    /// Resolves once the session's connections close.
    pub(crate) fn closed(&self) -> WaitForCancellationFuture<'_> {
        self.closed.cancelled()
    }

    /// Whether the client is stopping.
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.is_cancelled()
    }

    /// The live connection, whatever its endpoint, if one is published.
    pub(crate) fn current(&self) -> Option<Arc<McpServerConnection>> {
        self.live.borrow().clone()
    }

    /// Resolve the original endpoint and protocol. Fails if missing, changed or ambiguous.
    pub(crate) fn live(
        &self,
        endpoint: &McpServerEndpoint,
        generation: McpTaskGeneration,
    ) -> Result<Arc<McpServerConnection>, McpConnectionAbsence> {
        if let Some(recovery) = &self.recovery {
            return recovery.resolve(endpoint, generation);
        }
        let live = self.live.borrow();
        let connection = live.as_ref().ok_or(McpConnectionAbsence::NotConfigured)?;
        if !connection.matches_task_server(endpoint, generation) {
            return Err(McpConnectionAbsence::Reconfigured);
        }
        Ok(Arc::clone(connection))
    }

    /// Waits for a live connection other than `after`, any when `None`, that reaches `endpoint`,
    /// telling `show_absence` why none is at the start and at each publication: no connection is
    /// published, the one published reaches another endpoint, or `None` while it is `after`. Ends
    /// early when the client stops or is dropped, then when the session closes, the stop read
    /// first; never times out.
    pub(crate) async fn replacement(
        &self,
        after: Option<&Arc<McpServerConnection>>,
        endpoint: &McpServerEndpoint,
        generation: McpTaskGeneration,
        show_absence: &impl Fn(Option<McpConnectionAbsence>),
    ) -> McpReplacement {
        let mut live = self.live.clone();
        loop {
            if self.stopping.is_cancelled() {
                return McpReplacement::ClientStopping;
            }
            if self.closed.is_cancelled() {
                return McpReplacement::SessionClosed;
            }
            // Mark this publication seen before inspecting the registry. Never take
            // the registry lock while holding a feed read guard.
            drop(live.borrow_and_update());
            let absence = match self.live(endpoint, generation) {
                Err(absence) => Some(absence),
                Ok(connection) if after.is_some_and(|after| Arc::ptr_eq(&connection, after)) => {
                    None
                }
                Ok(connection) => return McpReplacement::Replaced(connection),
            };
            show_absence(absence);
            tokio::select! {
                biased;
                () = self.stopping.cancelled() => return McpReplacement::ClientStopping,
                () = self.closed.cancelled() => return McpReplacement::SessionClosed,
                changed = live.changed() => {
                    // The feed is dropped only with its client.
                    if changed.is_err() {
                        return McpReplacement::ClientStopping;
                    }
                }
            }
        }
    }
}

impl McpStandingConnectionFeed {
    /// Publishes `connection` as the live connection, `None` for none, and returns the one it
    /// replaced, so the caller can close it.
    pub(crate) fn publish(
        &self,
        connection: Option<Arc<McpServerConnection>>,
    ) -> Option<Arc<McpServerConnection>> {
        self.live.send_replace(connection)
    }

    /// A parallel registration changed. Wake recovery without changing this slot.
    pub(in crate::client) fn registration_changed(&self) {
        self.live.send_modify(|_| {});
    }

    /// The live connection, if one is published.
    pub(crate) fn current(&self) -> Option<Arc<McpServerConnection>> {
        self.live.borrow().clone()
    }

    /// Marks the standing connection closed, waits for the work it tracks to end, then takes the
    /// live connection down, so no clone keeps it, and returns it for the caller to close.
    pub(crate) async fn close(&self) -> Option<Arc<McpServerConnection>> {
        self.closed.cancel();
        self.tracker.close();
        self.tracker.wait().await;
        self.publish(None)
    }
}
