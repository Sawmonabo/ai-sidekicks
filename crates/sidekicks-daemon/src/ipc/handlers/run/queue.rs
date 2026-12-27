//! `agent.queueItem.*`: a person's send to a session's lead and the list, removal and reorder of
//! the messages waiting, and the stream of a queue's changes. A send records the device the call
//! came from. The stream follows from after the cursor a returning screen names, replaying each
//! item changed past it and then every item still waiting, or else from the session's newest event;
//! it reads each frame from the store at its cursor once its lane has credit, so nothing is
//! dropped, and reads the files of every message in the frame in one call. A session the daemon
//! does not hold or a cursor it cannot read is refused before anything opens, and a read that fails
//! later ends the subscription with the failure.

use std::convert::Infallible;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::run::control::{
    AgentChildRunSteer, AgentQueueItemCancel, AgentQueueItemCreate, AgentQueueItemList,
    AgentQueueItemReceipt, AgentQueueItemReceiptRequest, AgentQueueItemReceiptResponse,
    AgentQueueItemReorder, AgentQueueItemSubscribe,
};
use sidekicks_contracts::run::queue::summary::{
    AgentQueueItemSubscribeRequest, RunQueueStreamFrame,
};
use sidekicks_contracts::run::queue::{AgentQueueItemCreateResponse, QueueItemId};
use sidekicks_contracts::session::event_cursor::decode_event_cursor;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{ChangeRecord, DistanceRead, Feed, RecordPage};
use sidekicks_ipc::stream::frame_batcher::{ChangeFeed, FrameRead};
use sidekicks_provider::driver::attachments::{AttachmentReadError, AttachmentResolver};
use sidekicks_provider::driver::session_messages::SessionMessageSent;
use sidekicks_queue::admission::QueueAdmission;
use sidekicks_queue::changes::{
    QueueChange, QueueChangeCursor, QueueChangeReadError, QueueChangeSignals, QueueKey,
    compose_queue_changes, read_current_queue_cursor, read_queue_changes_after,
};
use sidekicks_queue::service::RunQueue;
use sidekicks_session::queue_store::summary::QueueItemSummaryReadError;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::log_service::{EventLogService, FollowStart};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionLogReadError};
use tokio::sync::watch;

use crate::orchestration::session_messages::SessionMessageService;

/// What the queue methods act through.
pub(crate) struct RunQueueMethods {
    /// Messages explicitly addressed to another session.
    pub(crate) messages: Arc<SessionMessageService>,
    /// The run queue.
    pub(crate) queue: Arc<RunQueue>,
    /// The session log, which checks where a stream starts.
    pub(crate) log: Arc<EventLogService>,
    /// The read pool a stream's pages are read through.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The queues' change signals, which wake a stream.
    pub(crate) signals: Arc<QueueChangeSignals>,
    /// Where each damaged session's log stops being readable.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// Reads the files of a stream page's messages.
    pub(crate) attachments: Arc<dyn AttachmentResolver>,
}

