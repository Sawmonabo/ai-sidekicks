//! Read directory pages only from computers in the live signed-in reading.
//! Keep each client's lease until the corresponding operation has finished.

use std::error::Error;
use std::sync::Arc;

use futures::{StreamExt as _, stream};
use sidekicks_agent::tools::session::SessionReference;
use sidekicks_client::daemon_connection::LINK_REOPEN_WINDOW;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::list::SessionListState;
use sidekicks_contracts::session::peer::read::SessionReadArguments;
use sidekicks_contracts::session::peer::{
    ReportedSession, SessionPeerAnswer, SessionPeerList, SessionPeerListRequest, SessionPeerRead,
    SessionPeerReadRequest, SessionPeerReply,
};
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_std::mutex_lock::lock;
use tokio::time::timeout_at;

use super::super::read::ReadError;
use super::super::transcript::SessionReply;
use super::{
    AgentToolError, Endpoint, RemoteControl, RemoteGrant, SessionToolExecutor, ToolResult,
};
use crate::orchestration::session_directory::{SessionDirectoryListing, reported::scoped_id};
use crate::remote::relay::client::{RemoteClient, State};

pub(super) type Known = std::collections::HashMap<MachineId, (Endpoint, Vec<ReportedSession>)>;

pub(in crate::agent_tools::session) struct Destination {
    pub(super) endpoint: Endpoint,
    pub(super) grant: RemoteGrant,
    pub(in crate::agent_tools::session) session: ReportedSession,
}

/// Only for this lookup. Unavailable peers are never represented by local sessions.
#[derive(Default)]
pub(crate) struct Reports {
    offline: Vec<Destination>,
    /// Rows in computer and owner-id order.
    pub(crate) sessions: Vec<Choice>,
    /// Keep lookup failures separate from empty results.
    pub(crate) unread: Vec<String>,
}

/// One reported identity and the exact client that served it.
#[derive(Clone)]
pub(crate) struct Choice {
    /// The visible line carries the scoped id instead of an owner's local id.
    pub(crate) session: ReportedSession,
    owner: Arc<Owner>,
}

/// The active session and destinations available to one invocation.
pub(super) struct Computers {
    pub(super) grant: RemoteGrant,
    pub(super) control: Arc<RemoteControl>,
    pub(super) targets: Vec<Endpoint>,
}

/// A held connection to one certified computer.
pub(super) struct Owner {
    pub(super) grant: RemoteGrant,
    pub(super) endpoint: Endpoint,
    pub(super) client: Arc<RemoteClient>,
}

impl SessionToolExecutor {
    /// Catalogs and session lists start from the same ordered, signed machine list.
    pub(super) async fn computers(&self, call: &CallbackToolInvocation) -> Option<Computers> {
        if call.terminal.is_none() && call.standing.is_none() {
            return None;
        }
        let peers = self.actions.messages.peers.get()?;
        let grant = peers.grant().await?;
        let control = peers.control.upgrade()?;
        let list = grant.active_machines()?;
        let mut targets = list
            .machines
            .iter()
            .filter_map(|row| Endpoint::of(&grant, &row.machine_id))
            .collect::<Vec<_>>();
        targets.sort_by(|a, b| a.machine.as_str().cmp(b.machine.as_str()));
        Some(Computers {
            grant,
            control,
            targets,
        })
    }

