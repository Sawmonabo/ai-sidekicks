//! Queue rows and events commit together before the queue signals a change. A send includes
//! its transcript entry, any new run and the supersession of any item it edits or retries.

use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::orchestration::{AgentRunRejectedPayload, OrchestrationRunConfig};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::moved::UserMessageMovedPayload;
use sidekicks_contracts::run::queue::summary::LeadTurnRetry;
use sidekicks_contracts::run::queue::{
    AgentQueueItemAdmittedPayload, AgentQueueItemAdmittedState, AgentQueueItemCanceledPayload,
    AgentQueueItemCanceledState, AgentQueueItemCreatedPayload, AgentQueueItemNotDeliveredPayload,
    AgentQueueItemNotDeliveredState, AgentQueueItemSupersededPayload,
    AgentQueueItemSupersededState, FirstSendDestination, MessageContent, MessageText, PlanMessage,
    QueueItemId, QueueItemQueuedState, UserMessageSentPayload,
};
use sidekicks_contracts::run::queued::{
    AgentRunQueuedNewState, AgentRunQueuedPayload, ChildRunProvenance, RunQueuedSessionAgentPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DEVICE_ID_MAX_LEN;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_session::auto_title::{AttachmentKind, message_first_words};
use sidekicks_session::messaging::exchanges::composer_statements;
use sidekicks_session::queue_store::limits::LimitRelease;
use sidekicks_session::queue_store::staged_set::take_sent_attachments_statement;
use sidekicks_session::queue_store::{
    NewQueueItem, QueueItemBody, QueueItemExit, QueueItemOutcome, QueueItemRecord,
    admit_undelivered_statement, bridge, cancel_undelivered_statement, continue_waiting_statement,
    current_interrupted_lead_run_statement, insert_queue_item_statement, leave_queued_statement,
    no_live_lead_run_statement, placement_statements, retarget_statement, run_live_statement,
    session_takes_messages_statement, supersede_undelivered_statement,
};
use sidekicks_session::run::agent::{FirstSendAction, first_send_guard};
use sidekicks_session::run::projection::insert_queued_run_statement;
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;

use crate::changes::{QueueChangeSignals, QueueKey};
use crate::delivery::run_end::{handed_back_event, stop_message_ends};

/// Index of a send's session guard (the session takes messages), after its insert at 0.
pub(crate) const SEND_SESSION_GUARD_STATEMENT_INDEX: usize = 1;

/// The route guard checks the selected run or the waiting item being edited.
pub(crate) const SEND_GUARD_STATEMENT_INDEX: usize = 2;

/// Index of a retry's guard, spliced in right after the route's: the message it sends again still
/// reads not delivered.
pub(crate) const RETRY_GUARD_STATEMENT_INDEX: usize = 3;

// The insert is a send's first statement; a key already spent in the session fails there.
const INSERT_STATEMENT_INDEX: usize = 0;

// Every device id is non-blank, NUL-free text of at most this many code points, the rules of an
// event's actor, so it always reads as one.
const _: () = assert!(DEVICE_ID_MAX_LEN <= EVENT_FIELD_MAX_LEN);

/// Where one person's send goes: a run it starts, the live run it goes into, the interrupted run it
/// continues, or the place of the waiting item it edits, which goes into that item's run.
pub(crate) enum SendRoute {
    /// A run the send starts, queued in the same write.
    NewRun {
        /// The failure that still owns this retry as the new run is committed.
        retry_turn: Option<(LeadTurnRetry, Vec<WriteStatement>)>,
        /// The run's creation record.
        queued: AgentRunQueuedPayload,
    },
    /// The live run the send goes into.
    LiveRun,
    /// A direct native opening. Its queue id is the provider's physical input id.
    IdleHelper,
    /// A child held on its next steer.
    InterruptedChild,
    /// The interrupted lead run the send continues.
    InterruptedRun,
    /// The waiting item the send edits, which reads superseded in the same write.
    Edit {
        /// The waiting item whose place the edit takes.
        replaces: QueueItemId,
    },
}

/// The planning session's event and guarded write committed with a plan message.
pub type PlanVerdictWrite = (SessionEventDraft, SessionEventLinkage);

/// A queue insertion and the effects that commit with it.
pub(crate) struct RecordedSend {
    /// An edited send requires the matching cut and takes the first waiting position.
    pub(crate) is_resend: bool,
    /// The bridge caller must still own its action when the writer takes it.
    pub(crate) cancel_before_queue: Option<AppendCancellation>,
    /// The controls confirmed for the message that started the session.
    pub(crate) first_send: Option<FirstSendDestination>,
    /// A Continue spends its end's release in this same write.
    pub(crate) release: Option<LimitRelease>,
    /// The plan verdict to commit only if this send lands.
    pub(crate) verdict: Option<Box<PlanVerdictWrite>>,
    /// The row to insert.
    pub(crate) item: NewQueueItem,
    /// Where it goes.
    pub(crate) route: SendRoute,
    /// A held message carries its own spend notice in this same write.
    pub(crate) spend_limit: Option<sidekicks_contracts::session::cost::UsdMicros>,
    /// The not-delivered message a retry sends again.
    pub(crate) retries: Option<QueueItemId>,
    /// The files recorded on the message, in staging order.
    pub(crate) attachments: Vec<MessageAttachmentSummary>,
}

/// Which guard refused a send; nothing of it was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SendRefusal {
    /// The draft's lead, pending move, access or mode changed before enqueue.
    #[error("the first message's destination changed")]
    DestinationChanged,
    /// The send's key was already spent in the session.
    #[error("the send's key was already spent in the session")]
    KeySpent,
    /// The session no longer takes messages: it was closed or is being purged.
    #[error("the session no longer takes messages")]
    SessionClosed,
    /// The run or the item the send was routed by no longer reads as it did.
    #[error("the run or the item the send was routed by changed")]
    RouteChanged,
    /// The message a retry sends again no longer reads not delivered.
    #[error("the message a retry sends again no longer reads not delivered")]
    RetryChanged,
}

