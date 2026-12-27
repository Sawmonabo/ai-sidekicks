//! The forwarding service verifies the signed endpoint and moves opaque messages. The
//! account owns admission, route replacement, revocation and the signed device list.

use axum::http::HeaderMap;
use axum::http::header::SEC_WEBSOCKET_PROTOCOL;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::relay::forwarding::{self, Body, Envelope, EnvelopeError, Route};
use sidekicks_contracts::relay::negotiation::{
    RELAY_CONNECT_PATH, RELAY_SUBPROTOCOL, RelayConnectionToken,
};

use crate::account::token::connection::{Pair, Verifier};
use crate::server::router::{ControlPlaneRefusal, SignedInUser};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod native;
#[cfg(target_arch = "wasm32")]
pub(crate) mod worker;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::Outlet;
#[cfg(target_arch = "wasm32")]
pub(crate) use worker::Outlet;

/// One live connection. This is also the hibernation attachment. Never keep the token.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Connection {
    /// The routing identity from the signed handshake.
    pub(crate) pair: Pair,
    /// Unique even for an immediate reconnect of the same key.
    pub(crate) route: Route,
    /// Account, sign-in and individual grant used for revocation.
    pub(crate) user: String,
    /// The sign-in id, retained for family revocation.
    pub(crate) family: String,
    /// The individual access token's id.
    pub(crate) access: String,
    /// Public key thumbprint for the grant recheck after hibernation.
    #[cfg(target_arch = "wasm32")]
    pub(crate) jkt: String,
    /// Only the last three displacements matter. A third latches the flag.
    pub(crate) displaced: Vec<i64>,
    /// The machine's forwarding object as chosen by the account.
    #[cfg(target_arch = "wasm32")]
    pub(crate) object: String,
    /// Exact machine incarnation, equal to the socket's own route on a listener.
    #[cfg(target_arch = "wasm32")]
    pub(crate) listener: Route,
}

/// An authenticated upgrade pending one last check under the account writer.
#[derive(Clone)]
pub(crate) struct Admission {
    /// The caller and the computer it reaches.
    pub(crate) pair: Pair,
    /// Keeps the original family and access token id for the writer's live check.
    pub(crate) caller: SignedInUser,
}

/// Only reasons that may be sent to the other endpoint.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum End {
    /// No further messages will be exchanged on this route.
    Closed,
    /// The caller's authority ended.
    Revoked,
    /// The key was repeatedly in use elsewhere.
    Displaced,
    /// The computer moved between forwarding objects.
    #[cfg(target_arch = "wasm32")]
    Moved,
    /// A narrowly typed refusal from a machine.
    #[serde(skip)]
    Refused(RefusalCode),
    /// A recipient cannot drain its queue.
    Overloaded,
}

/// The sender never chooses which computer receives a device frame.
enum Transfer {
    ToMachine(Bytes),
    ToDevice(Route, Bytes),
    Close(Route, End),
}

impl End {
    /// A displaced listener puts only that listener on hold. Affected devices may reconnect.
    pub(crate) fn for_dependents(self) -> Self {
        match self {
            Self::Displaced => Self::Closed,
            other => other,
        }
    }

    fn close(self) -> (u16, &'static str) {
        match self {
            Self::Closed => (1000, ""),
            Self::Revoked => (forwarding::PERMISSION_CHANGED, ""),
            Self::Displaced => (forwarding::DISPLACED, forwarding::DISPLACED_REASON),
            #[cfg(target_arch = "wasm32")]
            Self::Moved => (
                forwarding::MOVED,
                RefusalCode::RelayForwardingObjectMoved.as_str(),
            ),
            Self::Refused(code) => (forwarding::CHANNEL_REFUSED, code.as_str()),
            Self::Overloaded => (1013, ""),
        }
    }
}

impl Connection {
    /// Remember displacements only across uninterrupted ownership of the same pair.
    pub(crate) fn replacing(&mut self, previous: &Self, now: i64) -> End {
        self.displaced.clone_from(&previous.displaced);
        if !self.flagged() {
            self.displaced.retain(|at| *at > now - 60_000);
            self.displaced.push(now);
        }
        if self.flagged() {
            return End::Displaced;
        }
        #[cfg(target_arch = "wasm32")]
        if self.object != previous.object {
            return End::Moved;
        }
        End::Closed
    }

    /// Whether three successive displacements occurred in a minute.
    pub(crate) fn flagged(&self) -> bool {
        self.displaced.len() == 3
    }

    /// Only the listener can address a route. Its body must be data or a valid close.
    fn transfer(&self, bytes: Bytes) -> Result<Transfer, EnvelopeError> {
        if self.pair.listener() {
            let Envelope { route, body } = Envelope::decode(bytes)?;
            match body {
                Body::Open(_) | Body::PortOpen(_) => Err(EnvelopeError::Invalid),
                Body::Close(reason) => Ok(Transfer::Close(
                    route,
                    reason.map_or(End::Closed, End::Refused),
                )),
                Body::Data(bytes) => Ok(Transfer::ToDevice(route, bytes)),
            }
        } else {
            let message = Envelope {
                route: self.route,
                body: Body::Data(bytes),
            };
            Ok(Transfer::ToMachine(message.encode()?))
        }
    }

    /// A device is announced once to the machine before any of its channel messages.
    fn announcement(&self, open: bool) -> Result<Bytes, EnvelopeError> {
        let body = if open {
            Body::Open(self.pair.peer.clone())
        } else {
            Body::Close(None)
        };
        Envelope {
            route: self.route,
            body,
        }
        .encode()
    }
}

/// Require the two exact protocol offers even if split across separate header lines.
/// A malformed header never becomes a credential-bearing error or log message.
pub(crate) fn verify(
    verifier: Verifier<'_>,
    path: &str,
    headers: &HeaderMap,
    now: Timestamp,
) -> Result<Admission, ControlPlaneRefusal> {
    let invalid = ControlPlaneRefusal::refuse_relay_authentication;
    let assertion = path
        .strip_prefix(RELAY_CONNECT_PATH)
        .filter(|s| s.len() <= 4096)
        .ok_or_else(invalid)?;
    let mut offers = headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .flat_map(|header| header.as_bytes().split(|byte| *byte == b','))
        .map(<[u8]>::trim_ascii);
    let (Some(scheme), Some(encoded), None) = (offers.next(), offers.next(), offers.next()) else {
        return Err(invalid());
    };
    if scheme != RELAY_SUBPROTOCOL.as_bytes() || encoded.len() > 5462 {
        return Err(invalid());
    }
    let token = URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(RelayConnectionToken::new)
        .ok_or_else(invalid)?;
    let (pair, caller) = verifier
        .verify(assertion, &token, now)
        .ok_or_else(invalid)?;
    Ok(Admission { pair, caller })
}
