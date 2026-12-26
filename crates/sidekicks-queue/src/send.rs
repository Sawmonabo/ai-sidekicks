//! Writes a send to a session's lead: a person's new message, which goes into the lead run that is
//! live, continues the current one resting interrupted, or starts the next one; a review of the
//! session's changes, the person's compaction held behind a running turn, or a message the daemon
//! sends for a plan's verdict, which goes the same way but is never handed into a running or
//! continued turn: a review or a plan message opens a run of its own once the messages before it
//! went, a review behind the running turn where the delivery hands it there for after that turn,
//! and a compaction runs once no turn runs and never continues a run resting from a limit;
//! an edit of a waiting message, which takes its place; and a retry of an item not delivered, which
//! goes again as a new message with the same words and files, as the same review, compaction or
//! plan message, while the failed one reads superseded. Each is one write, taken under the queue's
//! session lock its caller holds. A send into a paused or pausing run answers the run to resume,
//! which the caller resumes once it has let the lock go.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::orchestration::OrchestrationRunConfig;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::refusals::AgentQueueItemChangeRefusedReason;
use sidekicks_contracts::run::queue::{
    FirstSendDestination, MessageContent, PlanMessage, QueueItemId, SessionMention,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::session_control::PermissionCheck;
use sidekicks_session::changes::refuse_unchangeable_session;
use sidekicks_session::queue_store::limits::LimitRelease;
use sidekicks_session::queue_store::summary::read_attachment_summaries;
use sidekicks_session::queue_store::{
    NewQueueItem, QueueItemBody, QueueItemReader, QueueItemRecord, QueueMessageBody,
    RecordedQueueItemState,
};
use sidekicks_session::run::agent::read_lead_agent_through;
use sidekicks_session::run::read::{RunRead, read_run_through};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::schema::session_directory::read_session_state_through;

use self::item::{admitted_with, new_item};
use crate::admission::QueueAdmission;
use crate::delivery::{QueueDelivery, QueueWithdrawal};
use crate::error::QueueError;
use crate::recorder::{
    QueueRecordError, QueueRecorder, RecordSendError, RecordedSend, SendRefusal, SendRoute,
    session_agent_queued,
};
use crate::refusals::{
    RetryItemKind, UnreturnedReason, change_refused, left_queue_refusal, queue_item_not_found,
    retry_extras_refusal, unreturned_refusal,
};
use crate::run_lifecycle::QueueRunLifecycle;

mod item;

/// Reads and writes of a send before a lead run that keeps moving under it is refused.
const SEND_ATTEMPTS: usize = 3;

/// One message as a person's send writes it: its new id, what it carries, the key it was sent
/// under and the account a run it opens is admitted against.
pub(crate) struct QueueSendMessage {
    /// The sessions this message mentions.
    pub(crate) mentions: Vec<SessionMention>,
    /// The new item.
    pub(crate) item_id: QueueItemId,
    /// The account the run this message opens is admitted against, resolved before the send.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The limits the run this message opens is admitted with, read before the send.
    pub(crate) run_config: Option<OrchestrationRunConfig>,
    /// What it carries.
    pub(crate) body: QueueMessageBody,
    /// The send's own key.
    pub(crate) client_idempotency_key: ClientUuid,
}

/// What a send writes: a person's message from their device, a review of the session's changes
/// the daemon queues as the session's next item, the person's compaction held behind a running
/// turn, or a message the daemon sends for a plan's verdict; a review and a plan message each open
/// a run of their own, and a compaction runs once no turn runs.
pub(crate) enum QueueSendItem {
    /// A person's message.
    Message {
        /// The message.
        message: QueueSendMessage,
        /// The device that sent it.
        device_id: DeviceId,
    },
    /// A review.
    Review {
        /// The new item.
        item_id: QueueItemId,
        /// What the review covers.
        target: SessionReviewTarget,
        /// The start's own key.
        client_idempotency_key: ClientUuid,
        /// The account the run this review opens is admitted against, resolved before the send.
        provider_account_id: ProviderAccountId,
        /// The limits the run this review opens is admitted with, read before the send.
        run_config: Option<OrchestrationRunConfig>,
    },
    /// A compaction.
    Compaction {
        /// The new item.
        item_id: QueueItemId,
        /// The call's own key.
        client_idempotency_key: ClientUuid,
        /// The account a run its leftovers move to is admitted against, resolved before the send.
        provider_account_id: ProviderAccountId,
        /// The limits that run is admitted with, read before the send.
        run_config: Option<OrchestrationRunConfig>,
    },
    /// A plan message.
    PlanMessage {
        /// The new item.
        item_id: QueueItemId,
        /// The verdict committed with the first send. Retries only replace the queue item.
        verdict: Option<Box<crate::recorder::PlanVerdictWrite>>,
        /// The plan it carries out and what it is for.
        plan_message: PlanMessage,
        /// The words it opens its run with.
        text: MessageContent,
        /// The device whose verdict it carries out, or that sends it again.
        device_id: DeviceId,
        /// The send's own key.
        client_idempotency_key: ClientUuid,
        /// The account the run it opens is admitted against, resolved before the send.
        provider_account_id: ProviderAccountId,
        /// The limits the run it opens is admitted with, read before the send.
        run_config: Option<OrchestrationRunConfig>,
    },
}

/// A send as written: its row, and the paused or pausing run it went into, which the caller
/// resumes once it has let the session's lock go.
pub(crate) struct WrittenSend {
    /// The row as read back.
    pub(crate) item: QueueItemRecord,
    /// The run to resume, at the version read after the write.
    pub(crate) resumes: Option<(RunId, RunRead)>,
}

/// What a send reads, writes and calls.
pub(crate) struct QueueSendsDeps {
    /// The read pool every queue and run read goes through.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Writes each send.
    pub(crate) recorder: Arc<QueueRecorder>,
    /// Hands a live run what was sent to it, and takes an edited message back.
    pub(crate) delivery: QueueDelivery,
    /// Starts the run a send queues.
    pub(crate) admission: Arc<QueueAdmission>,
    /// Continues the interrupted run a send goes to.
    pub(crate) lifecycle: Arc<QueueRunLifecycle>,
    /// Reads the stored types of a message of files alone's files, which its row reads as.
    pub(crate) attachments: Arc<dyn AttachmentResolver>,
}

/// The specific destination or prior delivery a send depends on.
pub(crate) enum SendTarget {
    /// A hand-off can withdraw its seed until this send starts writing.
    Plan(tokio_util::sync::CancellationToken),
    /// Hold the first message to the draft's choice through the enqueue write.
    First(FirstSendDestination),
    /// Retry a not-delivered message.
    Retry(Box<QueueItemRecord>),
    /// Continue an interruption whose trigger and version have already been checked.
    Limit(LimitRelease),
}

/// Writes a person's sends, edits and retries; the caller holds the queue's session lock.
pub(crate) struct QueueSends {
    deps: QueueSendsDeps,
    /// Holds a send after it read the session's lead runs, before each write.
    #[cfg(test)]
    pub(crate) route_write_pause: sidekicks_std::pause_point::PausePoint,
}

// Why a send's write did not land: a guard the caller answers itself, or a refusal or a fault.
enum SendFailure {
    RouteChanged,
    RetryChanged,
    Error(Box<QueueError>),
}

impl QueueSends {
    /// Sends over `deps`.
    pub(crate) fn new(deps: QueueSendsDeps) -> Self {
        Self {
            deps,
            #[cfg(test)]
            route_write_pause: sidekicks_std::pause_point::PausePoint::default(),
        }
    }

    /// A new item: a message into the lead run that is live, the current one resting interrupted,
    /// or as the opening of the next one; a review, a compaction or a plan message waits for the
    /// same run, behind its turn or the messages its continue opens with, or opens the next one,
    /// a review going to the delivery, which may hand it behind the live run's turn.
    /// A retry names a not-delivered message it sends again, which reads superseded in the same
    /// write. Called under `hold`; refuses a session closed or being purged, a retry whose message
    /// left meanwhile, a key spent meanwhile answers the item it saved, and a lead run that changed
    /// under every attempt refuses `agent.queueItem.runChanged`.
    pub(crate) async fn send(
        &self,
        hold: &KeyHold<'_, SessionId>,
        item: QueueSendItem,
        target: Option<SendTarget>,
    ) -> Result<WrittenSend, QueueError> {
        let session_id = *hold.key();
        let (retries, limit, first_send, canceled) = match target {
            Some(SendTarget::Plan(cancel)) => (None, None, None, Some(cancel)),
            Some(SendTarget::Retry(item)) => (Some(*item), None, None, None),
            Some(SendTarget::Limit(release)) => (None, Some(release), None, None),
            Some(SendTarget::First(destination)) => (None, None, Some(destination), None),
            None => (None, None, None, None),
        };
        let waits_behind_turn = match &item {
            QueueSendItem::Message { .. } => false,
            QueueSendItem::Review { .. }
            | QueueSendItem::Compaction { .. }
            | QueueSendItem::PlanMessage { .. } => true,
        };
        let is_review = matches!(item, QueueSendItem::Review { .. });
        let attachments = self.read_attachments(session_id, &item).await?;
        let mut attempt = 1;
        loop {
            let (live_run_id, interrupted_run_id) = self.read_lead_runs(session_id).await?;
            // The route can change while admission is waiting for a provider or skills.
            // A parent's child dispatch has its own target checks.
            if !matches!(&item, QueueSendItem::Message { message, .. } if message.body.followup.is_some())
                && self
                    .deps
                    .admission
                    .work_target(session_id)
                    .await?
                    .launch
                    .provider_account_id
                    != *admitted_with(&item).0
            {
                return Err(run_changed(session_id).into());
            }
            // A pending edit only settles when a new run opens. Never steer the old one.
            if first_send
                .as_ref()
                .is_some_and(|expected| expected.pending_switch_id.is_some())
                && (live_run_id.is_some() || interrupted_run_id.is_some())
            {
                return Err(PermissionCheck::expired().into());
            }
            if let Some(release) = &limit
                && release.handle.is_none()
                && (live_run_id.is_some()
                    || interrupted_run_id != (!release.is_stopped).then_some(release.run_id))
            {
                return Err(run_changed(session_id).into());
            }
            let (run_id, route) = match (live_run_id, interrupted_run_id) {
                (Some(run_id), _) => (run_id, SendRoute::LiveRun),
                (None, Some(run_id)) => (run_id, SendRoute::InterruptedRun),
                (None, None) => {
                    let run_id =
                        RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
                    let agent_id =
                        read_lead_agent_through::<QueueError>(&self.deps.pool, session_id).await?;
                    let (provider_account_id, run_config) = admitted_with(&item);
                    let queued = session_agent_queued(
                        session_id,
                        run_id,
                        agent_id,
                        None,
                        provider_account_id.clone(),
                        run_config.clone(),
                    );
                    (run_id, SendRoute::NewRun { queued })
                }
            };
            let continues = matches!(route, SendRoute::InterruptedRun);
            let reached = self.deps.admission.reached_limit(session_id).await?;
            let send = RecordedSend {
                first_send: first_send.clone(),
                release: limit.clone(),
                verdict: if let QueueSendItem::PlanMessage { verdict, .. } = &item {
                    verdict.clone()
                } else {
                    None
                },
                mentions: if let QueueSendItem::Message { message, .. } = &item {
                    message.mentions.clone()
                } else {
                    Vec::new()
                },
                spend_limit: if matches!(item, QueueSendItem::Message { .. }) {
                    reached
                } else {
                    None
                },
                item: new_item(session_id, &item, run_id, None, retries.is_some()),
                route,
                retries: retries.clone(),
                attachments: attachments.clone(),
            };
            #[cfg(test)]
            self.route_write_pause.pass().await;
            if canceled
                .as_ref()
                .is_some_and(|cancel| cancel.is_cancelled())
            {
                return Err(QueueError::Stopped);
            }
            let recorded = match self.record(send).await {
                Ok(recorded) => recorded,
                Err(SendFailure::RouteChanged) if attempt < SEND_ATTEMPTS => {
                    attempt += 1;
                    continue;
                }
                Err(SendFailure::RouteChanged) => return Err(run_changed(session_id).into()),
                Err(SendFailure::RetryChanged) => {
                    let retried = retries.expect("only a retry has a retry guard");
                    // The agent took the failed message after all, or another retry replaced it.
                    let left = self
                        .replacement_target(session_id, retried.id, retried.child_handle)
                        .await?;
                    return Err(left_queue_refusal(&left).into());
                }
                Err(SendFailure::Error(error)) => return Err(*error),
            };
            let resumes = match live_run_id {
                Some(_) if reached.is_some() => None,
                // A review, a compaction or a plan message waits behind the live run's turn; the
                // run's end moves it on, a review or a plan message to a run of its own, unless a
                // review goes behind that turn now, which only the delivery reads.
                Some(_) if waits_behind_turn => {
                    if is_review {
                        self.deps
                            .delivery
                            .accept_send(hold, &recorded, run_id)
                            .await?;
                    }
                    None
                }
                Some(_) => {
                    self.deps
                        .delivery
                        .accept_send(hold, &recorded, run_id)
                        .await?;
                    read_run_through::<QueueError>(&self.deps.pool, run_id)
                        .await?
                        .filter(|run| matches!(run.state, RunState::Paused | RunState::Pausing))
                        .map(|run| (run_id, run))
                }
                None => {
                    if continues {
                        // A compaction is no send that continues a run resting from a limit: it
                        // waits behind the resting messages and goes when the person's next send
                        // continues the run.
                        self.deps
                            .lifecycle
                            .continue_interrupted_run(hold, run_id)
                            .await?;
                    } else {
                        self.deps.admission.start(session_id, run_id);
                    }
                    None
                }
            };
            return Ok(WrittenSend {
                item: recorded,
                resumes,
            });
        }
    }

    /// Replaces an item routed through the lead `replaces_queue_item_id`: a message still waiting is edited in its
    /// place, and an item not delivered is sent again, a message with its own words and files, a
    /// review as the same review and a compaction as a compaction, the send's words unread, and a
    /// plan message as the same plan message. Called under `hold`; refuses an item the chosen queue
    /// of the session does not hold, an edit of a waiting review, compaction or plan message, one
    /// that has left the queue otherwise, a retry of a message or a plan message in other words
    /// than its own, and a review's, a compaction's or a plan message's retry that carries files,
    /// skills, an answered question or a speed.
    pub(crate) async fn replace(
        &self,
        hold: &KeyHold<'_, SessionId>,
        replaces_queue_item_id: QueueItemId,
        message: QueueSendMessage,
        device_id: DeviceId,
    ) -> Result<WrittenSend, QueueError> {
        let session_id = *hold.key();
        let handle = message
            .body
            .followup
            .as_ref()
            .map(|followup| followup.child_handle.clone());
        let replaces = self
            .replacement_target(session_id, replaces_queue_item_id, handle)
            .await?;
        match (&replaces.body, &replaces.state) {
            (QueueItemBody::Review { target }, RecordedQueueItemState::NotDelivered { .. }) => {
                let members = message_extras(&message.body);
                if !members.is_empty() {
                    return Err(
                        retry_extras_refusal(replaces.id, RetryItemKind::Review, &members).into(),
                    );
                }
                let item = QueueSendItem::Review {
                    item_id: message.item_id,
                    target: *target,
                    client_idempotency_key: message.client_idempotency_key,
                    provider_account_id: message.provider_account_id,
                    run_config: message.run_config,
                };
                self.send(hold, item, Some(SendTarget::Retry(Box::new(replaces))))
                    .await
            }
            (QueueItemBody::Review { .. }, RecordedQueueItemState::Queued) => Err(change_refused(
                AgentQueueItemChangeRefusedReason::ReviewItem,
                &format!(
                    "Queue item {} is a queued review, which carries no words to edit",
                    replaces.id
                ),
            )
            .into()),
            (QueueItemBody::Compaction {}, RecordedQueueItemState::NotDelivered { .. }) => {
                let members = message_extras(&message.body);
                if !members.is_empty() {
                    return Err(retry_extras_refusal(
                        replaces.id,
                        RetryItemKind::Compaction,
                        &members,
                    )
                    .into());
                }
                let item = QueueSendItem::Compaction {
                    item_id: message.item_id,
                    client_idempotency_key: message.client_idempotency_key,
                    provider_account_id: message.provider_account_id,
                    run_config: message.run_config,
                };
                self.send(hold, item, Some(SendTarget::Retry(Box::new(replaces))))
                    .await
            }
            (QueueItemBody::Compaction {}, RecordedQueueItemState::Queued) => Err(change_refused(
                AgentQueueItemChangeRefusedReason::CompactionItem,
                &format!(
                    "Queue item {} is a queued compaction, which carries no words to edit",
                    replaces.id
                ),
            )
            .into()),
            (
                QueueItemBody::PlanMessage {
                    plan_message, text, ..
                },
                RecordedQueueItemState::NotDelivered { .. },
            ) => {
                if message.body.content.as_str() != plan_message.kind.label() {
                    return Err(not_own_words_refusal(replaces.id).into());
                }
                let members = message_extras(&message.body);
                if !members.is_empty() {
                    return Err(retry_extras_refusal(
                        replaces.id,
                        RetryItemKind::PlanMessage,
                        &members,
                    )
                    .into());
                }
                let item = QueueSendItem::PlanMessage {
                    verdict: None,
                    item_id: message.item_id,
                    plan_message: plan_message.clone(),
                    text: text.clone(),
                    device_id,
                    client_idempotency_key: message.client_idempotency_key,
                    provider_account_id: message.provider_account_id,
                    run_config: message.run_config,
                };
                self.send(hold, item, Some(SendTarget::Retry(Box::new(replaces))))
                    .await
            }
            (QueueItemBody::PlanMessage { .. }, RecordedQueueItemState::Queued) => {
                Err(change_refused(
                    AgentQueueItemChangeRefusedReason::PlanMessage,
                    &format!(
                        "Queue item {} is a queued plan message, which carries no words to edit",
                        replaces.id
                    ),
                )
                .into())
            }
            (QueueItemBody::Message(replaced), RecordedQueueItemState::NotDelivered { .. }) => {
                if message.body.content != replaced.content {
                    return Err(not_own_words_refusal(replaces.id).into());
                }
                // Its question was marked answered by the first send's row, so the new row marks
                // it no second time.
                let body = QueueMessageBody {
                    answers_question_id: None,
                    followup: message.body.followup.clone(),
                    ..replaced.clone()
                };
                let message = QueueSendMessage { body, ..message };
                let item = QueueSendItem::Message { message, device_id };
                self.send(hold, item, Some(SendTarget::Retry(Box::new(replaces))))
                    .await
            }
            (QueueItemBody::Message(_), RecordedQueueItemState::Queued) => {
                if !replaces.goes_to_lead() {
                    return Err(run_changed(session_id).into());
                }
                // An edit goes into its message's run; a waiting message the daemon wrote for no
                // run has none.
                let run_id = replaces
                    .target_run_id
                    .ok_or_else(|| queue_item_not_found(replaces_queue_item_id))?;
                let mentions = message.mentions.clone();
                let item = QueueSendItem::Message { message, device_id };
                let attachments = self.read_attachments(session_id, &item).await?;
                let item = new_item(session_id, &item, run_id, Some(replaces.id), false);
                let edited = self
                    .edit(hold, &replaces, item, attachments, mentions)
                    .await;
                // What was taken back goes again, edited or not.
                self.deps.lifecycle.hand_or_continue(hold, run_id).await?;
                Ok(WrittenSend {
                    item: edited?,
                    resumes: None,
                })
            }
            (
                QueueItemBody::Message(_)
                | QueueItemBody::Review { .. }
                | QueueItemBody::Compaction {}
                | QueueItemBody::PlanMessage { .. },
                RecordedQueueItemState::Admitted
                | RecordedQueueItemState::Superseded
                | RecordedQueueItemState::Canceled
                | RecordedQueueItemState::HandedBack { .. },
            ) => Err(left_queue_refusal(&replaces).into()),
        }
    }

    /// Writes words for a specific helper. An edit stays in its position and a retry can only
    /// repeat that helper's own undelivered message. The caller starts a newly queued run.
    pub(crate) async fn send_child(
        &self,
        hold: &KeyHold<'_, SessionId>,
        mut item: NewQueueItem,
        replaces: Option<QueueItemId>,
        route: SendRoute,
        release: Option<LimitRelease>,
    ) -> Result<QueueItemRecord, QueueError> {
        let session_id = *hold.key();
        let run_id = item.target_run_id;
        let retries = if let Some(id) = replaces {
            let old = self
                .replacement_target(session_id, id, item.child_handle.clone())
                .await?;
            match old.state {
                RecordedQueueItemState::Queued if old.target_run_id == Some(run_id) => {
                    if let (QueueItemBody::Message(edited), Some(original)) =
                        (&mut item.body, old.body.as_message())
                    {
                        edited.bridge_task.clone_from(&original.bridge_task);
                    }
                    item.replaces_queue_item_id = Some(id);
                    let edited = self.edit(hold, &old, item, Vec::new(), Vec::new()).await;
                    self.deps.lifecycle.hand_or_continue(hold, run_id).await?;
                    return edited;
                }
                RecordedQueueItemState::NotDelivered { .. } => {
                    if old.body.as_message().map(|body| &body.content)
                        != item.body.as_message().map(|body| &body.content)
                    {
                        return Err(not_own_words_refusal(id).into());
                    }
                    Some(old)
                }
                RecordedQueueItemState::Queued
                | RecordedQueueItemState::Admitted
                | RecordedQueueItemState::Superseded
                | RecordedQueueItemState::Canceled
                | RecordedQueueItemState::HandedBack { .. } => {
                    return Err(left_queue_refusal(&old).into());
                }
            }
        } else {
            None
        };
        let send = RecordedSend {
            first_send: None,
            release,
            verdict: None,
            mentions: Vec::new(),
            spend_limit: if item.device_id.is_some() {
                self.deps.admission.reached_limit(session_id).await?
            } else {
                None
            },
            item,
            route,
            retries,
            attachments: Vec::new(),
        };
        match self.record(send).await {
            Ok(recorded) => Ok(recorded),
            Err(SendFailure::RouteChanged | SendFailure::RetryChanged) => {
                Err(run_changed(session_id).into())
            }
            Err(SendFailure::Error(error)) => Err(*error),
        }
    }

    // An edit: the message takes the waiting one's place, which reads `superseded`. A provider that
    // holds handed messages gives back the old one and every one after it first, and they go again
    // in order after.
    async fn edit(
        &self,
        hold: &KeyHold<'_, SessionId>,
        replaces: &QueueItemRecord,
        item: NewQueueItem,
        attachments: Vec<MessageAttachmentSummary>,
        mentions: Vec<SessionMention>,
    ) -> Result<QueueItemRecord, QueueError> {
        let run_id = item.target_run_id;
        if self.deps.delivery.is_reserved(replaces) {
            return Err(unreturned_refusal(replaces.id, UnreturnedReason::Taken).into());
        }
        let mut taken_back = vec![replaces.clone()];
        taken_back.extend(
            self.read_waiting(run_id)
                .await?
                .into_iter()
                .filter(|item| item.id != replaces.id && item.position > replaces.position),
        );
        let withdrawal = self
            .deps
            .delivery
            .take_back(hold, &taken_back, None)
            .await?
            .get(&replaces.id)
            .copied()
            .unwrap_or(QueueWithdrawal::Unreturned(UnreturnedReason::Taken));
        if let QueueWithdrawal::Unreturned(reason) = withdrawal {
            return Err(unreturned_refusal(replaces.id, reason).into());
        }
        let send = RecordedSend {
            first_send: None,
            release: None,
            verdict: None,
            mentions,
            spend_limit: self.deps.admission.reached_limit(*hold.key()).await?,
            item,
            route: SendRoute::Edit {
                replaces: Box::new(replaces.clone()),
            },
            retries: None,
            attachments,
        };
        match self.record(send).await {
            Ok(recorded) => Ok(recorded),
            Err(SendFailure::RouteChanged | SendFailure::RetryChanged) => Err(change_refused(
                AgentQueueItemChangeRefusedReason::AlreadyTaken,
                &format!("Queue item {} has left the queue", replaces.id),
            )
            .into()),
            Err(SendFailure::Error(error)) => Err(*error),
        }
    }

    // Writes a send: a session that stopped taking messages is refused as its state says, a key
    // spent meanwhile answers what it saved, and a store that cannot keep it refuses as
    // unavailable.
    async fn record(&self, send: RecordedSend) -> Result<QueueItemRecord, SendFailure> {
        let session_id = send.item.session_id;
        let key = send.item.client_idempotency_key.clone();
        let from_device = send.item.device_id.is_some();
        let child = send.item.child_handle.clone();
        let retry = send.retries.as_ref().map(|item| item.id);
        let write = self.deps.recorder.record_send(send);
        let result = if let Some(id) = retry {
            self.deps
                .delivery
                .change_undelivered(session_id, id, write)
                .await
                .ok_or_else(|| {
                    SendFailure::Error(Box::new(
                        unreturned_refusal(id, UnreturnedReason::Taken).into(),
                    ))
                })?
        } else {
            write.await
        };
        match result {
            Ok(recorded) => Ok(recorded),
            Err(RecordSendError::Refused(SendRefusal::RouteChanged)) => {
                Err(SendFailure::RouteChanged)
            }
            Err(RecordSendError::Refused(SendRefusal::RetryChanged)) => {
                Err(SendFailure::RetryChanged)
            }
            Err(RecordSendError::Refused(SendRefusal::DestinationChanged)) => Err(
                SendFailure::Error(Box::new(PermissionCheck::expired().into())),
            ),
            Err(RecordSendError::Refused(SendRefusal::SessionClosed)) => Err(SendFailure::Error(
                Box::new(self.refuse_closed_session(session_id).await),
            )),
            Err(RecordSendError::Refused(SendRefusal::KeySpent)) => {
                // Only a send under a key conflicts with another.
                let saved = self
                    .deps
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        let items = QueueItemReader::new(reader);
                        Ok::<_, QueueError>(
                            key.as_ref()
                                .map(|key| items.get_by_idempotency_key(&session_id, key))
                                .transpose()?
                                .flatten(),
                        )
                    })
                    .await
                    .map_err(|error| SendFailure::Error(Box::new(error)))?;
                // A deduplication key never authorizes a different queue or sender.
                if let Some(item) = &saved
                    && (item.child_handle != child || item.device_id.is_some() != from_device)
                {
                    return Err(SendFailure::Error(Box::new(
                        queue_item_not_found(item.id).into(),
                    )));
                }
                saved.ok_or_else(|| {
                    SendFailure::Error(Box::new(persistence_unavailable(None).into()))
                })
            }
            Err(RecordSendError::Record(error)) => Err(SendFailure::Error(Box::new(
                persistence_unavailable(Some(error)).into(),
            ))),
        }
    }

    // The refusal of a session that no longer takes messages, by the state it reads now.
    async fn refuse_closed_session(&self, session_id: SessionId) -> QueueError {
        let state = read_session_state_through::<QueueError>(&self.deps.pool, session_id).await;
        match state {
            Ok(Some(state)) => match refuse_unchangeable_session(&session_id, state) {
                Err(refusal) => refusal.into(),
                // It took messages again by the read: the send raced its state, as a moved lead
                // run does.
                Ok(()) => run_changed(session_id).into(),
            },
            Ok(None) => session_not_found(&session_id).into(),
            Err(error) => error,
        }
    }

    // The session's live lead run, else its current lead run when that one rests interrupted.
    async fn read_lead_runs(
        &self,
        session_id: SessionId,
    ) -> Result<(Option<RunId>, Option<RunId>), QueueError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                lead_runs(reader, session_id)
            })
            .await
    }

    async fn read_attachments(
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

    async fn replacement_target(
        &self,
        session_id: SessionId,
        id: QueueItemId,
        handle: Option<ChildHandle>,
    ) -> Result<QueueItemRecord, QueueError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    QueueItemReader::new(reader).get_in_queue(&id, handle.as_ref())?,
                )
            })
            .await?
            .filter(|item| item.session_id == session_id)
            .ok_or_else(|| queue_item_not_found(id).into())
    }

    async fn read_waiting(&self, run_id: RunId) -> Result<Vec<QueueItemRecord>, QueueError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(QueueItemReader::new(reader).public_waiting_for_run(&run_id)?)
            })
            .await
    }
}