/// Why a send did not commit.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RecordSendError {
    /// A guard of the write refused it.
    #[error(transparent)]
    Refused(SendRefusal),
    /// The write failed otherwise.
    #[error("the send was not recorded")]
    Record(#[from] QueueRecordError),
}

/// Why a queue change was not recorded.
#[derive(Debug, thiserror::Error)]
pub enum QueueRecordError {
    /// An event of the write breaks a check of its type.
    #[error("a queue change's event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The append that carries the change was refused or not kept.
    #[error("a queue change's append was not kept")]
    Append(#[from] SessionEventAppendError),
    /// The write of a change no event records was refused or not kept.
    #[error("a queue change's write was not kept")]
    Write(#[from] WriteError),
    /// The stored types of a message of files alone's files could not be read.
    #[error("the stored types of a message's files could not be read")]
    Attachments(#[source] Box<dyn Error + Send + Sync>),
}

/// What the recorder writes and signals through.
pub(crate) struct QueueRecorderDeps {
    /// The event log every queue event is appended to.
    pub(crate) event_log: Arc<EventLogService>,
    /// The writer a change no event records goes through.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The queues' change signals, raised once a change commits.
    pub(crate) signals: Arc<QueueChangeSignals>,
}

/// Writes every queue change with its event, or with none where none records it, and raises each
/// queue it changed once the write commits.
pub(crate) struct QueueRecorder {
    appender: SessionEventAppender,
    writer: Arc<DatabaseWriter>,
    signals: Arc<QueueChangeSignals>,
    /// Called after a seed outcome commits so a pending withdrawal can check the result.
    pub(crate) seed_settled: PortRegistration<Box<dyn Fn(SessionId, QueueItemId) + Send + Sync>>,
}

/// Whether waiting items move to a live run or one resting interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetargetRun {
    /// A run that has not ended.
    Live(RunId),
    /// The session's current lead run, resting interrupted for a continue.
    Interrupted(RunId),
    /// An independent agent whose turn can continue.
    InterruptedChild(RunId),
}

impl QueueRecorder {
    /// A recorder over `deps`.
    pub(crate) fn new(deps: QueueRecorderDeps) -> Self {
        let QueueRecorderDeps {
            event_log,
            writer,
            signals,
        } = deps;
        Self {
            appender: SessionEventAppender::new(event_log, SESSION_EVENT_VERSION.clone()),
            writer,
            signals,
            seed_settled: PortRegistration::new("hand-off seed settlement"),
        }
    }

    /// Reserve every item in one physical write before exposing it to the provider.
    pub(crate) async fn record_dispatch(
        &self,
        statements: Vec<WriteStatement>,
    ) -> Result<(), QueueRecordError> {
        self.writer.write(statements).await?;
        Ok(())
    }

    /// A definitive admission refusal settles its limit release in the same write.
    pub(crate) async fn record_rejection(
        &self,
        rejected: AgentRunRejectedPayload,
        release: Option<&LimitRelease>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<(), QueueRecordError> {
        let draft = SessionEventDraft::of_session(
            rejected.session_id,
            &SessionEvent::AgentRunRejected(rejected),
        )
        .map_err(QueueRecordError::Draft)?;
        let linkage = SessionEventLinkage {
            cancel_before_queue,
            transactional_prelude: release.map(LimitRelease::consume).into_iter().collect(),
            ..SessionEventLinkage::default()
        };
        self.appender.append(draft, linkage).await?;
        Ok(())
    }

    /// Records `send` and returns the inserted row from the same transaction. Fails with
    /// [`RecordSendError::Refused`] naming the guard that refused it, writing nothing,
    /// and otherwise as [`QueueRecordError`] says.
    pub(crate) async fn record_send(
        &self,
        send: RecordedSend,
    ) -> Result<QueueItemRecord, RecordSendError> {
        let RecordedSend {
            is_resend,
            cancel_before_queue,
            first_send,
            release,
            verdict,
            spend_limit,
            item,
            route,
            retries,
            attachments,
        } = send;
        let (insert, shift) = if is_resend {
            let (insert, shift) = item.resend_statements();
            (insert, Some(shift))
        } else {
            (insert_queue_item_statement(&item), None)
        };
        let mut statements = vec![insert, session_takes_messages_statement(&item.session_id)];
        let mut preceding_events = Vec::new();
        let mut is_child = false;
        let edit_replaces = match route {
            SendRoute::NewRun { queued, retry_turn } => {
                is_child = queued.parent_run_id().is_some();
                if let Some((turn, guards)) = retry_turn {
                    statements.push(
                        sidekicks_session::queue_store::current_failed_lead_statement(
                            &item.session_id,
                            turn,
                        ),
                    );
                    statements.extend(guards);
                } else if !is_child {
                    statements.push(no_live_lead_run_statement(&item.session_id));
                }
                statements.push(insert_queued_run_statement(&queued));
                statements.extend(bridge::opening_statement(&queued, &item));
                preceding_events.push(
                    SessionEventDraft::of_session(
                        item.session_id,
                        &SessionEvent::AgentRunQueued(queued),
                    )
                    .map_err(QueueRecordError::Draft)?,
                );
                None
            }
            SendRoute::LiveRun | SendRoute::IdleHelper => {
                statements.push(run_live_statement(&item.target_run_id));
                if matches!(route, SendRoute::IdleHelper) {
                    // Recovery must recognize this possible write from the first
                    // instant the queue row is visible.
                    let unsent = sidekicks_session::queue_store::dispatch::Dispatch {
                        provider_id: None,
                        retry_used: None,
                    };
                    statements.push(unsent.change(item.session_id, item.id, item.id, None));
                }
                None
            }
            SendRoute::InterruptedChild => {
                statements.push(sidekicks_session::queue_store::interrupted_child_statement(
                    &item.target_run_id,
                ));
                None
            }
            SendRoute::InterruptedRun => {
                statements.push(current_interrupted_lead_run_statement(&item.target_run_id));
                if !matches!(item.body, QueueItemBody::Compaction {}) {
                    statements.push(continue_waiting_statement(item.target_run_id, item.id));
                }
                None
            }
            // An edit waits for the run its old item waited for; once that run ends, the run's
            // next start takes it with the rest.
            SendRoute::Edit { replaces } => {
                statements.push(leave_queued_statement(
                    &replaces,
                    &QueueItemExit::Superseded,
                    &item.now,
                ));
                Some(replaces)
            }
        };
        let is_retry = retries.is_some();
        if let Some(retried) = &retries {
            statements.insert(
                RETRY_GUARD_STATEMENT_INDEX,
                supersede_undelivered_statement(retried, &item.now),
            );
        }
        if let Some(release) = release {
            statements.push(release.consume());
        }
        let destination_guard = first_send.map(|expected| {
            let index = statements.len();
            statements.push(first_send_guard(
                &item.session_id,
                &expected,
                FirstSendAction::Enqueue,
            ));
            index
        });
        statements.extend(shift);
        statements.extend(take_sent_attachments_statement(&item));
        let created = SessionEvent::AgentQueueItemCreated(AgentQueueItemCreatedPayload {
            session_id: item.session_id,
            queue_item_id: item.id,
            state: QueueItemQueuedState::Value,
        });
        // The new item's creation, then the one it replaces superseded.
        let mut item_events = vec![
            SessionEventDraft::of_session(item.session_id, &created)
                .map_err(QueueRecordError::Draft)?,
        ];
        if let Some(replaced) = edit_replaces.or(retries) {
            let superseded =
                SessionEvent::AgentQueueItemSuperseded(AgentQueueItemSupersededPayload {
                    session_id: item.session_id,
                    queue_item_id: replaced,
                    state: AgentQueueItemSupersededState::Value,
                    replaced_by_queue_item_id: item.id,
                });
            item_events.push(
                SessionEventDraft::of_session(item.session_id, &superseded)
                    .map_err(QueueRecordError::Draft)?,
            );
        }
        let (draft, correlation_id) = match &item.body {
            QueueItemBody::Message(body) if item.device_id.is_some() => {
                statements.extend(composer_statements(
                    item.session_id,
                    body.mentions
                        .iter()
                        .map(|mention| mention.session_id)
                        .collect(),
                    item.now.as_str(),
                ));
                preceding_events.extend(item_events);
                let kinds: Vec<_> = attachments
                    .iter()
                    .map(|file| match file {
                        MessageAttachmentSummary::Stored(summary) => {
                            AttachmentKind::of_media_type(summary.mime_type.as_str())
                        }
                        MessageAttachmentSummary::Unresolved(_) => AttachmentKind::File,
                    })
                    .collect();
                let first_words = message_first_words(body.content.as_str(), &kinds);
                sent_message_draft(&item, body.content.clone(), first_words, None, attachments)?
            }
            // Only the queued opening carries provider instructions and the local transcript path.
            QueueItemBody::PlanMessage { plan_message, .. } => {
                preceding_events.extend(item_events);
                let words = plan_message.kind.label();
                sent_message_draft(
                    &item,
                    MessageText::new(words.to_owned()).expect("the plan label contains no NUL"),
                    message_first_words(words, &[]),
                    Some(plan_message.clone()),
                    Vec::new(),
                )?
            }
            // The daemon's own opening has no user message.
            QueueItemBody::Message(_)
            | QueueItemBody::Review { .. }
            | QueueItemBody::Compaction {} => {
                let last = item_events
                    .pop()
                    .expect("an item's events hold its creation");
                preceding_events.extend(item_events);
                (last, None)
            }
        };
        let linkage = SessionEventLinkage {
            correlation_id,
            cancel_before_queue,
            transactional_prelude: statements,
            preceding_events,
            ..SessionEventLinkage::default()
        };
        let mut appends = vec![(draft, linkage)];
        if let Some(verdict) = verdict {
            appends.push(*verdict);
        }
        if let Some(spend_limit_usd_micros) = spend_limit {
            let reached = SessionEventDraft::new(
                sidekicks_contracts::session::controls::events::SessionSpendLimitReachedPayload {
                    session_id: item.session_id,
                    spend_limit_usd_micros,
                },
                SessionEvent::SessionSpendLimitReached,
            )
            .map_err(QueueRecordError::Draft)?;
            appends.push((reached, SessionEventLinkage::default()));
        }
        let committed = self
            .appender
            .append_together(appends)
            .await
            .map_err(|error| {
                let refusal = error
                    .refused_statement_index()
                    .and_then(|index| send_refusal_at(index, is_retry, destination_guard));
                match refusal {
                    Some(refusal) => RecordSendError::Refused(refusal),
                    None => QueueRecordError::Append(error).into(),
                }
            })?;
        let item = item.committed(&committed[0].prelude_results[INSERT_STATEMENT_INDEX]);
        if let QueueItemBody::Message(message) = &item.body {
            for artifact in message.attachment_ids() {
                self.signals.unstaged(item.session_id, artifact);
            }
        }
        if !is_child || item.child_handle.is_some() {
            self.signals.raise_change(
                &QueueKey {
                    session_id: item.session_id,
                    child_handle: item.child_handle.clone(),
                },
                is_resend,
            );
        }
        Ok(item)
    }

    /// Moves `item` out of `queued` to `outcome` with its event in one write. Fails as
    /// [`QueueRecordError`] says, refused when the item has already left `queued`; nothing is
    /// written then.
    pub(crate) async fn record_outcome(
        &self,
        item: &QueueItemRecord,
        outcome: QueueItemOutcome,
        now: &WireInstant,
    ) -> Result<(), QueueRecordError> {
        let (draft, statement) = outcome_draft_of(item, &outcome, now)?;
        let mut drafts = vec![draft];
        let mut statements = vec![statement];
        if let QueueItemOutcome::Admitted { run_id } = outcome
            && item.target_run_id != Some(run_id)
        {
            // A provider-started turn can take a message queued for a different run.
            statements.insert(0, retarget_statement(item, &run_id, now));
            drafts.extend(moved_message_drafts(std::slice::from_ref(item), run_id)?);
        }
        self.append_all(drafts, statements).await?;
        self.raise_outcome(item, &outcome);
        Ok(())
    }

    /// Notify once after a standalone outcome or one committed with the run.
    pub(crate) fn raise_outcome(&self, item: &QueueItemRecord, outcome: &QueueItemOutcome) {
        if matches!(
            outcome,
            QueueItemOutcome::NotDelivered { .. } | QueueItemOutcome::HandedBack { .. }
        ) {
            self.raise_committed(std::slice::from_ref(item), false);
        } else {
            self.raise_queues(std::slice::from_ref(item), false);
        }
    }

    /// Returns the undelivered lead messages in queue order. The draft and the outcomes
    /// commit together or this fails without removing anything.
    pub(crate) async fn return_to_draft(
        &self,
        items: &[QueueItemRecord],
    ) -> Result<(), QueueRecordError> {
        self.record_ends(stop_message_ends(items, &WireInstant::now())?)
            .await?;
        self.raise_committed(items, false);
        Ok(())
    }

    /// Writes `ends`, queue items' moves (a waiting item's out of `queued`, a taken message's to
    /// `handedBack`) and their events, alone in one write. The last event is the write's own.
    /// Nothing is raised here, so the caller raises once it has settled the items.
    /// Fails as [`QueueRecordError`] says, refused when an item has left the state its move starts
    /// from and nothing is written.
    pub(crate) async fn record_ends(
        &self,
        ends: RunWriteCompanions,
    ) -> Result<(), QueueRecordError> {
        let RunWriteCompanions {
            statements,
            preceding_events,
            ..
        } = ends;
        // The ends written alone end at least one item.
        self.append_all(preceding_events, statements).await?;
        Ok(())
    }

    /// Admits `item`, which reads not delivered, into `run_id`, the run whose turn took it after
    /// all, with its event and, where that run is not the one it waited for, its move in one
    /// write. Fails as [`QueueRecordError`] says, refused when the item no longer reads not
    /// delivered; nothing is written then.
    pub(crate) async fn record_late_admission(
        &self,
        item: &QueueItemRecord,
        run_id: RunId,
        now: &WireInstant,
    ) -> Result<(), QueueRecordError> {
        let mut drafts = vec![SessionEventDraft::of_session(
            item.session_id,
            &admitted_event(item, run_id),
        )?];
        drafts.extend(moved_message_drafts(std::slice::from_ref(item), run_id)?);
        self.append_all(
            drafts,
            vec![admit_undelivered_statement(&item.id, &run_id, now)],
        )
        .await?;
        self.raise_queues(std::slice::from_ref(item), false);
        Ok(())
    }

    /// Cancel an undelivered item and commit any draft return with its event. A late admission
    /// or failed draft write prevents both changes.
    pub(crate) async fn record_undelivered_cancel(
        &self,
        item: &QueueItemRecord,
        now: &WireInstant,
        returned: Option<WriteStatement>,
    ) -> Result<(), QueueRecordError> {
        let draft = SessionEventDraft::of_session(item.session_id, &canceled_event(item))?;
        let mut statements = vec![cancel_undelivered_statement(&item.id, now)];
        statements.extend(returned);
        self.append_all(vec![draft], statements).await?;
        self.raise_queues(std::slice::from_ref(item), false);
        Ok(())
    }

    /// Queues the run `queued` for the session's waiting `items`, pointing each at it, in one
    /// write with the move of each message among them. Fails as [`QueueRecordError`] says,
    /// writing nothing when a new lead would overlap a live one or an item left the queue.
    pub(crate) async fn record_next_run(
        &self,
        queued: AgentRunQueuedPayload,
        items: &[QueueItemRecord],
        now: &WireInstant,
    ) -> Result<(), QueueRecordError> {
        let (session_id, run_id) = (queued.session_id(), queued.run_id());
        let mut statements = Vec::with_capacity(items.len() + 2);
        if queued.parent_run_id().is_none() {
            statements.push(no_live_lead_run_statement(&session_id));
        }
        statements.push(insert_queued_run_statement(&queued));
        statements.extend(
            items
                .iter()
                .map(|item| retarget_statement(item, &run_id, now)),
        );
        let mut drafts = vec![SessionEventDraft::of_session(
            session_id,
            &SessionEvent::AgentRunQueued(queued),
        )?];
        drafts.extend(moved_message_drafts(items, run_id)?);
        self.append_all(drafts, statements).await?;
        self.raise_committed(items, true);
        Ok(())
    }

    /// Points each of the waiting `items` at `run` in one write with the move of each message
    /// among them. Fails as [`QueueRecordError`] says, refused when the run no longer reads so or
    /// one of the items has left `queued`; nothing is written then.
    pub(crate) async fn record_retarget(
        &self,
        run: RetargetRun,
        items: &[QueueItemRecord],
        now: &WireInstant,
    ) -> Result<(), QueueRecordError> {
        let (guard, run_id) = match run {
            RetargetRun::Live(run_id) => (run_live_statement(&run_id), run_id),
            RetargetRun::Interrupted(run_id) => {
                (current_interrupted_lead_run_statement(&run_id), run_id)
            }
            RetargetRun::InterruptedChild(run_id) => (
                sidekicks_session::queue_store::interrupted_child_statement(&run_id),
                run_id,
            ),
        };
        let mut statements = vec![guard];
        statements.extend(
            items
                .iter()
                .map(|item| retarget_statement(item, &run_id, now)),
        );
        let drafts = moved_message_drafts(items, run_id)?;
        if drafts.is_empty() {
            self.writer.write(statements).await?;
        } else {
            self.append_all(drafts, statements).await?;
        }
        // The retarget moves each item's `updated_at`, which its summary carries.
        self.raise_committed(items, true);
        Ok(())
    }

    /// Puts the waiting items `ordered` in that order among the places they hold, in one write,
    /// which no event records; an item a `Send now` marked loses the mark when the order puts it
    /// after another, so it goes in its place. Fails as [`QueueRecordError`] says, refused when one
    /// of them has left `queued`; nothing is written then.
    pub(crate) async fn record_order(
        &self,
        ordered: &[QueueItemRecord],
        now: &WireInstant,
    ) -> Result<(), QueueRecordError> {
        self.writer
            .write(placement_statements(ordered, now))
            .await?;
        self.raise_committed(ordered, true);
        Ok(())
    }

    /// Raises the change of each queue `items` belong to, once per queue, after a write another
    /// made committed; `moves_order` as `raise_change` takes it.
    pub(crate) fn raise_committed(&self, items: &[QueueItemRecord], moves_order: bool) {
        self.raise_queues(items, moves_order);
        // An interrupt or a run end can settle a batch. These are the original
        // items, so only pass identity. The withdrawal reads the committed outcome.
        if !moves_order && let Some(notify) = self.seed_settled.port() {
            for item in items {
                if item.body.is_hand_off_seed() {
                    notify(item.session_id, item.id);
                }
            }
        }
    }

    fn raise_queues(&self, items: &[QueueItemRecord], moves_order: bool) {
        let queues: HashSet<QueueKey> = items
            .iter()
            .map(|item| QueueKey {
                session_id: item.session_id,
                child_handle: item.child_handle.clone(),
            })
            .collect();
        for queue in &queues {
            self.signals.raise_change(queue, moves_order);
        }
    }

    /// Appends the events in order after the statements in one write.
    pub(crate) async fn append_all(
        &self,
        mut drafts: Vec<SessionEventDraft>,
        statements: Vec<WriteStatement>,
    ) -> Result<(), SessionEventAppendError> {
        let draft = drafts.pop().expect("a write appends at least one event");
        self.appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude: statements,
                    preceding_events: drafts,
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(())
    }
}

impl QueueRecordError {
    /// Whether a guard of the write refused it: an item had left `queued`, or the run no longer
    /// reads as the write expected. Nothing was written.
    pub(crate) fn is_refused(&self) -> bool {
        match self {
            Self::Append(error) => error.refused_statement_index().is_some(),
            Self::Write(error) => error.refused_statement_index().is_some(),
            Self::Draft(_) | Self::Attachments(_) => false,
        }
    }
}

/// The event and the row move that take `item` out of `queued` to `outcome`, for a write another
/// makes (the interrupt's end write cancels through it). Fails as the draft fails.
pub(crate) fn outcome_draft_of(
    item: &QueueItemRecord,
    outcome: &QueueItemOutcome,
    now: &WireInstant,
) -> Result<(SessionEventDraft, WriteStatement), SessionEventDraftError> {
    let event = match outcome {
        QueueItemOutcome::Admitted { run_id } => admitted_event(item, *run_id),
        QueueItemOutcome::Canceled => canceled_event(item),
        QueueItemOutcome::NotDelivered { reason } => {
            SessionEvent::AgentQueueItemNotDelivered(AgentQueueItemNotDeliveredPayload {
                session_id: item.session_id,
                queue_item_id: item.id,
                state: AgentQueueItemNotDeliveredState::Value,
                not_delivered_reason: reason.clone(),
            })
        }
        QueueItemOutcome::HandedBack { reason } => handed_back_event(item, reason.clone()),
    };
    Ok((
        SessionEventDraft::of_session(item.session_id, &event)?,
        leave_queued_statement(&item.id, &QueueItemExit::Outcome(outcome.clone()), now),
    ))
}

/// The `agent.run.queued` record of the lead or bridge run `run_id`, run by `agent_id` on
/// `admitted_provider_account_id`'s account under `effective_run_config`'s limits, which a send
/// or an ended run's leftovers queue.
pub(crate) fn session_agent_queued(
    session_id: SessionId,
    run_id: RunId,
    agent_id: AgentId,
    parent_run_id: Option<RunId>,
    admitted_provider_account_id: ProviderAccountId,
    effective_run_config: Option<OrchestrationRunConfig>,
) -> AgentRunQueuedPayload {
    AgentRunQueuedPayload::SessionAgent(RunQueuedSessionAgentPayload {
        session_id,
        run_id,
        run_version: SafeInt::ZERO,
        new_state: AgentRunQueuedNewState::Value,
        agent_id,
        resolved_agent: None,
        provider_child: None,
        parent_run_id,
        reached_by: parent_run_id.map(|_| ChildRunProvenance::BridgeRun),
        effective_run_config,
        admitted_model_family: None,
        admitted_provider_account_id,
    })
}

// The `agent.queueItem.canceled` event of `item`.
fn canceled_event(item: &QueueItemRecord) -> SessionEvent {
    SessionEvent::AgentQueueItemCanceled(AgentQueueItemCanceledPayload {
        session_id: item.session_id,
        queue_item_id: item.id,
        state: AgentQueueItemCanceledState::Value,
    })
}

// The `user.message.moved` of each message among `items` that waited for another run than
// `run_id`, whose sent row goes with `run_id` from now on. A review or a compaction has no row.
fn moved_message_drafts(
    items: &[QueueItemRecord],
    run_id: RunId,
) -> Result<Vec<SessionEventDraft>, SessionEventDraftError> {
    items
        .iter()
        .filter(|item| {
            matches!(
                item.body,
                QueueItemBody::Message(_) | QueueItemBody::PlanMessage { .. }
            ) && item.target_run_id != Some(run_id)
                && item.child_handle.is_none()
        })
        .map(|item| {
            let moved = SessionEvent::UserMessageMoved(UserMessageMovedPayload {
                session_id: item.session_id,
                queue_item_id: item.id,
                run_id,
            });
            SessionEventDraft::of_session(item.session_id, &moved)
        })
        .collect()
}

// The `agent.queueItem.admitted` event of `item` taken by `run_id`.
fn admitted_event(item: &QueueItemRecord, run_id: RunId) -> SessionEvent {
    SessionEvent::AgentQueueItemAdmitted(AgentQueueItemAdmittedPayload {
        session_id: item.session_id,
        queue_item_id: item.id,
        state: AgentQueueItemAdmittedState::Value,
        run_id,
        child_run_id: item.relay().map(|relay| relay.child_run_id),
    })
}

// The `user.message.sent` of the words `message` that `item` sends, read as `first_words`, under
// its device, answering a question or carrying out `plan_message`, and the id the
// provider echoes it under.
fn sent_message_draft(
    item: &NewQueueItem,
    message: MessageText,
    first_words: MessageContent,
    plan_message: Option<PlanMessage>,
    attachments: Vec<MessageAttachmentSummary>,
) -> Result<(SessionEventDraft, Option<FreeFormText<EVENT_FIELD_MAX_LEN>>), QueueRecordError> {
    let device_id = item
        .device_id
        .clone()
        .expect("a message and a plan message name the device they are sent for");
    let body = item.body.as_message();
    let sent = UserMessageSentPayload {
        attachments,
        mentions: body.map_or_else(Vec::new, |body| body.mentions.clone()),
        file_mentions: body.map_or_else(Vec::new, |body| body.file_mentions.clone()),
        session_id: item.session_id,
        provider_prompt_digest: None,
        queue_item_id: Some(item.id),
        client_idempotency_key: item
            .body
            .client_send_key(item.client_idempotency_key.clone()),
        run_id: item.body.transcript_run_id(Some(item.target_run_id)),
        actor: FreeFormText::new(device_id.as_str().to_owned())
            .expect("a device id is non-blank, NUL-free text within an event field's cap"),
        device_id: Some(device_id),
        message,
        first_words,
        origin: None,
        answers_question_id: body.and_then(|body| body.answers_question_id),
        picked_labels: body.and_then(|body| body.picked_labels.clone()),
        answer_pages: None,
        plan_message,
        cloud_task: None,
    };
    let draft = SessionEventDraft::new(sent, SessionEvent::UserMessageSent)
        .map_err(QueueRecordError::Draft)?;
    // The provider echoes the message under its queue item's id, which folds into this row.
    let correlation_id = FreeFormText::new(item.id.to_string())
        .expect("a queue item id is a UUID, within an event field's cap");
    Ok((draft, Some(correlation_id)))
}

// The guard a send's refused statement is, by its index; `None` past the guards.
fn send_refusal_at(
    statement_index: usize,
    is_retry: bool,
    destination_guard: Option<usize>,
) -> Option<SendRefusal> {
    match statement_index {
        INSERT_STATEMENT_INDEX => Some(SendRefusal::KeySpent),
        SEND_SESSION_GUARD_STATEMENT_INDEX => Some(SendRefusal::SessionClosed),
        SEND_GUARD_STATEMENT_INDEX => Some(SendRefusal::RouteChanged),
        RETRY_GUARD_STATEMENT_INDEX if is_retry => Some(SendRefusal::RetryChanged),
        index if Some(index) == destination_guard => Some(SendRefusal::DestinationChanged),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
