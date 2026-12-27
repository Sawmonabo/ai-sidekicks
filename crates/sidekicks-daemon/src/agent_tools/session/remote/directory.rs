//! Read directory pages only from computers in the live signed-in reading.
//! Keep each client's lease until the corresponding operation has finished.

use std::sync::Arc;

use futures::{StreamExt as _, stream};
use sidekicks_agent::tools::session::SessionReference;
use sidekicks_client::daemon_connection::LINK_REOPEN_WINDOW;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::session::peer::read::SessionReadArguments;
use sidekicks_contracts::session::peer::{
    ReportedSession, SessionPeerAnswer, SessionPeerList, SessionPeerListRequest, SessionPeerRead,
    SessionPeerReadRequest,
};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use tokio::time::timeout_at;

use super::{
    AgentToolError, RemoteControl, RemoteGrant, SessionToolExecutor, ToolResult, authorized,
};
use crate::orchestration::session_directory::{SessionDirectoryListing, reported::scoped_id};
use crate::remote::relay::client::{RemoteClient, State};

/// Only for this lookup. Unavailable peers are never represented by local sessions.
#[derive(Default)]
pub(crate) struct Reports {
    /// Rows in computer and owner-id order.
    pub(crate) sessions: Vec<Choice>,
    /// Keep lookup failures separate from empty results.
    pub(crate) unread: Vec<String>,
}

/// One reported identity and the exact client that served it.
pub(crate) struct Choice {
    /// The visible line carries the scoped id instead of an owner's local id.
    pub(crate) session: ReportedSession,
    owner: Arc<Owner>,
}

struct Owner {
    grant: RemoteGrant,
    machine: MachineId,
    key: [u8; 32],
    client: Arc<RemoteClient>,
}

impl SessionToolExecutor {
    /// Avoid network work when signed out, disabled, or without a live caller.
    pub(crate) async fn reports(&self, call: &CallbackToolInvocation) -> ToolResult<Reports> {
        let Some(peers) = self.actions.messages.peers.get() else {
            return Ok(Reports::default());
        };
        let (Some(account), Some(control)) = (peers.account.upgrade(), peers.control.upgrade())
        else {
            return Ok(Reports::default());
        };
        let Some(grant) = account.remote_grant().await else {
            return Ok(Reports::default());
        };
        let Some(list) = grant.active_machines() else {
            return Ok(Reports::default());
        };
        if call.terminal.is_none() && call.standing.is_none() {
            return Ok(Reports::default());
        }
        let lost = until_lost(call.standing.as_ref());
        tokio::pin!(lost);
        let targets = {
            let current = grant.peers();
            let trusted = current.borrow();
            list.machines
                .iter()
                .filter(|row| row.remote_control && row.machine_id != grant.identity.machine_id)
                .filter_map(|row| {
                    let peer = trusted.get(&PeerId::Machine {
                        machine_id: row.machine_id.clone(),
                    })?;
                    Some((
                        row.machine_id.clone(),
                        peer.channel_key(),
                        peer.name().to_owned(),
                        row.reachable,
                    ))
                })
                .collect::<Vec<_>>()
        };
        let mut lookups = stream::iter(targets)
            .map(|(machine, key, name, reachable)| {
                let grant = grant.clone();
                let control = Arc::clone(&control);
                async move {
                    let rows = if reachable {
                        Owner::list(&control, grant, machine, key, &name).await
                    } else {
                        None
                    };
                    (name, rows)
                }
            })
            .buffered(MAX_CALLS_IN_FLIGHT);
        let mut result = Reports::default();
        loop {
            let next = tokio::select! {
                biased;
                () = &mut lost => return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())),
                next = lookups.next() => next,
            };
            let Some((name, rows)) = next else { break };
            let incomplete = match rows {
                Some((sessions, incomplete)) => {
                    result.sessions.extend(sessions);
                    incomplete
                }
                None => true,
            };
            if incomplete {
                result
                    .unread
                    .push(format!("Could not list every session on {name}."));
            }
        }
        if result
            .sessions
            .chunk_by(|left, right| Arc::ptr_eq(&left.owner, &right.owner))
            .any(|group| !group[0].owner.current())
        {
            return Err(unavailable());
        }
        Ok(result)
    }
}