/// Why a page of a queue's stream could not be read.
#[derive(Debug, thiserror::Error)]
enum QueueStreamError {
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The read itself failed.
    #[error(transparent)]
    Read(#[from] QueueChangeReadError),
    /// The session's newest sequence could not be read.
    #[error(transparent)]
    Log(#[from] SessionLogReadError),
    /// The page's items could not be read as their rows, with their messages' files.
    #[error(transparent)]
    Summaries(#[from] QueueItemSummaryReadError),
}

/// One queue's changes as its stream reads them.
struct QueueRecord {
    pool: Arc<DatabaseReadPool>,
    signals: Arc<QueueChangeSignals>,
    read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    attachments: Arc<dyn AttachmentResolver>,
    // Reads which held compactions run now.
    admission: Arc<QueueAdmission>,
    queue: QueueKey,
    change_count: watch::Receiver<u64>,
}

/// Registers `agent.queueItem.create`, `.receipt`, `.list`, `.cancel`, `.reorder` and `.subscribe` over
/// `methods`. Fails the start when one is already registered.
pub(crate) fn register_run_queue(
    registry: &mut MethodRegistryBuilder,
    methods: &RunQueueMethods,
) -> Result<(), RegistrationError> {
    let queue = Arc::clone(&methods.queue);
    let messages = Arc::clone(&methods.messages);
    registry.register_ordered::<AgentChildRunSteer, _, _, _>(
        move |context, request| {
            let queue = Arc::clone(&queue);
            let device = context.calling_device(AgentChildRunSteer::DESCRIPTOR.method)?;
            let request = request.clone();
            let id = submission_id(&request.client_idempotency_key);
            Ok(ordered_send(Arc::clone(&messages), id, async move {
                Ok(queue.steer_child(request, device).await?)
            }))
        },
        std::convert::identity,
    )?;
    let queue = Arc::clone(&methods.queue);
    let messages = Arc::clone(&methods.messages);
    registry.register_ordered::<AgentQueueItemCreate, _, _, _>(
        move |context, request| {
            let queue = Arc::clone(&queue);
            let messages = Arc::clone(&messages);
            let device_id = context.calling_device(AgentQueueItemCreate::DESCRIPTOR.method)?;
            let request = request.clone();
            let id = submission_id(&request.client_idempotency_key);
            Ok(ordered_send(Arc::clone(&messages), id, async move {
                if let Some(target) = request.to {
                    return messages
                        .send_composed(request, target, id, device_id, &queue)
                        .await;
                }
                Ok(queue.create(request, device_id).await?)
            }))
        },
        std::convert::identity,
    )?;
    let queue = Arc::clone(&methods.queue);
    let messages = Arc::clone(&methods.messages);
    registry.register::<AgentQueueItemReceipt, _>(move |request, context: HandlerContext| {
        let queue = Arc::clone(&queue);
        let messages = Arc::clone(&messages);
        async move {
            let device = context.calling_device(AgentQueueItemReceipt::DESCRIPTOR.method)?;
            let id = submission_id(match &request {
                AgentQueueItemReceiptRequest::Message { request } => {
                    &request.client_idempotency_key
                }
                AgentQueueItemReceiptRequest::Steer { request } => &request.client_idempotency_key,
            });
            let _submission = messages.submissions.acquire(id).await;
            let queue_item_id = match request {
                AgentQueueItemReceiptRequest::Steer { request } => {
                    queue.steer_receipt(&request, &device).await?
                }
                AgentQueueItemReceiptRequest::Message { request } => {
                    if let Some(target) = request.to {
                        let digest = RunQueue::addressed_digest(&request, &device);
                        let prior = messages
                            .composed_receipt(&request, target, id, digest.as_str())
                            .await?;
                        match prior {
                            Some((_, SessionMessageSent::Sent | SessionMessageSent::Queued)) => {
                                Some(id)
                            }
                            Some((_, SessionMessageSent::Refused { .. })) | None => None,
                        }
                    } else {
                        queue.message_receipt(&request, &device).await?
                    }
                }
            };
            Ok(AgentQueueItemReceiptResponse { queue_item_id })
        }
        .boxed()
    })?;
    let queue = Arc::clone(&methods.queue);
    registry.register::<AgentQueueItemList, _>(move |request, _context: HandlerContext| {
        let queue = Arc::clone(&queue);
        async move { Ok(queue.list(request).await?) }.boxed()
    })?;
    let queue = Arc::clone(&methods.queue);
    registry.register::<AgentQueueItemCancel, _>(move |request, _context: HandlerContext| {
        let queue = Arc::clone(&queue);
        async move { Ok(queue.cancel(request).await?) }.boxed()
    })?;
    let queue = Arc::clone(&methods.queue);
    registry.register::<AgentQueueItemReorder, _>(move |request, _context: HandlerContext| {
        let queue = Arc::clone(&queue);
        async move { Ok(queue.reorder(request).await?) }.boxed()
    })?;
    let log = Arc::clone(&methods.log);
    let pool = Arc::clone(&methods.pool);
    let signals = Arc::clone(&methods.signals);
    let read_damaged_from_sequence = Arc::clone(&methods.read_damaged_from_sequence);
    let attachments = Arc::clone(&methods.attachments);
    let admission = methods.queue.admission();
    registry.register_subscription::<AgentQueueItemSubscribe, _>(
        move |request: AgentQueueItemSubscribeRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let queue = QueueKey {
                session_id: request.session_id,
                child_handle: request.child_handle,
            };
            // Taken before the start is read, so a change from then on wakes the stream.
            let change_count = signals.change_count(&queue);
            let record = QueueRecord {
                pool: Arc::clone(&pool),
                signals: Arc::clone(&signals),
                read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
                attachments: Arc::clone(&attachments),
                admission: Arc::clone(&admission),
                queue,
                change_count,
            };
            let log = Arc::clone(&log);
            async move {
                let start = request
                    .after_cursor
                    .map_or(FollowStart::Newest, FollowStart::After);
                let is_catching_up = matches!(start, FollowStart::After(_));
                // Refuses a session the daemon does not hold and a cursor it cannot read.
                let followed = log
                    .read_follow_start(record.queue.session_id, start)
                    .await?;
                let cursor = if is_catching_up {
                    let sequence = decode_event_cursor(&followed)
                        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                    QueueChangeCursor::after(sequence)
                } else {
                    record.read_current_cursor().await.map_err(internal)?
                };
                let feed: Box<dyn Feed<Emission = RunQueueStreamFrame>> =
                    Box::new(ChangeFeed::open(Arc::new(record), cursor, frame_of).await?);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

fn submission_id(key: &ClientUuid) -> QueueItemId {
    QueueItemId::new(key.as_str()).expect("a client UUID is a queue item id")
}

// Join the key's FIFO at dispatch, before the gateway can admit a receipt read. The yield
// keeps the actual work on the mutation task, which runs to completion after disconnection.
fn ordered_send(
    messages: Arc<SessionMessageService>,
    id: QueueItemId,
    send: impl Future<Output = Result<AgentQueueItemCreateResponse, HandlerError>> + Send + 'static,
) -> BoxFuture<'static, Result<AgentQueueItemCreateResponse, HandlerError>> {
    let mut ordered = async move {
        let _submission = messages.submissions.acquire(id).await;
        tokio::task::yield_now().await;
        send.await
    }
    .boxed();
    let started = tokio::task::unconstrained(ordered.as_mut()).now_or_never();
    started.map_or(ordered, |answer| futures::future::ready(answer).boxed())
}

impl QueueRecord {
    // The cursor a stream with no catch-up cursor starts at, following from now.
    async fn read_current_cursor(&self) -> Result<QueueChangeCursor, QueueStreamError> {
        let signals = Arc::clone(&self.signals);
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        let queue = self.queue.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueStreamError>(read_current_queue_cursor(
                    reader,
                    read_damaged_from_sequence.as_ref(),
                    &signals,
                    &queue,
                )?)
            })
            .await
    }
}

impl ChangeRecord for QueueRecord {
    type Cursor = QueueChangeCursor;
    type Change = QueueChange;
    type Error = QueueStreamError;
    // A queue is a list as it now stands, so its stream sends every change and is never moved.
    type Head = Infallible;

    fn read_after(
        &self,
        cursor: &QueueChangeCursor,
        max: usize,
    ) -> BoxFuture<'_, Result<RecordPage<QueueChangeCursor, QueueChange>, QueueStreamError>> {
        let cursor = cursor.clone();
        let signals = Arc::clone(&self.signals);
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        let queue = self.queue.clone();
        let session_id = queue.session_id;
        async move {
            let rows = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueStreamError>(read_queue_changes_after(
                        reader,
                        read_damaged_from_sequence.as_ref(),
                        &signals,
                        &queue,
                        &cursor,
                        max,
                    )?)
                })
                .await?;
            // The queue's read is cut by its count alone.
            let is_cut_short = rows.len() == max;
            let compacting = self.admission.compacting_items();
            let changes =
                compose_queue_changes(self.attachments.as_ref(), &session_id, rows, &compacting)
                    .await?;
            Ok(RecordPage {
                read_through: changes.last().map(|change| change.resume_cursor.clone()),
                is_cut_short,
                changes,
            })
        }
        .boxed()
    }

