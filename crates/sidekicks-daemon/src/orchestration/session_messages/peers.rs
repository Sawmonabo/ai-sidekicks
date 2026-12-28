//! A private receipt binds one tool send to both certified computers and to
//! the conversation selected before any files or messages leave the sender.

use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::messaging::{
    SessionMessageState as State, SessionMessageUpdatedPayload, SessionWaitEnd,
};
use sidekicks_contracts::session::peer::send::{PeerReceipt, PeerRoute};
use sidekicks_contracts::session::peer::stop::SessionPeerStopRequest;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_session::messaging::paused_queue::{MessageSource, is_open_send};
use sidekicks_session::messaging::peers::{self, Binding, Delivery};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use tokio::sync::watch;

use super::SessionMessageService;
use super::send::SessionSendError;
use super::states::{SendContext, StopOrigins};
use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::orchestration::session_directory::reported::scoped_id;
use crate::remote::lifecycle::machine_denied;
use crate::remote::relay::client::{ConnectionStatus, State as Connection};

pub(crate) mod files;
mod follow;
mod outbound;
mod receipts;
mod receive;
mod terminal;
pub(crate) use outbound::Submission;

/// Inspect the original checkout only when the current writer can receive the prompt.
pub(super) enum Admission {
    Queued,
    Handoff,
}

/// Signed names can change without changing the authorized conversation.
#[derive(Clone)]
pub(crate) struct Endpoint {
    /// The other computer's enrolled machine id.
    pub(crate) machine: MachineId,
    /// The channel key attributed to that machine in the signed peer list.
    pub(crate) key: [u8; 32],
    /// Own channel key from the very same verified reading, for scoped directory ids.
    pub(crate) local_key: [u8; 32],
    /// Binds a durable receipt to the original local identity and both channel keys.
    pub(crate) pin: String,
    /// The peer's display name at this reading.
    pub(crate) name: String,
    /// Whether the current machine list reports the peer as reachable.
    pub(crate) reachable: bool,
}

impl Endpoint {
    /// Accept a session tool or transfer call only from the enrolled machine
    /// whose key authenticated this channel under the current sign-in.
    pub(crate) async fn authenticate(
        account: &HostedSignIn,
        context: &HandlerContext,
    ) -> Result<(RemoteGrant, Self), HandlerError> {
        let Some((PeerId::Machine { machine_id }, key)) = context.origin.remote_peer() else {
            return Err(machine_denied());
        };
        let grant = account.remote_grant().await.ok_or_else(machine_denied)?;
        if context.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let endpoint = Self::verified(&grant, &machine_id, key).ok_or_else(machine_denied)?;
        Ok((grant, endpoint))
    }

    /// A parked listener or a missing local permission cannot release a queued send.
    pub(crate) fn of(grant: &RemoteGrant, machine: &MachineId) -> Option<Self> {
        if *machine == grant.identity.machine_id {
            return None;
        }
        let list = grant.active_machines()?;
        let row = list
            .machines
            .iter()
            .find(|row| row.machine_id == *machine && row.remote_control)?;
        let current = grant.peers();
        let peers = current.borrow();
        let local = peers.get(&PeerId::Machine {
            machine_id: grant.identity.machine_id.clone(),
        })?;
        let peer = peers.get(&PeerId::Machine {
            machine_id: machine.clone(),
        })?;
        let key = peer.channel_key();
        let local_key = local.channel_key();
        let pin = digest(&(&grant.identity, local_key, machine, key)).ok()?;
        Some(Self {
            machine: machine.clone(),
            key,
            local_key,
            pin,
            name: peer.name().to_owned(),
            reachable: row.reachable,
        })
    }

    /// Match the key authenticated on this connection, even across a new reading.
    fn verified(grant: &RemoteGrant, machine: &MachineId, key: [u8; 32]) -> Option<Self> {
        Self::of(grant, machine).filter(|endpoint| endpoint.key == key)
    }