impl Reports {
    /// Resolve a remote match only after checking aliases and collisions locally.
    pub(crate) fn resolve(
        &self,
        listing: &SessionDirectoryListing,
        reference: &SessionReference,
    ) -> ToolResult<Option<&Choice>> {
        listing
            .reported(
                reference,
                &self.sessions,
                |choice| (&choice.session.line, choice.session.named),
                self.unread.is_empty(),
            )
            .map_err(AgentToolError::Refused)
    }
}

fn unavailable() -> AgentToolError {
    AgentToolError::Refused("This computer is unavailable. List sessions again.".into())
}

async fn until_lost(standing: Option<&CallbackToolStanding>) {
    match standing {
        Some(current) => current.until_lost().await,
        None => std::future::pending().await,
    }
}

impl Owner {
    fn current(&self) -> bool {
        authorized(&self.grant, &self.machine, self.key)
    }

    async fn list(
        control: &RemoteControl,
        grant: RemoteGrant,
        machine: MachineId,
        key: [u8; 32],
        name: &str,
    ) -> Option<(Vec<Choice>, bool)> {
        let cancel = grant.stop.child_token();
        let _guard = cancel.clone().drop_guard();
        let client = control
            .machine_client(&grant, &machine, &cancel)
            .await
            .ok()?;
        let mut status = client.status.clone();
        let start = match &status.borrow().state {
            State::Connecting(at) => Some(*at),
            State::Connected(_) => None,
            State::Refused(_) => return None,
        };
        if let Some(at) = start {
            let _ready = timeout_at(
                at + LINK_REOPEN_WINDOW,
                status.wait_for(|value| !matches!(value.state, State::Connecting(_))),
            )
            .await
            .ok()?
            .ok()?;
        }
        if !matches!(status.borrow().state, State::Connected(_)) {
            return None;
        }
        let owner = Arc::new(Self {
            grant,
            machine,
            key,
            client,
        });
        let mut rows = Vec::new();
        let mut incomplete = false;
        let mut after = None;
        loop {
            if !owner.current() {
                return None;
            }
            let page = owner
                .client
                .rpc
                .call_current::<SessionPeerList>(&SessionPeerListRequest { after }, &cancel)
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
                let reference = scoped_id(&owner.machine, owner.key, id).to_string();
                if !session.named && session.line.name == session.line.id {
                    session.line.name.clone_from(&reference);
                }
                session.line.id = reference;
                session.line.computer = name.to_owned();
                session.line.is_calling_session = false;
                rows.push(Choice {
                    session,
                    owner: Arc::clone(&owner),
                });
            }
            if !page.more {
                return Some((rows, incomplete));
            }
        }
    }
}

impl Choice {
    /// Pin both the verified computer and the directory entry across the read.
    pub(crate) async fn read(
        &self,
        mut arguments: SessionReadArguments,
        standing: Option<&CallbackToolStanding>,
    ) -> ToolResult {
        if !self.owner.current() {
            return Err(unavailable());
        }
        let target = self.session.target;
        arguments.session =
            SessionReference::new(target.session_id.to_string()).map_err(AgentToolError::failed)?;
        let cancel = self.owner.grant.stop.child_token();
        let _guard = cancel.clone().drop_guard();
        let read = self.owner.client.rpc.call_current::<SessionPeerRead>(
            &SessionPeerReadRequest { target, arguments },
            &cancel,
        );
        let result = tokio::select! {
            biased;
            () = until_lost(standing) =>
                return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())),
            result = read => result.map_err(|_|unavailable())?,
        };
        if !self.owner.current() {
            return Err(unavailable());
        }
        match result {
            SessionPeerAnswer::Answer { words } => Ok(words),
            SessionPeerAnswer::Refused { words } => Err(AgentToolError::Refused(words)),
        }
    }
}
