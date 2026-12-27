//! A waiting tool follows the same turn after the connection returns. The
//! owner never forwards the observation or registers a wake for the caller.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PeerTarget;
use crate::run::id::RunId;
use crate::session::messaging::SessionWaitEnd;

/// Private to the two computers. Both kinds are scoped to the selected conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PeerWaitTurn {
    /// The owner's lead run.
    Hosted {
        /// Checked against the selected session before reading its outcome.
        run_id: RunId,
    },
    /// A non-disclosing terminal read position.
    Terminal {
        /// The same opaque reference the provider uses to resume a page.
        turn: String,
    },
}

/// Select a turn once, or wait for the selected turn on this connection.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PeerWaitRequest {
    /// The owner's directory identity.
    pub target: PeerTarget,
    /// Omitted only when selecting the current turn.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PeerWaitTurn")]
    pub continuation: Option<PeerWaitTurn>,
}

/// A durable position or the result to give the original waiting session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum PeerWaitResponse {
    /// Observe only this turn, including across reconnects.
    Watch {
        /// The selected turn.
        continuation: PeerWaitTurn,
    },
    /// The owner has a final reading.
    Ended {
        /// Use the same outcome and wording as for a local wait.
        end: SessionWaitEnd,
    },
}
