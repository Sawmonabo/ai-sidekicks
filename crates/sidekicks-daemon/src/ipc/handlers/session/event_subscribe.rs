//! `session.event.subscribe`: a session's events, caught up from after `afterCursor` (from the
//! start of its log when absent) and then followed, in batched frames, each change carrying its
//! cursor and, for an event of a run, the run stamp its transcript row carries. Native task-list
//! calls are skipped as in a transcript window. The stream reads its first frame on entry
//! and each later one from the log at its cursor only once the subscription's lane has credit and
//! the connection has room, so the catch-up goes at the connection's pace and nothing is dropped;
//! a stream far behind the log's head is sent the head instead and follows on from it. A
//! session the daemon does not hold, a cursor it cannot read, or a first frame that cannot be read
//! is refused before anything opens, and a read that fails later ends the subscription with the
//! failure.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::session::directory::SessionEventSubscribe;
use sidekicks_contracts::session::event_cursor::{
    EventCursor, decode_event_cursor, encode_event_cursor,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{
    SessionEventSubscribeRequest, SessionStreamChange, SessionStreamFrame,
};
use sidekicks_contracts::transcript::content::TranscriptRowContent;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_ipc::stream::feed::{ChangeRecord, DistanceRead, Feed, RecordPage, RecordPageRead};
use sidekicks_ipc::stream::frame_batcher::{ChangeFeed, FrameRead};
use sidekicks_session::transcript::block_cut::{BlockParse, MARKDOWN_PARSE};
use sidekicks_session::transcript::incoming;
use sidekicks_session::transcript::stream_state::{
    StreamedPiece, TranscriptStreamState, load_piece_texts, read_streamed_pieces,
};
use sidekicks_session::transcript::task_list_call::is_task_list_call;
use sidekicks_session::transcript::turn_attribution::{
    RunTurnReads, SessionTurnAttribution, TurnAttributionError,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::events::log_service::{EventLogReadError, EventLogService, FollowStart};
use sidekicks_store::events::session::read::session_read_bound;
use tokio::sync::watch;

/// Why a page of a session's event stream could not be read.
#[derive(Debug, thiserror::Error)]
enum SessionEventStreamError {
    /// The log could not be read.
    #[error(transparent)]
    Log(#[from] EventLogReadError),
    /// An event of a run could not be attributed to its turn.
    #[error(transparent)]
    Attribution(#[from] TurnAttributionError),
    /// A read of the page's pieces, of a row met partway or of a child run's count failed.
    #[error("a read of a streamed page's pieces, a row or a child run's count failed")]
    Rows(#[from] rusqlite::Error),
}

/// One session's log as its event stream reads it, stamping each event of a run as its transcript
/// row is stamped, placing each piece of a reply or of reasoning in its row, and summarizing each
/// child run's events. A tool completion goes out once, whole: the parts its patched files are
/// stored in are no events, so the log's reads never hand them to the stream.
struct SessionEventRecord {
    log: Arc<EventLogService>,
    session_id: SessionId,
    /// The stream's attribution, fed every page in order; it holds one fold per run until the
    /// run's terminal event.
    attribution: Arc<Mutex<SessionTurnAttribution>>,
    /// The rows still taking pieces and the child runs the stream follows.
    rows: Arc<Mutex<TranscriptStreamState>>,
    /// The stored facts, texts included, of the events a size cut left for the next read, so a
    /// piece's text is loaded once however many frames its page takes.
    left_pieces: Arc<Mutex<HashMap<i64, StreamedPiece>>>,
    /// Task-list calls since the last delivered change, even across a page boundary.
    skipped: Arc<Mutex<u64>>,
    /// The parse the rows' cuts run, kept to start them afresh.
    parse: BlockParse,
    /// Where the last read ended, which the folds above follow; a read from anywhere else is a
    /// stream moved to the log's head.
    followed_through: Mutex<Option<EventCursor>>,
    /// The first page's head stays fixed while new live events arrive.
    catch_up: Mutex<CatchUp>,
}

/// One page of the stream's changes, read through its cursor.
struct SessionStreamPage {
    changes: Vec<SessionStreamChange>,
    read_through: Option<EventCursor>,
    is_cut_short: bool,
    head: Option<i64>,
}

enum CatchUp {
    AwaitingHead,
    Through(i64),
    Off,
}

/// The batcher skips empty pages. Preserve one boundary even on an otherwise empty page.
enum Delivery {
    Change(SessionStreamChange),
    CaughtUp(Option<SessionStreamChange>),
}

/// Registers `session.event.subscribe` over `log`. Refuses a session the daemon does not hold
/// `session.notFound` and a cursor it cannot read `session.event.cursorUnresolvable`, and fails the
/// call when its first page cannot be read, each opening nothing. Fails the start when the method
/// is already registered.
pub(crate) fn register_session_event_subscribe(
    registry: &mut MethodRegistryBuilder,
    log: Arc<EventLogService>,
) -> Result<(), RegistrationError> {
    registry.register_subscription::<SessionEventSubscribe, _>(
        move |request: SessionEventSubscribeRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let log = Arc::clone(&log);
            async move {
                let start = request
                    .after_cursor
                    .map_or(FollowStart::StartOfLog, FollowStart::After);
                let cursor = log.read_follow_start(request.session_id, start).await?;
                let record = Arc::new(SessionEventRecord::new(
                    log,
                    request.session_id,
                    MARKDOWN_PARSE,
                    request.report_catch_up.is_some(),
                ));
                let feed: Box<dyn Feed<Emission = SessionStreamFrame>> =
                    Box::new(ChangeFeed::open(record, cursor, frame_of).await?);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl SessionEventRecord {
    fn new(
        log: Arc<EventLogService>,
        session_id: SessionId,
        parse: BlockParse,
        report_catch_up: bool,
    ) -> Self {
        Self {
            log,
            session_id,
            attribution: Arc::new(Mutex::new(SessionTurnAttribution::new(session_id))),
            rows: Arc::new(Mutex::new(TranscriptStreamState::new(parse))),
            skipped: Arc::new(Mutex::new(0)),
            left_pieces: Arc::new(Mutex::new(HashMap::new())),
            parse,
            followed_through: Mutex::new(None),
            catch_up: Mutex::new(if report_catch_up {
                CatchUp::AwaitingHead
            } else {
                CatchUp::Off
            }),
        }
    }

    async fn read_changes(
        &self,
        cursor: &EventCursor,
        max: usize,
    ) -> Result<SessionStreamPage, SessionEventStreamError> {
        let attribution = Arc::clone(&self.attribution);
        let rows = Arc::clone(&self.rows);
        let skipped = Arc::clone(&self.skipped);
        let left_pieces = Arc::clone(&self.left_pieces);
        self.follow_from(cursor);
        let after_position = decode_event_cursor(cursor).map_err(EventLogReadError::from)?;
        let page = self
            .log
            .read_stream_page::<SessionStreamPage, SessionEventStreamError>(
                self.session_id,
                after_position,
                max,
                None,
                move |connection, read_damaged_from_sequence, mut page| {
                    let session_id = match page.events.first() {
                        Some(event) => event.session_id,
                        None => {
                            return Ok(SessionStreamPage {
                                head: page.head,
                                changes: Vec::new(),
                                read_through: None,
                                is_cut_short: false,
                            });
                        }
                    };
                    let read_bound =
                        session_read_bound(read_damaged_from_sequence, &session_id, None);
                    let sequences: Vec<i64> = page
                        .events
                        .iter()
                        .map(|event| i64::from(event.sequence))
                        .collect();
                    // Only this stream's reads take them, one at a time.
                    let mut left_pieces = lock(&left_pieces);
                    let mut stored = std::mem::take(&mut *left_pieces);
                    let unread: Vec<i64> = sequences
                        .iter()
                        .copied()
                        .filter(|sequence| !stored.contains_key(sequence))
                        .collect();
                    stored.extend(read_streamed_pieces(connection, &session_id, &unread)?);
                    let reads = RunTurnReads::new(connection, read_damaged_from_sequence);
                    let observed_at = WireInstant::now();
                    let mut attribution = lock(&attribution);
                    let mut rows = lock(&rows);
                    // A large piece's text is loaded only where its row's cut reads it.
                    let cut_texts: Vec<i64> = page
                        .events
                        .iter()
                        .filter(|event| {
                            stored.get(&i64::from(event.sequence)).is_some_and(|piece| {
                                piece.lacks_text() && rows.reads_text_of(event, piece)
                            })
                        })
                        .map(|event| i64::from(event.sequence))
                        .collect();
                    load_piece_texts(connection, &session_id, &mut stored, &cut_texts)?;
                    let contents: Vec<Option<TranscriptRowContent>> = page
                        .events
                        .iter()
                        .map(|event| {
                            stored
                                .get(&i64::from(event.sequence))
                                .and_then(|piece| piece.content_of(&event.payload))
                        })
                        .collect();
                    // Cut before any fold moves, so an event left for the next read is
                    // folded once.
                    let kept = count_changes_fitting_one_frame(
                        connection,
                        &mut page.events,
                        &contents,
                        &stored,
                    )?;
                    let is_cut_short = page.events.len() == max || kept < page.events.len();
                    let read_through =
                        encode_event_cursor(i64::from(page.events[kept - 1].sequence))
                            .map_err(EventLogReadError::from)?;
                    for event in &page.events[kept..] {
                        let sequence = i64::from(event.sequence);
                        if let Some(piece) = stored.remove(&sequence) {
                            left_pieces.insert(sequence, piece);
                        }
                    }
                    drop(left_pieces);
                    let mut skipped = lock(&skipped);
                    let mut changes = Vec::with_capacity(kept);
                    for (event, content) in page.events.into_iter().zip(contents).take(kept) {
                        // Every event read is folded once, a left-out one too, as the
                        // transcript's window folds the whole log.
                        let attributed = attribution.attribute(&reads, &event)?;
                        if is_task_list_call(&event) {
                            *skipped += 1;
                            continue;
                        }
                        let skipped_before = SafeInt::new(std::mem::take(&mut *skipped));
                        let cursor = encode_event_cursor(i64::from(event.sequence))
                            .map_err(EventLogReadError::from)?;
                        let Some(attributed) = attributed else {
                            changes.push(SessionStreamChange {
                                cursor,
                                event,
                                skipped_before,
                                content,
                                run_stamp: None,
                                piece: None,
                                child_run_summary: None,
                                ended_rows: None,
                            });
                            continue;
                        };
                        let run_id = attributed.stamp.run_id;
                        let stored = stored.get(&i64::from(event.sequence));
                        let (piece, content) = match (content, stored) {
                            (Some(content), Some(stored)) if stored.is_piece() => (
                                Some(rows.place_piece(
                                    connection, read_bound, &event, run_id, stored, content,
                                )?),
                                None,
                            ),
                            (whole, _) => (None, whole),
                        };
                        let child_run_summary = rows.child_run_summary(
                            connection,
                            read_bound,
                            &event,
                            run_id,
                            &observed_at,
                        )?;
                        let ended_rows = rows.forget_ended(&event, run_id);
                        changes.push(SessionStreamChange {
                            cursor,
                            event,
                            skipped_before,
                            content,
                            run_stamp: Some(attributed.stamp),
                            piece,
                            child_run_summary,
                            ended_rows,
                        });
                    }
                    Ok(SessionStreamPage {
                        head: page.head,
                        changes,
                        read_through: Some(read_through),
                        is_cut_short,
                    })
                },
            )
            .await?;
        *lock(&self.followed_through) =
            Some(page.read_through.clone().unwrap_or_else(|| cursor.clone()));
        Ok(page)
    }

    /// Starts the folds afresh when `cursor` is not where the last read ended, so a stream moved
    /// to the log's head meets its runs and rows partway, as a stream opened there does.
    fn follow_from(&self, cursor: &EventCursor) {
        let followed_through = lock(&self.followed_through);
        if followed_through
            .as_ref()
            .is_some_and(|followed_through| followed_through != cursor)
        {
            *lock(&self.attribution) = SessionTurnAttribution::new(self.session_id);
            *lock(&self.rows) = TranscriptStreamState::new(self.parse);
            lock(&self.left_pieces).clear();
            *lock(&self.skipped) = 0;
        }
    }
}

impl From<DatabaseReadError> for SessionEventStreamError {
    fn from(error: DatabaseReadError) -> Self {
        Self::Log(error.into())
    }
}

impl ChangeRecord for SessionEventRecord {
    type Cursor = EventCursor;
    type Change = Delivery;
    type Error = SessionEventStreamError;
    type Head = EventCursor;

    fn read_after(
        &self,
        cursor: &EventCursor,
        max: usize,
    ) -> RecordPageRead<'_, EventCursor, Delivery, SessionEventStreamError> {
        let cursor = cursor.clone();
        async move {
            let mut page = self.read_changes(&cursor, max).await?;
            let caught_up = lock(&self.catch_up).accept(&page)?;
            // A boundary replaces the final change in the batch. Its empty form is alone.
            let boundary = caught_up.then(|| Delivery::CaughtUp(page.changes.pop()));
            Ok(RecordPage {
                changes: page
                    .changes
                    .into_iter()
                    .map(Delivery::Change)
                    .chain(boundary)
                    .collect(),
                read_through: page.read_through,
                is_cut_short: page.is_cut_short,
            })
        }
        .boxed()
    }

    fn read_distance(
        &self,
        cursor: &EventCursor,
        max_events: usize,
    ) -> DistanceRead<'_, EventCursor, SessionEventStreamError> {
        let cursor = cursor.clone();
        async move {
            let distance = self
                .log
                .read_stream_distance(self.session_id, &cursor, max_events, None)
                .await?;
            Ok(Some(distance.into()))
        }
        .boxed()
    }

    fn cursor_at(head: &EventCursor) -> EventCursor {
        head.clone()
    }

    fn change_count(&self) -> watch::Receiver<u64> {
        self.log.change_count(&self.session_id)
    }

    fn is_store_closed(error: &SessionEventStreamError) -> bool {
        match error {
            SessionEventStreamError::Log(error) => error.is_pool_closed(),
            SessionEventStreamError::Attribution(_) | SessionEventStreamError::Rows(_) => false,
        }
    }
}

impl CatchUp {
    fn accept(&mut self, page: &SessionStreamPage) -> Result<bool, EventLogReadError> {
        let head = match *self {
            Self::Off => return Ok(false),
            Self::Through(head) => Some(head),
            Self::AwaitingHead => page.head,
        };
        if let (Some(head), Some(cursor)) = (head, &page.read_through)
            && decode_event_cursor(cursor)? < head
        {
            *self = Self::Through(head);
            return Ok(false);
        }
        *self = Self::Off;
        Ok(true)
    }
}

fn frame_of(read: FrameRead<Delivery, EventCursor>) -> SessionStreamFrame {
    match read {
        FrameRead::Behind(head_cursor) => SessionStreamFrame::Behind { head_cursor },
        FrameRead::Changes(batch) => {
            let caught_up = matches!(batch.as_slice().last(), Some(Delivery::CaughtUp(_)));
            let changes = batch
                .into_vec()
                .into_iter()
                .filter_map(|delivery| match delivery {
                    Delivery::Change(change) => Some(change),
                    Delivery::CaughtUp(change) => change,
                })
                .collect();
            if caught_up {
                SessionStreamFrame::CaughtUp {
                    changes: BoundedVec::new(changes)
                        .expect("the boundary carries at most one change per batch entry"),
                }
            } else {
                SessionStreamFrame::Changes {
                    changes: BoundedVec::new(changes)
                        .expect("every entry in a nonempty ordinary batch is a change"),
                }
            }
        }
    }
}

/// The most bytes a change takes beside its event, its piece's body and its starts: its cursor,
/// its run stamp, its piece's place, a child's summary and the rows it ends, each a few ids and
/// integers.
const CHANGE_BESIDE_BODIES_MAX_BYTES: usize = 1024;

// How many leading events go out in one frame: as many as fit the page budget with their pieces'
// bodies and the most bytes their block starts can take, never fewer than one.
fn count_changes_fitting_one_frame(
    reader: &rusqlite::Connection,
    events: &mut [EventEnvelope],
    contents: &[Option<TranscriptRowContent>],
    stored: &HashMap<i64, StreamedPiece>,
) -> rusqlite::Result<usize> {
    let mut sizes = Vec::with_capacity(events.len());
    let mut measured = 0;
    for (event, content) in events.iter_mut().zip(contents) {
        let sequence = i64::from(event.sequence);
        incoming::restore(
            reader,
            &event.event_type,
            &event.session_id,
            sequence,
            &mut event.payload,
        )?;
        let starts_bytes = stored
            .get(&sequence)
            .map_or(0, StreamedPiece::block_starts_bytes_max);
        let bytes = json_utf8_byte_length(event).expect("an event serializes")
            + json_utf8_byte_length(content).expect("a body serializes")
            + starts_bytes
            + CHANGE_BESIDE_BODIES_MAX_BYTES;
        sizes.push(bytes);
        // Stop fetching queued bodies once even the entries alone fill the frame.
        // The shared page count below includes the array delimiters as well.
        measured += bytes;
        if measured >= PAGE_MAX_BYTES {
            break;
        }
    }
    Ok(
        count_entries_fitting_one_frame(&sizes, sizes.len(), PAGE_MAX_BYTES, |bytes| Ok(*bytes))
            .expect("the change sizes are already known"),
    )
}

#[cfg(test)]
mod tests;