    /// Avoid network work when signed out, disabled, or without a live caller.
    pub(crate) async fn reports(&self, call: &CallbackToolInvocation) -> ToolResult<Reports> {
        let Some(Computers {
            grant,
            control,
            targets,
        }) = self.computers(call).await
        else {
            return Ok(Reports::default());
        };
        let peers = self
            .actions
            .messages
            .peers
            .get()
            .expect("a verified list has a peer service");
        let lost = until_lost(call.standing.as_ref());
        tokio::pin!(lost);
        let mut lookups = stream::iter(targets)
            .map(|computer| {
                let grant = grant.clone();
                let control = Arc::clone(&control);
                async move {
                    let rows = match Owner::open(&control, grant, &computer).await {
                        Some(owner) => owner.list().await,
                        None => None,
                    };
                    (computer, rows)
                }
            })
            .buffered(MAX_CALLS_IN_FLIGHT);
        let mut result = Reports::default();
        lock(&peers.known).retain(|_, (owner, _)| owner.current(&grant));
        loop {
            let next = tokio::select! {
                biased;
                () = &mut lost => {
                    return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into()));
                }
                next = lookups.next() => next,
            };
            let Some((endpoint, rows)) = next else {
                break;
            };
            if !endpoint.current(&grant) {
                return Err(unavailable());
            }
            let name = &endpoint.name;
            let incomplete = match rows {
                Some((sessions, incomplete)) => {
                    let addresses = sessions
                        .iter()
                        .map(|choice| {
                            let mut row = choice.session.clone();
                            row.line.last_message = None;
                            row.line.state = SessionListState::NotReachable;
                            row
                        })
                        .collect();
                    lock(&peers.known)
                        .insert(endpoint.machine.clone(), (endpoint.clone(), addresses));
                    result.sessions.extend(sessions);
                    incomplete
                }
                None => {
                    if let Some((owner, entries)) = lock(&peers.known).get(&endpoint.machine)
                        && owner.current(&grant)
                    {
                        result.offline.extend(entries.iter().map(|row| Destination {
                            endpoint: endpoint.clone(),
                            grant: grant.clone(),
                            session: row.clone(),
                        }));
                    }
                    true
                }
            };
            if incomplete {
                result
                    .unread
                    .push(format!("Could not list every session on {name}."));
            }
        }
        result.check_owners()?;
        Ok(result)
    }
}

impl Reports {
    /// Adjacent rows from one lookup share a single authenticated lease.
    pub(in crate::agent_tools::session) fn by_owner(&self) -> impl Iterator<Item = &[Choice]> {
        self.sessions.chunk_by(Choice::same_owner)
    }

    fn check_owners(&self) -> ToolResult<()> {
        if self.by_owner().all(|group| group[0].current()) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }

    // A stored id, never an old display name, can address a disconnected computer.
    pub(in crate::agent_tools::session) fn destination(
        &self,
        listing: &SessionDirectoryListing,
        reference: &SessionReference,
    ) -> ToolResult<Option<Destination>> {
        self.check_owners()?;
        // Match borrowed addresses before cloning a grant for the one chosen send.
        let offline = self
            .offline
            .iter()
            .map(|row| (&row.endpoint, &row.grant, &row.session));
        let live = self
            .sessions
            .iter()
            .map(|choice| (&choice.owner.endpoint, &choice.owner.grant, &choice.session));
        let selected = listing
            .reported(
                reference,
                offline.chain(live),
                |(_, _, session)| session,
                self.unread.is_empty(),
            )
            .map_err(AgentToolError::Refused)?;
        Ok(selected.map(|(endpoint, grant, session)| Destination {
            endpoint: endpoint.clone(),
            grant: grant.clone(),
            session: session.clone(),
        }))
    }

    /// Resolve a remote match only after checking aliases and collisions locally.
    pub(crate) fn resolve(
        &self,
        listing: &SessionDirectoryListing,
        reference: &SessionReference,
    ) -> ToolResult<Option<&Choice>> {
        listing
            .reported(
                reference,
                self.sessions.iter(),
                |choice| &choice.session,
                self.unread.is_empty(),
            )
            .map_err(AgentToolError::Refused)
    }
}

pub(in crate::agent_tools::session) fn unavailable() -> AgentToolError {
    AgentToolError::Refused("This computer is unavailable. List sessions again.".into())
}

pub(in crate::agent_tools::session) async fn until_lost(standing: Option<&CallbackToolStanding>) {
    match standing {
        Some(current) => current.until_lost().await,
        None => std::future::pending().await,
    }
}

impl Owner {
    pub(super) fn current(&self) -> bool {
        self.endpoint.current(&self.grant)
    }

    pub(super) async fn open(
        control: &RemoteControl,
        grant: RemoteGrant,
        computer: &Endpoint,
    ) -> Option<Arc<Self>> {
        if !computer.reachable || !computer.current(&grant) {
            return None;
        }
        let cancel = grant.stop.child_token();
        let _guard = cancel.clone().drop_guard();
        let client = control
            .machine_client(&grant, &computer.machine, &cancel)
            .await
            .ok()?;
        let mut status = client.status.clone();
        let start = match &status.borrow().state {
            State::Connecting(at) => Some(*at),
            State::Connected(_) => None,
            State::Refused(_) => return None,
        };
        if let Some(at) = start
            && !matches!(
                timeout_at(
                    at + LINK_REOPEN_WINDOW,
                    computer.connected_generation(&grant, &mut status, None),
                )
                .await,
                Ok(Ok(Some(_)))
            )
        {
            return None;
        }
        let owner = Arc::new(Self {
            grant,
            endpoint: computer.clone(),
            client,
        });
        owner.current().then_some(owner)
    }