    fn read_distance(
        &self,
        _cursor: &QueueChangeCursor,
        _max_events: usize,
    ) -> DistanceRead<'_, Infallible, QueueStreamError> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn cursor_at(head: &Infallible) -> QueueChangeCursor {
        match *head {}
    }

    fn change_count(&self) -> watch::Receiver<u64> {
        self.change_count.clone()
    }

    fn is_store_closed(error: &QueueStreamError) -> bool {
        match error {
            QueueStreamError::Pool(DatabaseReadError::Closed)
            | QueueStreamError::Summaries(QueueItemSummaryReadError(
                AttachmentReadError::StoreClosed,
            )) => true,
            QueueStreamError::Pool(DatabaseReadError::Open(_) | DatabaseReadError::Join(_))
            | QueueStreamError::Summaries(QueueItemSummaryReadError(
                AttachmentReadError::Failed(_),
            ))
            | QueueStreamError::Read(_)
            | QueueStreamError::Log(_) => false,
        }
    }
}

// A frame of the changes as the stream sends them, each without its resume cursor.
fn frame_of(read: FrameRead<QueueChange, Infallible>) -> RunQueueStreamFrame {
    let changes = match read {
        FrameRead::Changes(changes) => changes,
        FrameRead::Behind(head) => match head {},
    };
    let changes = changes
        .into_vec()
        .into_iter()
        .map(|change| change.stream_change)
        .collect();
    RunQueueStreamFrame {
        changes: BoundedVec::new(changes).expect("the frame keeps the count it was cut at"),
    }
}

fn internal(error: QueueStreamError) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