/// One routing decision for admission and the final queue write.
pub(crate) fn lead_runs(
    reader: &rusqlite::Connection,
    session_id: SessionId,
) -> Result<(Option<RunId>, Option<RunId>), QueueError> {
    let items = QueueItemReader::new(reader);
    if let Some(live_run_id) = items.read_live_lead_run(&session_id)? {
        return Ok((Some(live_run_id), None));
    }
    let interrupted = items
        .read_current_lead_run(&session_id)?
        .filter(|current| current.state == RunState::Interrupted)
        .map(|current| current.run_id);
    Ok((None, interrupted))
}

// The members of `body` only a person's message takes, by their wire names: its files, skills,
// answered question and speed.
fn message_extras(body: &QueueMessageBody) -> Vec<&'static str> {
    [
        ("attachments", body.attachments.is_some()),
        ("skills", body.skills.is_some()),
        ("answersQuestionId", body.answers_question_id.is_some()),
        ("outputSpeedForTurn", body.output_speed_for_turn.is_some()),
    ]
    .into_iter()
    .filter_map(|(member, is_carried)| is_carried.then_some(member))
    .collect()
}

/// The refusal of a retry of `queue_item_id`, read not delivered, in other words than its own.
fn not_own_words_refusal(queue_item_id: QueueItemId) -> DomainError {
    change_refused(
        AgentQueueItemChangeRefusedReason::NotDelivered,
        &format!(
            "Queue item {queue_item_id} reads not delivered; only its own words can be sent again"
        ),
    )
}

/// The intended run or payer moved before this send could commit.
pub(crate) fn run_changed(session_id: SessionId) -> DomainError {
    DomainError::new(
        "The target run changed while the message was queued. Nothing was queued.",
        RefusalCode::AgentQueueItemRunChanged,
    )
    .with_detail(json!({ "sessionId": session_id }))
}

// The refusal of a send the store could not keep, with its cause where one is known.
fn persistence_unavailable(cause: Option<QueueRecordError>) -> DomainError {
    let refusal = DomainError::new(
        "The queue could not store the message; nothing was queued",
        RefusalCode::AgentQueueItemPersistenceUnavailable,
    );
    refusal.with_optional_source(cause.map(Into::into))
}

/// A person continuing a run with no waiting message sends this instruction.
pub(crate) fn continue_words() -> MessageContent {
    MessageContent::new("Continue".to_owned()).expect("a continuation fits a message")
}
