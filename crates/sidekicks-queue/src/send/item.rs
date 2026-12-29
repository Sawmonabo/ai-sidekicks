//! Admission inputs and the durable row for one item of the lead's queue.

use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::orchestration::OrchestrationRunConfig;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{PlanMessageKind, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::create::hand_off::read_hand_off_by_session;
use sidekicks_session::queue_store::plan_message::require_seed_destination;
use sidekicks_session::queue_store::summary::read_attachment_summaries;
use sidekicks_session::queue_store::{NewQueueItem, QueueItemBody, QueueMessageBody};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{QueueSendItem, QueueSendMessage, QueueSends};
use crate::admission::start::WorkTarget;
use crate::error::QueueError;
use crate::recorder::QueueRecordError;

/// The destination selected before queue admission.
pub(crate) enum SendDestination {
    /// A send prepared outside the queue hold.
    Prepared(Box<WorkTarget>),
    /// The parent or peer whose address was checked under the queue hold.
    Addressed(ProviderAccountId),
}

impl QueueSendMessage {
    /// The visible queue stays with the helper whose owner receives the instruction.
    pub(super) fn followup_handle(&self) -> Option<ChildHandle> {
        self.body
            .followup
            .as_ref()
            .map(|followup| followup.child_handle.clone())
    }
}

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
        (
            "skills",
            body.skill_picks
                .as_ref()
                .is_some_and(|picks| !picks.is_empty()),
        ),
        ("agents", !body.agent_picks.is_empty()),
        ("answersQuestionId", body.answers_question_id.is_some()),
        ("outputSpeedForTurn", body.output_speed_for_turn.is_some()),
    ]
    .into_iter()
    .filter_map(|(member, is_carried)| is_carried.then_some(member))
    .collect()
}

impl QueueSends {
    /// Resolve attachments once for the message being queued.
    pub(super) async fn read_attachments(
        &self,
        session_id: SessionId,
        item: &QueueSendItem,
    ) -> Result<Vec<MessageAttachmentSummary>, QueueRecordError> {
        let QueueSendItem::Message { message, .. } = item else {
            return Ok(Vec::new());
        };
        let summaries = read_attachment_summaries(
            self.deps.attachments.as_ref(),
            &session_id,
            &message.body.attachment_ids(),
        )
        .await
        .map_err(|error| QueueRecordError::Attachments(Box::new(error)))?;
        Ok(summaries.into_iter().map(|(_, file)| file).collect())
    }

    /// Recheck the prepared route at the write, keeping the limits selected before the wait.
    pub(super) async fn admitted_with<'item>(
        &self,
        session_id: SessionId,
        item: &'item QueueSendItem,
    ) -> Result<(ProviderAccountId, &'item Option<OrchestrationRunConfig>), QueueError> {
        let (destination, run_config) = match item {
            QueueSendItem::Message { message, .. } => (&message.destination, &message.run_config),
            QueueSendItem::Review {
                destination,
                run_config,
                ..
            }
            | QueueSendItem::Compaction {
                destination,
                run_config,
                ..
            }
            | QueueSendItem::PlanMessage {
                destination,
                run_config,
                ..
            } => (destination, run_config),
        };
        let provider_account_id = match destination {
            SendDestination::Addressed(account) => account.clone(),
            SendDestination::Prepared(expected) => {
                let current = self.deps.admission.work_target(session_id).await?;
                expected.require_destination(&current)?;
                if let QueueSendItem::PlanMessage { plan_message, .. } = item
                    && plan_message.kind == PlanMessageKind::Seed
                {
                    let hand_off = self
                        .deps
                        .pool
                        .read(ReadLength::Short, move |reader| {
                            Ok::<_, QueueError>(read_hand_off_by_session(reader, session_id)?)
                        })
                        .await?;
                    require_seed_destination(hand_off.as_ref(), plan_message, &current.provider)?;
                }
                current.launch.provider_account_id
            }
        };
        Ok((provider_account_id, run_config))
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
    let (id, body, device_id, client_idempotency_key, child_handle) = match item {
        QueueSendItem::Message { message, device_id } => (
            message.item_id,
            QueueItemBody::Message(message.body.clone()),
            device_id.clone(),
            &message.client_idempotency_key,
            message.followup_handle(),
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
            None,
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
            None,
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
            None,
        ),
    };
    NewQueueItem {
        id,
        session_id,
        body,
        child_handle,
        target_run_id: run_id,
        device_id,
        client_idempotency_key: Some(client_idempotency_key.id.clone()),
        request_digest: client_idempotency_key.digest.clone(),
        replaces_queue_item_id,
        now: WireInstant::now(),
    }
}
