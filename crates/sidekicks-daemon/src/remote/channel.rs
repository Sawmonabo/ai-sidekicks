//! The Noise session of one ordered carrier. Its owner sends every reply before taking another
//! write, arms the deadline even on an idle relay and drops the channel on disconnection.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use sidekicks_contracts::channel::{
    CHANNEL_MESSAGE_BYTES, CHANNEL_REKEY_SECONDS, ChannelAnswer, ChannelKind, ChannelOffer, PeerId,
};
use sidekicks_contracts::jsonrpc::framing::FramingError;
use sidekicks_contracts::jsonrpc::framing::frame::Frame;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::relay::forwarding::SILENCE_SECONDS;
use sidekicks_contracts::trust::chain::VerifiedChain;
use sidekicks_contracts::trust_statement::{ChannelPublicKey, TrustName};
use sidekicks_contracts::wire::attachment::{ReceivedError, parse_received};
use sidekicks_store::machine::identity_key::{IdentityKeyError, MachineIdentity};
use tokio::time::Instant;

use self::handshake::{Binding, Pending};
use self::transport::Transport;

mod handshake;
mod resolver;
mod transport;

// Allow one reachability window for the initial handshake or an in-flight renewal.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(SILENCE_SECONDS);

/// A peer and the public channel key its current link certifies.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    id: PeerId,
    key: [u8; 32],
    name: TrustName,
}

/// What the connection can send on either established carrier.
pub(crate) enum ChannelFrame {
    /// One complete frame of the shared lane codec.
    Lane(Frame),
    /// This direction's cut-over boundary.
    CutOver,
}

/// Exactly one outcome per whole incoming carrier message.
#[must_use]
pub(crate) enum Received {
    /// Send the profile choice or the first KK message.
    Send(Bytes),
    /// The initial or replacement keys are active. Queue the reply first, if any.
    Ready {
        /// The machine's last KK message, already framed under the preceding state.
        reply: Option<Bytes>,
    },
    /// Deliver once, in carrier order.
    Message(ChannelFrame),
}

/// One connection leg, including its ordering, negotiation and key lifetime.
pub(crate) struct Channel {
    phase: Option<Phase>,
    deadline: Instant,
}

enum Phase {
    Listening {
        local: Arc<MachineIdentity>,
        peer: Peer,
    },
    Offered {
        local: Arc<MachineIdentity>,
        peer: Peer,
        offer: Bytes,
    },
    Handshake {
        binding: Binding,
        pending: Option<Pending>,
    },
    Open(Transport),
}

