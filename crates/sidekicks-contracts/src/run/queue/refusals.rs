//! The refusals of the queue's methods: their codes, why a change to a waiting message was
//! refused, and the provider's limit a message too large for it passed.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::refusal::RefusalCode;
use crate::provider::id::ProviderId;
use crate::typescript::ts_constants;
use crate::wire::integer::SafeInt;

ts_constants! {
    /// The refusal of a send while the daemon cannot store the queue: nothing is queued, and the
    /// send can be made again once the store is back.
    AGENT_QUEUE_ITEM_PERSISTENCE_UNAVAILABLE_CODE =
        RefusalCode::AgentQueueItemPersistenceUnavailable;
    /// The refusal of a send whose session's lead run started, ended or was continued between
    /// each read and the write that sends into it, every time the daemon tried: nothing is queued.
    AGENT_QUEUE_ITEM_RUN_CHANGED_CODE = RefusalCode::AgentQueueItemRunChanged;
    /// The refusal of a change naming a queue item the queue does not hold: an id it never stored,
    /// an item of another session, or one of another queue than the change names.
    AGENT_QUEUE_ITEM_NOT_FOUND_CODE = RefusalCode::AgentQueueItemNotFound;
    /// The refusal of a change to a waiting message the agent has already taken, the provider
    /// did not give back or the provider refused and handed back, a retry in other words than
    /// its own, an edit of a queued review, of a queued compaction or of a plan message, the
    /// cancel of a hand-off's seed, a review's, a compaction's or a plan message's retry carrying
    /// a message's extras, or a reorder whose list is not exactly the waiting items.
    AGENT_QUEUE_ITEM_CHANGE_REFUSED_CODE = RefusalCode::AgentQueueItemChangeRefused;
    /// The refusal of a send whose session's provider the daemon stopped restarting and whose
    /// start for the send ended again: nothing is queued.
    PROVIDER_PROCESS_ENDED_CODE = RefusalCode::ProviderProcessEnded;
}

/// Why a change to a waiting message was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentQueueItemChangeRefusedReason {
    /// The agent has already taken the message.
    AlreadyTaken,
    /// The provider did not give the message back, which now reads not delivered.
    NotDelivered,
    /// The provider refused the message, which went back to the person as a failed send.
    HandedBack,
    /// The reorder's list is not exactly the waiting items.
    OrderMismatch,
    /// The edit names a queued review, which carries no words to edit.
    ReviewItem,
    /// The edit names a queued compaction, which carries no words to edit.
    CompactionItem,
    /// The edit names a plan message, which carries no words to edit.
    PlanMessage,
    /// The cancel names the first message of a hand-off's fresh session, which only ending the
    /// hand-off cancels.
    HandOffSeed,
    /// A retry of a review, a compaction or a plan message carried files, skills, an answered
    /// question or a speed, which none of them can take.
    RetryExtras,
}

/// The details an `agent.queueItem.changeRefused` refusal carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentQueueItemChangeRefusedDetails {
    /// Why the change was refused.
    pub reason: AgentQueueItemChangeRefusedReason,
}

/// The details a `provider.process.ended` refusal carries: the provider whose process ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderProcessEndedDetails {
    /// The provider whose process ended.
    pub provider: ProviderId,
}

/// The details a `session.message.tooLarge` refusal carries, and the length a message handed back
/// as too large for the provider holds: the provider's limit and the message's length, both in
/// characters as that provider counts them, read from the provider's own refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionMessageTooLargeDetails {
    /// The most characters the provider takes in one message.
    pub limit: SafeInt<1>,
    /// The characters the refused message held.
    pub observed: SafeInt<1>,
}