    pub(super) async fn query<M: Method + 'static>(
        &self,
        params: &M::Params,
    ) -> ToolResult<M::Result> {
        if !self.current() {
            return Err(unavailable());
        }
        // The receiving host still owns any already committed effect.
        let response = self
            .client
            .rpc
            .call_current_cancel_on_drop::<M>(params, &self.grant.stop)
            .await
            .map_err(|error| {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not complete a session request on another computer"
                );
                unavailable()
            })?;
        if !self.current() {
            return Err(unavailable());
        }
        Ok(response)
    }

    async fn list(self: Arc<Self>) -> Option<(Vec<Choice>, bool)> {
        let mut rows = Vec::new();
        let mut incomplete = false;
        let mut after = None;
        loop {
            let page = self
                .query::<SessionPeerList>(&SessionPeerListRequest { after })
                .await
                .ok()?;
            incomplete |= page.incomplete;
            if page.more && page.sessions.is_empty() {
                return None;
            }
            for mut session in page.sessions {
                let id = session.target.session_id;
                if after.is_some_and(|last| id <= last) || session.line.id != id.text().as_str() {
                    return None;
                }
                after = Some(id);
                let reference =
                    scoped_id(&self.endpoint.machine, self.endpoint.key, id).to_string();
                session.line.id = reference;
                session.line.computer.clone_from(&self.endpoint.name);
                session.line.is_calling_session = false;
                rows.push(Choice {
                    session,
                    owner: Arc::clone(&self),
                });
            }
            if !page.more {
                return Some((rows, incomplete));
            }
        }
    }
}

impl Choice {
    /// The verified id used in waits and stop receipts, independent of display text.
    pub(in crate::agent_tools::session) fn session_id(&self) -> SessionId {
        self.scope(self.session.target.session_id)
    }

    /// Bind continuation to this exact computer and key without exposing either.
    pub(in crate::agent_tools::session) fn scope(&self, caller: SessionId) -> SessionId {
        scoped_id(
            &self.owner.endpoint.machine,
            self.owner.endpoint.key,
            caller,
        )
    }
    /// A single operation on multiple rows needs the very same authenticated lease.
    pub(in crate::agent_tools::session) fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
    }

    pub(super) fn owner(&self) -> &Arc<Owner> {
        &self.owner
    }

    /// The machine and its key must remain current through a call.
    pub(crate) fn current(&self) -> bool {
        self.owner.current()
    }
    /// Pin both the verified computer and the directory entry across the read.
    pub(in crate::agent_tools::session) async fn read(
        &self,
        mut arguments: SessionReadArguments,
        standing: Option<&CallbackToolStanding>,
    ) -> Result<SessionReply, ReadError> {
        let target = self.session.target;
        arguments.session =
            SessionReference::new(target.session_id.to_string()).map_err(AgentToolError::failed)?;
        let request = SessionPeerReadRequest { target, arguments };
        self.reply::<SessionPeerRead>(&request, standing).await
    }

    /// The selected owner supplies the visible outcome alongside its protocol reply.
    pub(super) async fn reply<M: Method<Result = SessionPeerReply> + 'static>(
        &self,
        request: &M::Params,
        standing: Option<&CallbackToolStanding>,
    ) -> Result<SessionReply, ReadError> {
        match self.query::<M>(request, standing).await? {
            SessionPeerReply::Answer { words, display } => Ok(SessionReply { words, display }),
            SessionPeerReply::Refused { words } => Err(AgentToolError::Refused(words).into()),
            SessionPeerReply::PositionRefused { words } => Err(ReadError::Position(words)),
        }
    }

    /// Use the current owner and caller standing for one answer.
    pub(super) async fn answer<M: Method<Result = SessionPeerAnswer> + 'static>(
        &self,
        request: &M::Params,
        standing: Option<&CallbackToolStanding>,
    ) -> ToolResult {
        match self.query::<M>(request, standing).await? {
            SessionPeerAnswer::Answer { words } => Ok(words),
            SessionPeerAnswer::Refused { words } => Err(AgentToolError::Refused(words)),
        }
    }

    async fn query<M: Method + 'static>(
        &self,
        request: &M::Params,
        standing: Option<&CallbackToolStanding>,
    ) -> ToolResult<M::Result> {
        tokio::select! {
            biased;
            () = until_lost(standing) =>
                Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())),
            result = self.owner.query::<M>(request) => result,
        }
    }
}
