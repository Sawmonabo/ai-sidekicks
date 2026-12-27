//! A single submission and its receipt retain the same owner and conversation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PeerTarget;
use crate::run::queue::QueueItemId;
use crate::session::controls::methods::PermissionLevel;
use crate::session::id::SessionId;
use crate::session::messaging::{SessionMessageState, SessionWaitEnd};
use crate::wire::text::FreeFormText;

/// The channel, not this value, authenticates the source computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerRoute {
    /// Stable throughout an accepted delivery, even on a new connection.
    pub message_id: QueueItemId,
    /// The session calling the tool on the sending computer.
    pub source: SessionId,
    /// The selected owner record and provider conversation.
    pub target: PeerTarget,
}

/// An approved peer message. Never an input from the person.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PeerMessage {
    /// The immutable address.
    pub route: PeerRoute,
    /// Session label for presentation only.
    pub name: String,
    /// Provider-reported mode for presentation. It grants no local authority.
    pub mode: PermissionLevel,
    /// Previous provider message ids, never shell or provider history.
    pub hop_chain: Vec<String>,
    /// Ordered uploaded files. Paths are resolved only on the receiving computer.
    pub files: Vec<super::files::PeerFile>,
    /// Only the first prompt carries the owner's creation-time checkout.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "super::start::PeerOpening")]
    pub opening: Option<super::start::PeerOpening>,
    /// The original message.
    pub body: FreeFormText<{ usize::MAX }>,
}

/// An absent state asks for the latest receipt immediately.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PeerReceiptRequest {
    /// The original submission's route.
    pub route: PeerRoute,
    /// Stay on this connection until the recorded state advances.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionMessageState")]
    pub after: Option<SessionMessageState>,
}

/// Receipt from the owner, never a new delivery request.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum PeerReceipt {
    /// There is no recorded admission for this id.
    Missing,
    /// Durable state, with an answer only from the turn opened by this message.
    Recorded {
        /// Last committed progress.
        state: SessionMessageState,
        /// No later receipt can advance this delivery.
        finished: bool,
        /// Only the receipt of a message that opened a current lead turn has this.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "super::stop::PeerTurn")]
        turn: Option<super::stop::PeerTurn>,
        /// A refusal, failure or uncertain delivery.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "String")]
        reason: Option<String>,
        /// How the receiving turn ended.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionWaitEnd")]
        end: Option<SessionWaitEnd>,
    },
}