/// Every error closes the affected carrier. Only the wire refusal travels to the other end.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ChannelError {
    /// The selected destination is a client device instead of a machine.
    #[error("the target is not a trusted machine")]
    InvalidTarget,
    /// No compatible first frame.
    #[error("no common channel version and profile")]
    Incompatible,
    /// The offered contract was malformed.
    #[error("invalid channel opening")]
    Opening(#[source] Box<ReceivedError>),
    /// The local first frame could not be serialized.
    #[error("could not encode the channel opening")]
    Encode(#[from] serde_json::Error),
    /// The pinned machine key could not be used.
    #[error(transparent)]
    Identity(#[from] IdentityKeyError),
    /// Noise rejected a handshake or a transport operation.
    #[error("channel authentication failed")]
    Noise(#[from] snow::Error),
    /// A lane frame was invalid.
    #[error(transparent)]
    Framing(#[from] FramingError),
    /// A message was malformed or sent outside its permitted phase.
    #[error("unexpected channel message")]
    InvalidFrame,
    /// A peer missed the deadline for fresh keys.
    #[error("channel handshake timed out")]
    Expired,
}

impl Peer {
    /// Index only current links. Revoked rows and historical pins grant no channel.
    pub(crate) fn trusted(chain: &VerifiedChain<'_>) -> HashMap<PeerId, Self> {
        let clients = chain.devices.iter().map(|row| {
            let id = PeerId::Device {
                device_id: row.device_id.clone(),
            };
            (id, row.channel_key, row.name)
        });
        let machines = chain.machines.iter().map(|row| {
            let id = PeerId::Machine {
                machine_id: row.machine_id.clone(),
            };
            (id, row.channel_key, row.name)
        });
        clients
            .chain(machines)
            .map(|(id, key, name)| {
                let ChannelPublicKey::X25519 { public_key } = key;
                (
                    id.clone(),
                    Self {
                        id,
                        key: *public_key.as_bytes(),
                        name: name.clone(),
                    },
                )
            })
            .collect()
    }

    /// The same typed target the trust lookup used.
    pub(crate) fn id(&self) -> &PeerId {
        &self.id
    }

    /// The certified key to retain when authorizing calls for this connection.
    pub(crate) fn channel_key(&self) -> [u8; 32] {
        self.key
    }

    /// Current name in the signed chain.
    pub(crate) fn name(&self) -> &str {
        self.name.as_str()
    }

    /// A signed rename leaves the channel valid. Removal and key replacement do not.
    pub(super) fn authorized(&self, current: &HashMap<PeerId, Self>) -> bool {
        current
            .get(&self.id)
            .is_some_and(|peer| peer.key == self.key)
    }
}

impl Channel {
    /// Start as the connecting desktop. Only a pinned machine can be the destination.
    pub(crate) fn offer(
        local: Arc<MachineIdentity>,
        peer: Peer,
    ) -> Result<(Self, Bytes), ChannelError> {
        if !matches!(peer.id, PeerId::Machine { .. }) {
            return Err(ChannelError::InvalidTarget);
        }
        let offer = Bytes::from(serde_json::to_vec(&ChannelOffer::supported())?);
        let phase = Phase::Offered {
            local,
            peer,
            offer: offer.clone(),
        };
        Ok((Self::new(phase), offer))
    }

    /// Wait for the first frame from the peer identified by this carrier.
    pub(crate) fn listen(local: Arc<MachineIdentity>, peer: Peer) -> Self {
        Self::new(Phase::Listening { local, peer })
    }

    fn new(phase: Phase) -> Self {
        Self {
            phase: Some(phase),
            deadline: Instant::now() + HANDSHAKE_WAIT,
        }
    }

    /// The proven sender, absent until KK completes and after any failure.
    pub(crate) fn authenticated(&self) -> Option<&Peer> {
        match self.phase.as_ref()? {
            Phase::Open(transport) => Some(&transport.binding.peer),
            Phase::Listening { .. } | Phase::Offered { .. } | Phase::Handshake { .. } => None,
        }
    }

    /// Whether to poll the outgoing lanes. A device awaiting a rekey reply still drains reads.
    pub(crate) fn writable(&self) -> bool {
        matches!(&self.phase, Some(Phase::Open(active)) if active.writable())
            && Instant::now() < self.deadline
    }

    /// When to run the next handshake or expire a missing response.
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Start the scheduled rekey, or close on a missed handshake. Ignore a superseded timer.
    pub(crate) async fn on_deadline(&mut self) -> Result<Option<Bytes>, ChannelError> {
        if Instant::now() < self.deadline {
            return Ok(None);
        }
        let Phase::Open(mut active) = self.take_live()? else {
            return Err(ChannelError::Expired);
        };
        let request = active.renew().await?;
        self.deadline += HANDSHAKE_WAIT;
        self.phase = Some(Phase::Open(active));
        Ok(Some(request))
    }

    /// Consume a whole ordered message or discard all channel state. Canceling an opening or
    /// renewal also leaves no state that could retry with the same keys.
    pub(crate) async fn receive(&mut self, message: &[u8]) -> Result<Received, ChannelError> {
        let phase = self.take_live()?;
        check_length(message)?;
        let (next, event) = match phase {
            Phase::Listening { local, peer } => {
                let request: ChannelOffer =
                    parse_received(message, vec![]).map_err(opening_error)?;
                let answer = request.answer().ok_or(ChannelError::Incompatible)?;
                let bytes = Bytes::from(serde_json::to_vec(&answer)?);
                let binding = Binding::new(local, peer, answer.profile, message, &bytes);
                self.deadline = Instant::now() + HANDSHAKE_WAIT;
                (
                    Phase::Handshake {
                        binding,
                        pending: None,
                    },
                    Received::Send(bytes),
                )
            }
            Phase::Offered { local, peer, offer } => {
                // This desktop offered exactly the profiles ChannelAnswer can name.
                let answer: ChannelAnswer =
                    parse_received(message, vec![]).map_err(opening_error)?;
                let binding = Binding::new(local, peer, answer.profile, &offer, message);
                let (pending, first) = binding.begin(ChannelKind::Handshake).await?;
                (
                    Phase::Handshake {
                        binding,
                        pending: Some(pending),
                    },
                    Received::Send(first),
                )
            }
            Phase::Handshake { binding, pending } => {
                let (keys, reply) = binding
                    .complete(pending, ChannelKind::Handshake, message)
                    .await?;
                (
                    Phase::Open(Transport::new(binding, keys)),
                    Received::Ready { reply },
                )
            }
            Phase::Open(mut active) => {
                let event = active.receive(message).await?;
                (Phase::Open(active), event)
            }
        };
        if let (Phase::Open(active), Received::Ready { .. }) = (&next, &event) {
            self.deadline = Instant::now() + Duration::from_secs(CHANNEL_REKEY_SECONDS);
            if !active.initiates() {
                self.deadline += HANDSHAKE_WAIT;
            }
        }
        self.phase = Some(next);
        Ok(event)
    }

    /// Seal the next frame, closing on wrong phase, encoding failure or nonce exhaustion.
    pub(crate) fn send(&mut self, frame: ChannelFrame) -> Result<Bytes, ChannelError> {
        let Phase::Open(mut active) = self.take_live()? else {
            return Err(ChannelError::InvalidFrame);
        };
        let bytes = active.send(frame)?;
        self.phase = Some(Phase::Open(active));
        Ok(bytes)
    }

    fn take_live(&mut self) -> Result<Phase, ChannelError> {
        let phase = self.phase.take().ok_or(ChannelError::InvalidFrame)?;
        let expires = match &phase {
            Phase::Open(active) if active.initiates() && active.writable() => {
                self.deadline + HANDSHAKE_WAIT
            }
            Phase::Listening { .. }
            | Phase::Offered { .. }
            | Phase::Handshake { .. }
            | Phase::Open(_) => self.deadline,
        };
        if Instant::now() >= expires {
            return Err(ChannelError::Expired);
        }
        Ok(phase)
    }
}

impl ChannelError {
    /// The public close reason, without parser errors, key-store state or Noise internals.
    pub(crate) fn refusal(&self) -> Option<RefusalCode> {
        match self {
            Self::Incompatible => Some(RefusalCode::ChannelNoCommonProfile),
            Self::Noise(snow::Error::Decrypt) => Some(RefusalCode::ChannelDecryptionFailed),
            Self::InvalidTarget
            | Self::Opening(_)
            | Self::Encode(_)
            | Self::Identity(_)
            | Self::Noise(_)
            | Self::Framing(_)
            | Self::InvalidFrame
            | Self::Expired => None,
        }
    }
}

fn check_length(message: &[u8]) -> Result<(), ChannelError> {
    if message.is_empty() || message.len() > CHANNEL_MESSAGE_BYTES {
        return Err(ChannelError::InvalidFrame);
    }
    Ok(())
}

fn opening_error(source: ReceivedError) -> ChannelError {
    ChannelError::Opening(Box::new(source))
}
