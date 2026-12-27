//! Stop only an opening reported by the same owner for the caller's message.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PeerTarget;
use crate::run::id::RunId;
use crate::run::queue::QueueItemId;
use crate::session::id::SessionId;
use crate::wire::integer::SafeInt;

/// A message that opened a specific turn in a hosted run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerTurn {
    /// The opening message's receipt.
    pub message_id: QueueItemId,
    /// The owner's run.
    pub run_id: RunId,
    /// The exact turn in that run.
    pub turn_number: SafeInt<1>,
}

/// Without an opening the owner can explain the current state but cannot stop it.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerStopRequest {
    /// The session on the authenticated sending computer.
    pub source: SessionId,
    /// The selected conversation.
    pub target: PeerTarget,
    /// Captured before the caller looked up the session.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PeerTurn")]
    pub turn: Option<PeerTurn>,
}
