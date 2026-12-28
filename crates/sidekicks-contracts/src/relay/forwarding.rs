//! The forwarding service assigns one fresh `UUIDv7` per admitted device socket. It sends the
//! machine an Open before forwarding messages for that socket. Only the machine socket uses this
//! envelope. Devices exchange bare channel messages, with no routing fields they can choose.
//!
//! Each machine binary WebSocket message is kind (one byte), route (16 UUID bytes in network
//! order), then its entire body. An Open carries the authenticated `PeerId` as UTF-8 JSON, a Data
//! carries a single opaque channel message and a Close carries no bytes or one wire refusal.
//! The native server-name router instead opens a TLS stream with a two-byte port in network
//! order. The route ends at Close or displacement. Replies for an ended route go nowhere.

use std::num::NonZeroU16;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::{Uuid, Variant, Version};

use crate::channel::{CHANNEL_MESSAGE_BYTES, PeerId};
use crate::jsonrpc::refusal::RefusalCode;
use crate::wire::attachment::{ReceivedError, parse_received};
use crate::wire::id::{UuidTextForm, deserialize_uuid_text, mint_uuid_v7};

/// Keepalive text acknowledged directly by the forwarding service.
pub const PING: &str = "ping";
/// Keepalive response.
pub const PONG: &str = "pong";
/// Send a keepalive after this much outbound silence.
pub const IDLE_SECONDS: u64 = 15;
/// Expire a silent connection after this much time.
pub const SILENCE_SECONDS: u64 = 45;
/// Renegotiate the forwarding object after the machine moves.
pub const MOVED: u16 = 4000;
/// Do not redial until explicitly instructed.
pub const DISPLACED: u16 = 4001;
/// The close reason that puts the displaced client on hold.
pub const DISPLACED_REASON: &str = "relay.key.inTwoPlaces";
/// Recheck permission with the signed-in issuer.
pub const PERMISSION_CHANGED: u16 = 4002;
/// Close the device socket with the channel refusal as its UTF-8 close reason.
pub const CHANNEL_REFUSED: u16 = 4003;

const OPEN: u8 = 1;
const DATA: u8 = 2;
const CLOSE: u8 = 3;
const PORT_OPEN: u8 = 4;

/// Cap the outstanding browser connections multiplexed by one listener.
pub const PORT_ROUTE_LIMIT: usize = 128;
const HEADER_BYTES: usize = 1 + 16;
// Accommodates 256 code points, including JSON escape sequences, plus the tagged object.
const MAX_OPEN_BYTES: usize = 4096;
/// Only these close reasons may pass from the machine through the relay to the device.
pub(super) const CHANNEL_REFUSALS: [RefusalCode; 2] = [
    RefusalCode::ChannelNoCommonProfile,
    RefusalCode::ChannelDecryptionFailed,
];

/// Maximum size on the machine WebSocket. Devices are limited to [`CHANNEL_MESSAGE_BYTES`].
pub const MAX_ENVELOPE_BYTES: usize = HEADER_BYTES + CHANNEL_MESSAGE_BYTES;

/// One socket incarnation on one forwarding connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Route(Uuid);

/// One frame on the machine's connection.
pub struct Envelope {
    /// The socket for this message.
    pub route: Route,
    /// What the sender is forwarding.
    pub body: Body,
}

/// Only the forwarding service can open a route. Other messages travel in both directions.
pub enum Body {
    /// Select the authenticated peer once, for this route only.
    Open(PeerId),
    /// A native TLS stream with no peer identity. The machine authenticates the browser.
    PortOpen(NonZeroU16),
    /// One whole channel message or a fragment of the browser's TLS stream.
    Data(Bytes),
    /// Retire this route, optionally carrying a public channel refusal.
    Close(Option<RefusalCode>),
}

