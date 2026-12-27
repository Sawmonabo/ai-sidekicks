//! Admission inputs and the durable row for one item of the lead's queue.

use sidekicks_contracts::orchestration::OrchestrationRunConfig;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::queue_store::{NewQueueItem, QueueItemBody, QueueMessageBody};

use super::{QueueSendItem, QueueSendMessage};

impl QueueSendItem {
    /// Keep the originating device on every send or retry by the person.
    pub(crate) fn person(message: QueueSendMessage, device_id: DeviceId) -> Self {
        Self::Message {
            message,
            device_id: Some(device_id),
        }
    }
}

/// The members only a person's message takes, by their wire names.
pub(super) fn message_extras(body: &QueueMessageBody) -> Vec<&'static str> {
    [
        ("attachments", body.attachments.is_some()),
        ("skills", body.skills.is_some()),
        ("agents", !body.agent_picks.is_empty()),
        ("answersQuestionId", body.answers_question_id.is_some()),
        ("outputSpeedForTurn", body.output_speed_for_turn.is_some()),
    ]
    .into_iter()
    .filter_map(|(member, is_carried)| is_carried.then_some(member))
    .collect()
}

/// The account and limits used to admit the run this item opens.
pub(super) fn admitted_with(
    item: &QueueSendItem,
) -> (&ProviderAccountId, &Option<OrchestrationRunConfig>) {
    match item {
        QueueSendItem::Message { message, .. } => {
            (&message.provider_account_id, &message.run_config)
        }
        QueueSendItem::Review {
            provider_account_id,
            run_config,
            ..
        }
        | QueueSendItem::Compaction {
            provider_account_id,
            run_config,
            ..
        }
        | QueueSendItem::PlanMessage {
            provider_account_id,
            run_config,
            ..
        } => (provider_account_id, run_config),
    }
}

/// The durable row for a new send or a retry, including its original device and key.
pub(super) fn new_item(
    session_id: SessionId,
    item: &QueueSendItem,
    run_id: RunId,
    replaces_queue_item_id: Option<QueueItemId>,
    is_retry: bool,
) -> NewQueueItem {
    let (id, body, device_id, client_idempotency_key) = match item {
        QueueSendItem::Message { message, device_id } => (
            message.item_id,
            QueueItemBody::Message(message.body.clone()),
            device_id.clone(),
            &message.client_idempotency_key,
        ),
        QueueSendItem::Review {
            item_id,
            target,
            client_idempotency_key,
            ..
        } => (
            *item_id,
            QueueItemBody::Review { target: *target },
            None,
            client_idempotency_key,
        ),
        QueueSendItem::Compaction {
            item_id,
            client_idempotency_key,
            ..
        } => (
            *item_id,
            QueueItemBody::Compaction {},
            None,
            client_idempotency_key,
        ),
        QueueSendItem::PlanMessage {
            item_id,
            plan_message,
            text,
            device_id,
            client_idempotency_key,
            ..
        } => (
            *item_id,
            QueueItemBody::PlanMessage {
                plan_message: plan_message.clone(),
                text: text.clone(),
                is_retry,
            },
            Some(device_id.clone()),
            client_idempotency_key,
        ),
    };
    NewQueueItem {
        id,
        session_id,
        body,
        child_handle: match item {
            QueueSendItem::Message { message, .. } => message
                .body
                .followup
                .as_ref()
                .map(|followup| followup.child_handle.clone()),
            QueueSendItem::Review { .. }
            | QueueSendItem::Compaction { .. }
            | QueueSendItem::PlanMessage { .. } => None,
        },
        target_run_id: run_id,
        device_id,
        client_idempotency_key: Some(client_idempotency_key.id.clone()),
        request_digest: client_idempotency_key.digest.clone(),
        replaces_queue_item_id,
        now: WireInstant::now(),
    }
}