    /// Wait for a usable connection, skipping the generation that just failed.
    /// A refusal ends this selection. A closed watch releases the client so a
    /// durable observer can resume when the registration is available again.
    pub(crate) async fn connected_generation(
        &self,
        grant: &RemoteGrant,
        status: &mut watch::Receiver<ConnectionStatus>,
        failed: Option<u64>,
    ) -> Result<Option<u64>, watch::error::RecvError> {
        let reading = status
            .wait_for(|reading| match &reading.state {
                Connection::Connecting(_) => false,
                Connection::Connected(_) => Some(reading.generation) != failed,
                Connection::Refused(_) => true,
            })
            .await?;
        Ok(
            (matches!(reading.state, Connection::Connected(_)) && self.current(grant))
                .then_some(reading.generation),
        )
    }

    fn matches(&self, binding: &Binding) -> bool {
        self.machine == binding.machine && self.pin == binding.pin
    }

    /// Refresh the signed name and reachability without changing either principal.
    pub(crate) fn refreshed(&self, grant: &RemoteGrant) -> Option<Self> {
        Self::verified(grant, &self.machine, self.key).filter(|now| now.pin == self.pin)
    }

    /// Whether the grant still authorizes this endpoint with the same pin.
    pub(crate) fn current(&self, grant: &RemoteGrant) -> bool {
        self.refreshed(grant).is_some()
    }
}

/// Bind both local and peer delivery to the original tool and its caller.
/// Terminal replay has a persistent provider identity and no hosted run.
pub(crate) fn submission_digest(
    tool: &str,
    session: sidekicks_contracts::session::id::SessionId,
    run: Option<sidekicks_contracts::run::id::RunId>,
    provider: Option<&sidekicks_contracts::provider::id::ProviderId>,
    request: &impl serde::Serialize,
) -> Result<String, SessionSendError> {
    digest(&(tool, session, run, provider, request))
}

/// A retry can only reuse the original request.
pub(crate) fn digest(value: &impl serde::Serialize) -> Result<String, SessionSendError> {
    let value = serde_json::to_value(value).map_err(encode)?;
    sidekicks_contracts::canonical_json::digest_canonical_json(&value)
        .map(|hash| hash.as_str().to_owned())
        .map_err(|error| SessionSendError::Internal(Box::new(error)))
}

fn encode(error: serde_json::Error) -> SessionSendError {
    SessionSendError::Internal(Box::new(error))
}

pub(super) fn progress(
    send: &SessionMessageUpdatedPayload,
) -> Result<WriteStatement, SessionSendError> {
    peers::progress(&send.message_id, !is_open_send(send), None, None).map_err(encode)
}

fn failed(reason: impl Into<String>) -> PeerReceipt {
    PeerReceipt::Recorded {
        state: State::NotDelivered,
        finished: true,
        turn: None,
        reason: Some(reason.into()),
        end: None,
    }
}

impl SessionMessageService {
    pub(super) fn receipt_changed(&self) {
        if let Some(peers) = self.peers.get() {
            peers.changes.send_replace(());
        }
    }

