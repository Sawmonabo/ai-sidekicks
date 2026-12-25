//! A message handed back to the person as a failed send: why the provider refused it, and the
//! `agent.queueItem.handedBack` event that records it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{EnumDiscriminants, IntoStaticStr, VariantArray};

use super::refusals::SessionMessageTooLargeDetails;
use super::{QueueItemId, queue_item_event_payload};
use crate::agent::tree::ChildHandle;
use crate::run::id::RunId;
use crate::session::id::SessionId;
use crate::wire::literal;

/// Why the provider refused a message, which goes back to the person as a failed send with its
/// words and its files, tagged on `kind`: its turn could not fit the context window even after
/// compaction, so the turn was cut back out of the conversation, or the message alone is longer
/// than the provider takes in one message, with the provider's own limit.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    garde::Validate,
    EnumDiscriminants,
)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
#[strum_discriminants(
    name(QueueItemHandBackKind),
    doc = "Why a message was handed back, spelled as its reason's `kind` tag.",
    derive(Hash, Serialize, Deserialize, IntoStaticStr, VariantArray),
    serde(rename_all = "camelCase"),
    strum(serialize_all = "camelCase")
)]
pub enum QueueItemHandBackReason {
    /// Its turn was too long for the context window even after compaction.
    ContextWindowExceeded {},
    /// A later run took it, and the cut of an earlier turn too long for the context window took
    /// that run's turns with it.
    CutWithEarlierTooLongTurn {},
    /// It is longer than the provider takes in one message.
    MessageTooLarge {
        /// The provider's limit and the message's length, from the provider's refusal.
        length: SessionMessageTooLargeDetails,
    },
}

literal! {
    /// The state `agent.queueItem.handedBack` records.
    pub enum AgentQueueItemHandedBackState = "handedBack";
}

queue_item_event_payload! {
    /// The `agent.queueItem.handedBack` payload: the provider refused the message, which goes back
    /// to the person as a failed send, and why.
    AgentQueueItemHandedBackPayload(AgentQueueItemHandedBackState) {
        /// The message's transcript run, including a helper's own run inside its parent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RunId")]
        pub run_id: Option<RunId>,
        /// The queue that receives the returned words, absent on the lead's queue.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ChildHandle")]
        pub child_handle: Option<ChildHandle>,
        /// Why it was handed back.
        pub handed_back_reason: QueueItemHandBackReason,
    }
}
