//! The run queue's refusals of a send or a change: an item it does not hold, one no longer waiting
//! or not given back by its provider, a review's retry carrying what a review cannot take, and a
//! skill pick its provider does not list.

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::children::{
    AgentChildRunControlRefusedDetails, AgentChildRunControlRefusedReason,
};
use sidekicks_contracts::run::queue::refusals::{
    AgentQueueItemChangeRefusedDetails, AgentQueueItemChangeRefusedReason,
};
use sidekicks_contracts::run::queue::{QueueItemId, QueuedSkillPick};
use sidekicks_contracts::skill::{SkillPathRefusedDetails, SkillPathRefusedReason};
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_session::queue_store::{QueueItemRecord, RecordedQueueItemState};

/// Why a withdraw ahead of a change left a message with its provider: taken by the agent, or not
/// given back and now reading not delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnreturnedReason {
    /// The agent took the message.
    Taken,
    /// The provider did not give the message back, which now reads not delivered.
    NotDelivered,
}

/// A child conversation that cannot carry a new message on this computer or provider.
pub(crate) fn conversation_unavailable(reason: AgentChildRunControlRefusedReason) -> DomainError {
    DomainError::new(
        if reason == AgentChildRunControlRefusedReason::DirectInputUnavailable {
            "This provider can’t take a direct message for this Sidekick right now."
        } else {
            "This Sidekick’s conversation is unavailable here"
        },
        RefusalCode::AgentChildRunControlRefused,
    )
    .with_detail(AgentChildRunControlRefusedDetails { reason })
}

/// An `agent.queueItem.changeRefused` refusal for `reason`, worded by `message`.
pub(crate) fn change_refused(
    reason: AgentQueueItemChangeRefusedReason,
    message: &str,
) -> DomainError {
    DomainError::new(message, RefusalCode::AgentQueueItemChangeRefused)
        .with_detail(AgentQueueItemChangeRefusedDetails { reason })
}

/// The refusal of a change to `item`, no longer waiting, by how it left the queue.
pub(crate) fn left_queue_refusal(item: &QueueItemRecord) -> DomainError {
    match item.state {
        RecordedQueueItemState::Admitted => unreturned_refusal(item.id, UnreturnedReason::Taken),
        RecordedQueueItemState::NotDelivered { .. } => {
            unreturned_refusal(item.id, UnreturnedReason::NotDelivered)
        }
        RecordedQueueItemState::HandedBack { .. } => change_refused(
            AgentQueueItemChangeRefusedReason::HandedBack,
            &format!(
                "Queue item {} was refused by the provider and handed back",
                item.id
            ),
        ),
        RecordedQueueItemState::Queued
        | RecordedQueueItemState::Superseded
        | RecordedQueueItemState::Canceled => change_refused(
            AgentQueueItemChangeRefusedReason::AlreadyTaken,
            &format!("Queue item {} has left the queue", item.id),
        ),
    }
}

/// The refusal of a change to an item its provider did not give back, or the agent took.
pub(crate) fn unreturned_refusal(
    queue_item_id: QueueItemId,
    reason: UnreturnedReason,
) -> DomainError {
    match reason {
        UnreturnedReason::Taken => change_refused(
            AgentQueueItemChangeRefusedReason::AlreadyTaken,
            &format!("Queue item {queue_item_id} has been taken by the agent"),
        ),
        UnreturnedReason::NotDelivered => change_refused(
            AgentQueueItemChangeRefusedReason::NotDelivered,
            &format!(
                "Queue item {queue_item_id} was not given back by the provider and reads not \
                 delivered"
            ),
        ),
    }
}

/// The kinds of queue item whose retry takes none of a message's extras.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RetryItemKind {
    /// A review of the session's changes.
    Review,
    /// The person's compaction.
    Compaction,
    /// A plan's build message or a hand-off's seed.
    PlanMessage,
}

impl RetryItemKind {
    // How a refusal's sentence names the kind.
    fn phrase(self) -> &'static str {
        match self {
            Self::Review => "a review",
            Self::Compaction => "a compaction",
            Self::PlanMessage => "a plan message",
        }
    }
}

/// The refusal of a retry of `queue_item_id`, an item of `item_kind`, that carries `members`, a
/// message's files, skills, answered question or speed, which none of these kinds takes.
pub(crate) fn retry_extras_refusal(
    queue_item_id: QueueItemId,
    item_kind: RetryItemKind,
    members: &[&str],
) -> DomainError {
    change_refused(
        AgentQueueItemChangeRefusedReason::RetryExtras,
        &format!(
            "Queue item {queue_item_id} is {}, whose retry carries no {}",
            item_kind.phrase(),
            members.join(", ")
        ),
    )
}

/// The `skill.pathRefused` refusal of a skill pick the session's provider does not list.
pub(crate) fn skill_not_listed(pick: &QueuedSkillPick) -> DomainError {
    let folder_path = pick.folder_path.as_str();
    let path = BoundedText::new(folder_path.to_owned())
        .expect("a skill folder path is within the cap of the refusal's path");
    DomainError::new(
        format!(
            "The skill {} in {folder_path} is not one the session's provider lists",
            pick.name.as_str()
        ),
        RefusalCode::SkillPathRefused,
    )
    .with_detail(SkillPathRefusedDetails {
        path,
        reason: SkillPathRefusedReason::NotListed,
    })
}

/// The refusal of a change to an item the queue does not hold.
pub(crate) fn queue_item_not_found(queue_item_id: QueueItemId) -> DomainError {
    DomainError::new(
        format!("Queue item {queue_item_id} is not in this queue"),
        RefusalCode::AgentQueueItemNotFound,
    )
    .with_detail(json!({ "queueItemId": queue_item_id }))
}