    pub(super) async fn delivery(
        &self,
        id: QueueItemId,
    ) -> Result<Option<Delivery>, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                peers::find(reader, id).map_err(SessionSendError::from)
            })
            .await
    }

    async fn write_private(&self, writes: Vec<WriteStatement>) -> Result<(), SessionSendError> {
        self.writer
            .write(writes)
            .await
            .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
        self.receipt_changed();
        Ok(())
    }

    /// Do not confirm an unrelated send, even if its id was guessed.
    pub(crate) async fn lookup_peer(
        &self,
        endpoint: &Endpoint,
        route: PeerRoute,
        body: Option<&str>,
    ) -> Result<PeerReceipt, SessionSendError> {
        // Receipt reads sit behind any admission already holding this target.
        // A send checks the prior row again under its own gate.
        let hold = if body.is_none() {
            Some(self.deliveries.acquire(route.target.session_id).await)
        } else {
            None
        };
        let Some(record) = self.delivery(route.message_id).await? else {
            return Ok(PeerReceipt::Missing);
        };
        let binding = &record.binding;
        if binding.outgoing
            || !endpoint.matches(binding)
            || binding.route != route
            || body.is_some_and(|hash| binding.digest != hash)
        {
            return Err(SessionSendError::Denied);
        }
        drop(hold);
        self.owner_receipt(&record).await
    }

    /// The request cannot introduce a new sender, turn or authority. A session
    /// created without a provider conversation can acquire one on its first turn.
    pub(crate) async fn peer_stop_origins(
        &self,
        endpoint: &Endpoint,
        request: &SessionPeerStopRequest,
    ) -> Result<StopOrigins, SessionSendError> {
        let source = scoped_id(&endpoint.machine, endpoint.key, request.source);
        if let Some(turn) = request.turn {
            let row = self
                .delivery(turn.message_id)
                .await?
                .ok_or(SessionSendError::Denied)?;
            let binding = &row.binding;
            if row.finished
                || binding.outgoing
                || binding.terminal
                || !endpoint.matches(binding)
                || binding.route.source != request.source
                || binding.peer != source
                || row.local != request.target.session_id
                || binding.route.target.session_id != request.target.session_id
                || (binding.route.target.conversation.is_some()
                    && binding.route.target.conversation != request.target.conversation)
            {
                return Err(SessionSendError::Denied);
            }
        }
        Ok(StopOrigins::from_peer(
            source,
            request.target.session_id,
            request.turn,
        ))
    }

    /// No reading during startup is different from a reading that revoked a grant.
    pub(super) async fn remote_admission(
        &self,
        context: &SendContext,
        id: QueueItemId,
        phase: Admission,
    ) -> Result<Option<bool>, SessionSendError> {
        let Some(peers) = self.peers.get() else {
            return Ok(None);
        };
        let Some(grant) = peers.grant().await else {
            return Ok(None);
        };
        let Some(row) = self.delivery(id).await? else {
            return Ok(Some(false));
        };
        if grant.active_machines().is_none() {
            return Ok(None);
        }
        let binding = &row.binding;
        let Some(endpoint) = Endpoint::of(&grant, &binding.machine) else {
            return Ok(Some(false));
        };
        if !endpoint.matches(binding)
            || binding.outgoing
            || row.local != context.target_session_id
            || row.finished
            || context.source
                != MessageSource::Remote(scoped_id(
                    &endpoint.machine,
                    endpoint.key,
                    binding.route.source,
                ))
        {
            return Ok(Some(false));
        }
        if matches!(phase, Admission::Handoff)
            && let Some(opening) = &binding.opening
        {
            peers.check_opening(row.local, opening).await?;
            return Ok(Some(endpoint.current(&grant)));
        }
        Ok(Some(true))
    }

    pub(super) async fn check_remote_handoff(
        &self,
        context: &SendContext,
        id: QueueItemId,
    ) -> Result<(), SessionSendError> {
        if self
            .remote_admission(context, id, Admission::Handoff)
            .await?
            != Some(true)
        {
            return Err(SessionSendError::Denied);
        }
        Ok(())
    }
}

/// A terminal's native tool id remains stable while the bridge's run id changes.
pub(crate) fn terminal_message_id(
    provider: &sidekicks_contracts::provider::id::ProviderId,
    session: sidekicks_contracts::session::id::SessionId,
    call: &sidekicks_contracts::provider::tool_call::ToolCallId,
) -> QueueItemId {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sidekicks.terminal.session.send\0");
    hash.update(provider.as_str().as_bytes());
    hash.update(uuid::Uuid::from(session).as_bytes());
    hash.update(call.as_str().as_bytes());
    let mut bytes = [0; 16];
    hash.finalize_xof().fill(&mut bytes);
    QueueItemId::try_from(uuid::Builder::from_custom_bytes(bytes).into_uuid())
        .expect("a custom UUID identifies a terminal send")
}