/// A violation of the machine WebSocket framing contract.
#[derive(Debug, thiserror::Error)]
pub enum EnvelopeError {
    /// Invalid kind, length, route or refusal.
    #[error("invalid relay envelope")]
    Invalid,
    /// Invalid peer identifier.
    #[error("invalid relay peer")]
    Peer(#[source] Box<ReceivedError>),
    /// A peer could not be encoded.
    #[error("could not encode the relay peer")]
    Encode(#[from] serde_json::Error),
}

impl Route {
    fn checked(id: Uuid) -> Result<Self, EnvelopeError> {
        if id.get_variant() == Variant::RFC4122 && id.get_version() == Some(Version::SortRand) {
            Ok(Self(id))
        } else {
            Err(EnvelopeError::Invalid)
        }
    }
}

// Hibernating sockets keep the same route across object lifetimes. Attachments store
// UUID text, while binary envelopes below carry the same identifier in network order.
impl Serialize for Route {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        UuidTextForm::from(self.0).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Route {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::checked(deserialize_uuid_text(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl Envelope {
    /// Admit an authenticated socket under a new identity, even after a brief disconnect.
    pub fn open(peer: PeerId) -> Self {
        Self {
            route: Route(mint_uuid_v7()),
            body: Body::Open(peer),
        }
    }

    /// Give an incoming browser stream its own route on the machine socket.
    pub fn open_port(port: NonZeroU16) -> Self {
        Self {
            route: Route(mint_uuid_v7()),
            body: Body::PortOpen(port),
        }
    }

    /// Read a whole machine message, refusing malformed routes, bodies and unknown controls.
    pub fn decode(mut bytes: Bytes) -> Result<Self, EnvelopeError> {
        if !(HEADER_BYTES..=MAX_ENVELOPE_BYTES).contains(&bytes.len()) {
            return Err(EnvelopeError::Invalid);
        }
        let kind = bytes.get_u8();
        let route = Route::checked(Uuid::from_u128(bytes.get_u128()))?;
        let body = match kind {
            OPEN if bytes.len() <= MAX_OPEN_BYTES => {
                let peer = parse_received(&bytes, vec![])
                    .map_err(|error| EnvelopeError::Peer(Box::new(error)))?;
                Body::Open(peer)
            }
            PORT_OPEN if bytes.len() == 2 => {
                Body::PortOpen(NonZeroU16::new(bytes.get_u16()).ok_or(EnvelopeError::Invalid)?)
            }
            DATA if !bytes.is_empty() => Body::Data(bytes),
            CLOSE if bytes.is_empty() => Body::Close(None),
            CLOSE => {
                let code = CHANNEL_REFUSALS
                    .into_iter()
                    .find(|code| code.as_str().as_bytes() == bytes.as_ref())
                    .ok_or(EnvelopeError::Invalid)?;
                Body::Close(Some(code))
            }
            _ => return Err(EnvelopeError::Invalid),
        };
        Ok(Self { route, body })
    }

    /// Encode exactly one envelope, refusing empty or oversized messages and private errors.
    pub fn encode(self) -> Result<Bytes, EnvelopeError> {
        let (kind, bytes) = match self.body {
            Body::Open(peer) => {
                let bytes = Bytes::from(serde_json::to_vec(&peer)?);
                if bytes.len() > MAX_OPEN_BYTES {
                    return Err(EnvelopeError::Invalid);
                }
                (OPEN, bytes)
            }
            Body::PortOpen(port) => (PORT_OPEN, Bytes::copy_from_slice(&port.get().to_be_bytes())),
            Body::Data(bytes) => {
                if bytes.is_empty() || bytes.len() > CHANNEL_MESSAGE_BYTES {
                    return Err(EnvelopeError::Invalid);
                }
                (DATA, bytes)
            }
            Body::Close(None) => (CLOSE, Bytes::new()),
            Body::Close(Some(code)) if CHANNEL_REFUSALS.contains(&code) => {
                (CLOSE, Bytes::from_static(code.as_str().as_bytes()))
            }
            Body::Close(Some(_)) => return Err(EnvelopeError::Invalid),
        };
        let mut frame = BytesMut::with_capacity(HEADER_BYTES + bytes.len());
        frame.put_u8(kind);
        frame.put_slice(self.route.0.as_bytes());
        frame.put_slice(&bytes);
        Ok(frame.freeze())
    }
}
