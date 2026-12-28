//! Durable arrival order for a paused session. A queue row references the first delivery event,
//! so attachments and message text stay out of it.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _, Row, params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{
    SessionMessageKind, SessionMessageOrigin, SessionMessageState, SessionMessageUpdatedPayload,
    SessionWebhookId,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_messages::EventGrant;
use sidekicks_provider::port::run_pause::ContinuedMessagesError;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

/// Reads for admission, a send, queue recovery and the receiver's original words.
pub const PAUSED_QUEUE_STORE_STATEMENT_CAPACITY: usize = 17;

const WATCH_PREFIX: &str = "requestWatch:";
const MAX_PENDING_PER_GRANT: i64 = 64;

/// Purges both ends of a session's queue after its outstanding sends have been settled.
pub const DELETE_SESSION_PAUSED_MESSAGES_SQL: &str = "DELETE FROM session_paused_message_queue
  WHERE target_session_id = @sessionId OR source_session_id = @sessionId";

/// Remove a purged session's in-flight sends, from or to it.
pub const DELETE_SESSION_OPEN_SENDS_SQL: &str = "DELETE FROM session_open_sends
    WHERE target_session_id = @sessionId OR source_session_id = @sessionId";

/// The shared gate around a change of run state and admitting messages to the provider.
pub trait PausedMessages: Send + Sync {
    /// Fence sends until the new state can be read.
    fn hold(&self, session_id: SessionId) -> BoxFuture<'_, KeyHold<'_, SessionId>>;

    /// Admit the messages in arrival order after a continue or a failed pause.
    fn resume(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), ContinuedMessagesError>>;
}

/// A queue address identifies either a session peer or a single external grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageSource {
    /// A local session whose log receives progress.
    Hosted(SessionId),
    /// A provider's own terminal address with no local sending log.
    Terminal(SessionId),
    /// An authenticated session on another registered machine.
    Remote(SessionId),
    /// An incoming route with no session, tool or answer address.
    Event(EventGrant),
}

impl MessageSource {
    /// The original peer the directory chose for an outgoing message.
    pub fn peer(id: SessionId, terminal: bool) -> Self {
        if terminal {
            Self::Terminal(id)
        } else {
            Self::Hosted(id)
        }
    }

    /// Restore only the kind of sender recorded at admission.
    pub fn restore(
        address: &str,
        origin: SessionMessageOrigin,
    ) -> Result<Self, sidekicks_contracts::wire::id::IdError> {
        Ok(match origin {
            SessionMessageOrigin::Hosted => Self::Hosted(SessionId::new(address)?),
            SessionMessageOrigin::Terminal => Self::Terminal(SessionId::new(address)?),
            SessionMessageOrigin::Remote => Self::Remote(SessionId::new(address)?),
            SessionMessageOrigin::Webhook => Self::Event(EventGrant::Webhook(
                SessionWebhookId::new(address.strip_prefix("webhook:").unwrap_or_default())?,
            )),
            SessionMessageOrigin::RequestWatch => Self::Event(EventGrant::RequestWatch(
                QueueItemId::new(address.strip_prefix(WATCH_PREFIX).unwrap_or_default())?,
            )),
        })
    }

    /// The namespace of the persisted address.
    pub fn origin(self) -> SessionMessageOrigin {
        match self {
            Self::Hosted(_) => SessionMessageOrigin::Hosted,
            Self::Terminal(_) => SessionMessageOrigin::Terminal,
            Self::Remote(_) => SessionMessageOrigin::Remote,
            Self::Event(EventGrant::Webhook(_)) => SessionMessageOrigin::Webhook,
            Self::Event(EventGrant::RequestWatch(_)) => SessionMessageOrigin::RequestWatch,
        }
    }

    /// The key stored beside the original delivery event.
    pub fn address(self) -> String {
        match self {
            Self::Hosted(id) | Self::Terminal(id) | Self::Remote(id) => id.to_string(),
            Self::Event(EventGrant::Webhook(id)) => format!("webhook:{id}"),
            Self::Event(EventGrant::RequestWatch(id)) => format!("{WATCH_PREFIX}{id}"),
        }
    }

    /// Only a peer can receive an answer.
    pub fn peer_id(self) -> Option<SessionId> {
        match self {
            Self::Hosted(id) | Self::Terminal(id) | Self::Remote(id) => Some(id),
            Self::Event(_) => None,
        }
    }
}

/// The original send, referenced by its first event even after a provider gives it back.
pub struct HeldMessage {
    /// Provider sends reserved under the original id, including a possible lost answer.
    pub attempts: u8,
    /// Original event containing the words and attachments.
    pub source_event_id: String,
    /// The sender from the original event.
    pub source: MessageSource,
    /// True for a provider handoff still awaiting delivery or an answer.
    pub handed_over: bool,
    /// The delivery record.
    pub send: SessionMessageUpdatedPayload,
}

/// Append this hold with the queued event. The target's counter advances in the writer.
pub fn enqueue_statement(
    target: SessionId,
    source: MessageSource,
    source_event_id: &str,
    recovering: bool,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO session_paused_message_queue
            (target_session_id, arrival_sequence, source_session_id, source_event_id,
             arrived_at, attempts)
          SELECT @target, COALESCE(MAX(arrival_sequence), 0) + 1, @source, @event, @now,
              COALESCE((SELECT attempts FROM session_open_sends
                 WHERE @recovering AND source_event_id = @event
                   AND target_session_id = @target AND source_session_id = @source), 0)
          FROM session_paused_message_queue WHERE target_session_id = @target
          ON CONFLICT (target_session_id, source_event_id) DO NOTHING",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@target", target.text().as_str()),
            text_binding("@source", &source.address()),
            text_binding("@event", source_event_id),
            ("@recovering".into(), i64::from(recovering).into()),
            text_binding("@now", WireInstant::now().as_str()),
        ]),
        expected_row_count: None,
    }
}

/// Reserve before dispatch, or undo only a hand the driver explicitly left queued.
/// An answer lost between the provider and the receipt write consumes the attempt.
pub fn attempt_statement(held: &HeldMessage, reserve: bool) -> WriteStatement {
    let attempts = i64::from(held.attempts);
    let (previous, next) = if reserve {
        (attempts, attempts + 1)
    } else {
        (attempts + 1, attempts)
    };
    WriteStatement {
        sql: Cow::Owned(format!(
            "UPDATE session_paused_message_queue SET attempts = @next
             WHERE target_session_id = @target AND source_session_id = @source
               AND source_event_id = @event AND attempts = @previous
               AND EXISTS (SELECT 1 FROM session_events AS event WHERE event.id = @event AND {})",
            outside_skipped_ranges_sql("event")
        )),
        bindings: StatementBindings::Named(vec![
            text_binding("@target", held.send.target_session_id.text().as_str()),
            text_binding("@source", &held.source.address()),
            text_binding("@event", &held.source_event_id),
            ("@previous".into(), previous.into()),
            ("@next".into(), next.into()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The release belongs to the event that settles the hold. A stale release rolls back both.
pub fn delivered_statement(message: &HeldMessage) -> WriteStatement {
    if message.handed_over {
        return WriteStatement {
            sql: Cow::Borrowed("DELETE FROM session_open_sends WHERE message_id = @messageId"),
            bindings: StatementBindings::Named(vec![text_binding(
                "@messageId",
                &message.send.message_id,
            )]),
            expected_row_count: Some(1),
        };
    }
    WriteStatement {
        sql: Cow::Borrowed(
            "DELETE FROM session_paused_message_queue
          WHERE target_session_id = @target AND source_event_id = @event",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@target", message.send.target_session_id.text().as_str()),
            text_binding("@event", &message.source_event_id),
        ]),
        expected_row_count: Some(1),
    }
}

// Skipping a damaged interval removes its events from every delivery path.
// An index can reserve its key but cannot authorize reading either skipped row.
static HELD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "FROM session_paused_message_queue q JOIN session_events e ON e.id = q.source_event_id
     WHERE {}",
        outside_skipped_ranges_sql("e")
    )
});

static OPEN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "FROM session_open_sends q
     LEFT JOIN session_events original ON original.id = q.source_event_id
     LEFT JOIN session_events latest ON latest.id = q.latest_event_id
     WHERE (q.terminal_route IS NOT NULL OR (
         original.id IS NOT NULL AND latest.id IS NOT NULL AND {} AND {}))",
        outside_skipped_ranges_sql("original"),
        outside_skipped_ranges_sql("latest")
    )
});

/// Project delivery metadata without copying reminder bodies, attachments or diagnostics.
pub(crate) fn delivery_metadata_sql(alias: &str) -> String {
    format!(
        "json_set(json_remove({alias}.payload, '$.content', '$.reason'),
                  '$.attachments', json_array())"
    )
}

/// Receiver events backed by a pending dispatch. Only a native echo on the
/// same conversation can establish that the provider took the message.
pub(crate) fn dispatch_attempts(
    reader: &Connection,
    target: SessionId,
    read_bound: i64,
) -> rusqlite::Result<HashSet<String>> {
    // The first endpoint owns the reservation. A hosted sender has its own
    // event, so select the receiver's matching progress by indexed linkage.
    // Apply the skipped-range guard after selecting it to avoid substituting
    // an older event when the latest one is unreadable.
    static ATTEMPTS: LazyLock<String> = LazyLock::new(|| {
        format!(
            "WITH attempts(owner, sender, message, progress, initial, sent) AS (
                SELECT e.session_id, q.source_session_id, e.correlation_id, e.id, {}, NULL
                {} AND q.target_session_id = ?1 AND q.attempts > 0 AND e.type = ?3
                UNION ALL
                SELECT original.session_id, q.source_session_id, q.message_id, latest.id, {}, {}
                {} AND q.target_session_id = ?1 AND q.attempts > 0
                   AND q.terminal_route IS NULL AND q.terminal_provider IS NULL
                   AND original.session_id = latest.session_id
                   AND original.sequence <= latest.sequence
                   AND original.type = ?3 AND latest.type = ?3
                   AND q.message_id = original.correlation_id
                   AND q.message_id = latest.correlation_id
            )
            SELECT owner, sender, message, initial, sent, receiver.id,
                   CASE WHEN owner != ?1 THEN {} END
              FROM attempts JOIN session_events receiver ON receiver.id =
                CASE WHEN owner = ?1 THEN progress ELSE (
                    SELECT id FROM session_events
                     WHERE session_id = ?1 AND correlation_id = attempts.message AND type = ?3
                     ORDER BY sequence DESC LIMIT 1
                ) END
             WHERE receiver.sequence < ?2 AND {}
               AND json_type(receiver.payload, '$.messageId') IS NOT NULL",
            delivery_metadata_sql("e"),
            *HELD,
            delivery_metadata_sql("original"),
            delivery_metadata_sql("latest"),
            *OPEN,
            delivery_metadata_sql("receiver"),
            outside_skipped_ranges_sql("receiver"),
        )
    });
    let mut query = reader.prepare_cached(&ATTEMPTS)?;
    let mut rows = query.query(params![
        target.text().as_str(),
        read_bound,
        SessionEventType::SessionToolUpdated.as_str()
    ])?;
    let metadata = |text: String| {
        serde_json::from_str::<SessionMessageUpdatedPayload>(&text).map_err(StoredJsonFault::from)
    };
    let mut attempts = HashSet::new();
    while let Some(row) = rows.next()? {
        let initial = text_column(row, 3, metadata)?;
        if initial.state != SessionMessageState::Queued
            || initial.target_session_id != target
            || initial.source_session_id != row.get::<_, String>(1)?
            || row.get::<_, Option<String>>(2)?.as_ref() != Some(&initial.message_id)
        {
            continue;
        }
        let source = text_column(row, 1, |address| {
            MessageSource::restore(&address, initial.sender_origin)
        })?;
        let owner = match source {
            MessageSource::Hosted(sender) => sender,
            MessageSource::Terminal(_) | MessageSource::Remote(_) | MessageSource::Event(_) => {
                target
            }
        };
        if text_column(row, 0, |id| SessionId::new(&id))? != owner {
            continue;
        }
        let state = if let Some(sent) = optional_text_column(row, 4, metadata)? {
            if sent.state != SessionMessageState::Sent || !same_route(&initial, &sent) {
                continue;
            }
            sent.state
        } else {
            initial.state
        };
        if owner != target {
            let receiver = text_column(row, 6, metadata)?;
            if receiver.state != state || !same_route(&initial, &receiver) {
                continue;
            }
        }
        attempts.insert(row.get(5)?);
    }
    Ok(attempts)
}

/// Even when a skipped range hid an earlier arrival, its key stays reserved.
pub fn has_message_key(
    reader: &Connection,
    session: SessionId,
    id: &str,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(
            "SELECT 1 FROM session_events
        WHERE correlation_id = ?1 AND session_id = ?2 AND type = ?3 LIMIT 1",
        )?
        .exists(params![
            id,
            session.text().as_str(),
            SessionEventType::SessionToolUpdated.as_str()
        ])
}

/// Replay the original parties, contents and timestamp with the last recorded outcome.
/// A terminal caller has only the receiving session's log.
pub fn read_message_receipt(
    reader: &Connection,
    log_session_id: SessionId,
    message_id: &str,
) -> rusqlite::Result<Option<(WireInstant, SessionMessageUpdatedPayload)>> {
    // Select the physical first event by its indexed linkage alone. Filtering
    // before LIMIT could promote a later state change into a new original.
    static RECEIPT: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT original.occurred_at, original.payload, (
            SELECT later.payload FROM session_events AS later
            WHERE later.correlation_id = ?1 AND later.session_id = ?2 AND later.type = ?3
              AND later.sequence > original.sequence AND {}
              AND json_extract(later.payload, '$.messageId') = ?1
            ORDER BY later.sequence DESC LIMIT 1
        ) FROM session_events AS original
        WHERE original.id = (
            SELECT id FROM session_events
            WHERE correlation_id = ?1 AND session_id = ?2 AND type = ?3
            ORDER BY sequence LIMIT 1)
          AND {} AND json_extract(original.payload, '$.messageId') = ?1",
            outside_skipped_ranges_sql("later"),
            outside_skipped_ranges_sql("original")
        )
    });
    reader
        .prepare_cached(&RECEIPT)?
        .query_row(
            params![
                message_id,
                log_session_id.text().as_str(),
                SessionEventType::SessionToolUpdated.as_str()
            ],
            |row| {
                let mut first: SessionMessageUpdatedPayload = text_column(row, 1, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?;
                let latest: Option<SessionMessageUpdatedPayload> =
                    optional_text_column(row, 2, |text| {
                        serde_json::from_str(&text).map_err(StoredJsonFault::from)
                    })?;
                if let Some(latest) = latest {
                    check_route(&first, &latest)?;
                    first.state = latest.state;
                    first.queued_for_resume = latest.queued_for_resume;
                    first.reason = latest.reason;
                    first.starts_turn = latest.starts_turn;
                    first.receiver_run_id = latest.receiver_run_id;
                    first.receiver_turn_number = latest.receiver_turn_number;
                    first.turn_record = latest.turn_record;
                }
                Ok((text_column(row, 0, WireInstant::try_from)?, first))
            },
        )
        .optional()
}

// Two messages with the same provider id in different conversations are unrelated.
fn same_route(first: &SessionMessageUpdatedPayload, latest: &SessionMessageUpdatedPayload) -> bool {
    first.message_id == latest.message_id
        && first.source_session_id == latest.source_session_id
        && first.target_session_id == latest.target_session_id
        && first.receiver_conversation == latest.receiver_conversation
        && first.sender_origin == latest.sender_origin
        && first.is_terminal_target == latest.is_terminal_target
        && first.by_person == latest.by_person
}

fn check_route(
    first: &SessionMessageUpdatedPayload,
    latest: &SessionMessageUpdatedPayload,
) -> rusqlite::Result<()> {
    if !same_route(first, latest) {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            "the delivery receipt belongs to another message".into(),
        ));
    }
    Ok(())
}

/// A receiver's first queue or arrival event keeps its own copy even if the sender is purged.
pub fn has_message_body(
    reader: &Connection,
    session: SessionId,
    id: &str,
) -> rusqlite::Result<bool> {
    static BODY: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT EXISTS (
                SELECT 1 FROM session_events AS event
                 WHERE correlation_id = ?1 AND session_id = ?2 AND type = ?3
                   AND {} AND json_extract(payload, '$.messageId') = ?1
                   AND json_type(payload, '$.content') IS NOT NULL
             )",
            outside_skipped_ranges_sql("event")
        )
    });
    reader.prepare_cached(&BODY)?.query_row(
        params![
            id,
            session.text().as_str(),
            SessionEventType::SessionToolUpdated.as_str()
        ],
        |row| row.get(0),
    )
}

/// Check the receiver's local copy before asking the provider. A turn-start
/// checkpoint can identify the exact run even when its arrival event never
/// committed. It does not prove that the provider accepted the message.
pub fn receiver_record(
    reader: &Connection,
    send: &SessionMessageUpdatedPayload,
    read_bound: i64,
) -> rusqlite::Result<Option<(SessionMessageUpdatedPayload, Option<RunId>)>> {
    let target = send.target_session_id;
    let Some((_, arrival)) = read_message_receipt(reader, target, &send.message_id)? else {
        return Ok(None);
    };
    check_route(send, &arrival)?;
    let run = receiver_opening(reader, &arrival, read_bound)?.map(|(run, _)| run);
    Ok(Some((arrival, run)))
}

/// Absence of an active turn does not prove that the message was absorbed.
/// Earlier opening evidence can only rule out success, never authorize an answer.
pub fn had_receiver_opening(
    reader: &Connection,
    session: SessionId,
    message: &str,
) -> rusqlite::Result<bool> {
    static HAD_OPENING: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT EXISTS (SELECT 1 FROM session_checkpoints
                          WHERE session_id = ?1 AND turn_opening_id = ?2)
             OR EXISTS (SELECT 1 FROM session_events AS event
                          WHERE session_id = ?1 AND correlation_id = ?2 AND type = ?3
                            AND CASE WHEN {} THEN
                                json_extract(payload, '$.messageId') = ?2
                                AND json_extract(payload, '$.targetSessionId') = ?1
                                AND json_extract(payload, '$.startsTurn') = 1
                            ELSE 1 END)",
            outside_skipped_ranges_sql("event")
        )
    });
    reader.prepare_cached(&HAD_OPENING)?.query_row(
        params![
            session.text().as_str(),
            message,
            SessionEventType::SessionToolUpdated.as_str()
        ],
        |row| row.get(0),
    )
}

/// Only the provider's exact opening or the checkpoint for this message can select a reply.
/// A reopened, rolled back or hidden opening cannot authorize reading a later answer.
pub fn receiver_opening(
    reader: &Connection,
    send: &SessionMessageUpdatedPayload,
    read_bound: i64,
) -> rusqlite::Result<Option<(RunId, SafeInt<1>)>> {
    static OPENING: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT event.run_id, event.turn_number
               FROM session_events AS event
              WHERE event.session_id = @target AND event.type = @start AND {}
                AND (@run IS NULL OR event.run_id = @run)
                AND (event.turn_number = @turn OR (@turn IS NULL AND EXISTS (
                    SELECT 1 FROM session_checkpoints AS point
                     WHERE point.session_id = event.session_id AND point.run_id = event.run_id
                       AND point.message_sequence = event.sequence
                       AND point.turn_opening_id = @id)))
                AND NOT EXISTS (SELECT 1 FROM session_events AS later
                  WHERE later.session_id = event.session_id AND later.run_id = event.run_id
                    AND later.sequence > event.sequence AND later.type IN (@start, @rollback))
              LIMIT 2",
            readable_event_sql("event")
        )
    });
    let mut query = reader.prepare_cached(&OPENING)?;
    let mut rows = query.query(rusqlite::named_params! {
        "@target": send.target_session_id.text().as_str(), "@id": send.message_id,
        "@run": send.receiver_run_id.map(|id| id.to_string()),
        "@turn": send.receiver_turn_number
            .filter(|_| send.receiver_run_id.is_some())
            .map(i64::from),
        "@start": SessionEventType::AgentTurnStarted.as_str(),
        "@rollback": SessionEventType::AgentRunRolledBack.as_str(),
        "@read_bound": read_bound,
    })?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let run = text_column(row, 0, |text| RunId::new(&text))?;
    let turn = safe_int_column(row, 1)?;
    Ok(rows.next()?.is_none().then_some((run, turn)))
}

/// A late reply must not wake a session after the exchange was interrupted.
pub fn read_open_send(
    reader: &Connection,
    message_id: &str,
) -> rusqlite::Result<Option<(String, SessionMessageUpdatedPayload)>> {
    static READ: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT q.source_event_id, COALESCE(q.terminal_route, original.payload)
             {} AND q.message_id = ?1",
            *OPEN
        )
    });
    reader
        .prepare_cached(&READ)?
        .query_row([message_id], |row| {
            Ok((
                row.get(0)?,
                text_column(row, 1, |text| serde_json::from_str(&text))?,
            ))
        })
        .optional()
}

/// The first eligible delivery. A result for another conversation stays queued until
/// that conversation becomes current again, without blocking independent messages.
pub struct QueueHead {
    /// The next message this session can deliver.
    pub next: Option<HeldMessage>,
    /// True if at least one task still awaits its original conversation.
    pub withheld: bool,
}

/// Read one message at a time, resolving the current lead only for a task result.
pub fn next_held<E: From<rusqlite::Error>>(
    reader: &Connection,
    target: SessionId,
    current: impl FnOnce() -> Result<Option<SessionId>, E>,
) -> Result<QueueHead, E> {
    static HEAD: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT q.source_event_id, q.source_session_id, e.payload, 0, q.attempts
        {} AND q.target_session_id = ?1 ORDER BY q.arrival_sequence",
            *HELD
        )
    });
    let mut statement = reader.prepare_cached(&HEAD)?;
    let mut head = QueueHead {
        next: None,
        withheld: false,
    };
    let mut current = Some(current);
    let mut address = None;
    for row in statement.query_map([target.text().as_str()], held_message)? {
        let held = row?;
        if matches!(
            held.send.content,
            Some(SessionMessageKind::TaskResult { .. })
        ) {
            if let Some(resolve) = current.take() {
                address = resolve()?;
            }
            if address.is_none() || held.send.receiver_conversation != address {
                head.withheld = true;
                continue;
            }
        }
        head.next = Some(held);
        break;
    }
    Ok(head)
}

/// Both directions of a pair's outstanding sends, an external sender's deliveries,
/// or all of a session's for a purge. Fails on a store error.
pub fn held_for(
    reader: &Connection,
    session_id: SessionId,
    source: Option<MessageSource>,
) -> rusqlite::Result<Vec<HeldMessage>> {
    let peer = source.map(MessageSource::address);
    static BOTH: LazyLock<String> = LazyLock::new(|| {
        let pair = "((q.target_session_id = ?1 AND (?2 IS NULL OR q.source_session_id = ?2))
           OR (q.source_session_id = ?1 AND (?2 IS NULL OR q.target_session_id = ?2)))";
        format!(
            "SELECT q.source_event_id, q.source_session_id,
          json_set(json_remove(e.payload, '$.content'), '$.attachments', json_array()),
          0, q.attempts
        {} AND {pair}
        UNION ALL
        SELECT q.source_event_id, q.source_session_id,
          json_set(json_remove(COALESCE(q.terminal_route, latest.payload), '$.content'),
                   '$.attachments', json_array()), 1, q.attempts
        {} AND {pair}",
            *HELD, *OPEN
        )
    });
    reader
        .prepare_cached(&BOTH)?
        .query_map(params![session_id.text().as_str(), peer], held_message)?
        .collect()
}

/// One paused conversation cannot accumulate unlimited messages from an external sender.
/// Fails if the pending count cannot be read.
pub fn event_queue_full(
    reader: &Connection,
    session: SessionId,
    grant: EventGrant,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(
            "SELECT COUNT(*) >= ?3 FROM session_paused_message_queue
             WHERE target_session_id = ?1 AND source_session_id = ?2",
        )?
        .query_row(
            params![
                session.text().as_str(),
                MessageSource::Event(grant).address(),
                MAX_PENDING_PER_GRANT
            ],
            |row| row.get(0),
        )
}

/// Pending automatic follow-ups, including paused sessions whose last link has been removed.
/// Fails on an unreadable address or queue.
pub fn pending_requests(reader: &Connection) -> rusqlite::Result<Vec<(SessionId, MessageSource)>> {
    static REQUESTS: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT DISTINCT q.target_session_id, q.source_session_id {}
         AND q.source_session_id GLOB '{WATCH_PREFIX}*' AND q.attempts = 0",
            *HELD
        )
    });
    reader
        .prepare_cached(&REQUESTS)?
        .query_map([], |row| {
            let target = text_column(row, 0, |text| SessionId::new(&text))?;
            let source = text_column(row, 1, |text| {
                MessageSource::restore(&text, SessionMessageOrigin::RequestWatch)
            })?;
            Ok((target, source))
        })?
        .collect()
}

/// All sessions with a pending delivery at startup.
pub fn queued_targets(reader: &Connection) -> rusqlite::Result<Vec<SessionId>> {
    static TARGETS: LazyLock<String> =
        LazyLock::new(|| format!("SELECT DISTINCT q.target_session_id {}", *HELD));
    reader
        .prepare_cached(&TARGETS)?
        .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
        .collect()
}

fn held_message(row: &Row<'_>) -> rusqlite::Result<HeldMessage> {
    let send: SessionMessageUpdatedPayload =
        text_column(row, 2, |text| serde_json::from_str(&text))?;
    Ok(HeldMessage {
        source_event_id: row.get(0)?,
        handed_over: row.get(3)?,
        attempts: row.get(4)?,
        source: text_column(row, 1, |text| {
            MessageSource::restore(&text, send.sender_origin)
        })?,
        send,
    })
}

/// Whether a delivery can still advance, including one that waits for a resume.
pub fn is_open_send(send: &SessionMessageUpdatedPayload) -> bool {
    match send.state {
        SessionMessageState::Queued | SessionMessageState::Sent | SessionMessageState::Held => true,
        SessionMessageState::Delivered => {
            matches!(send.content, Some(SessionMessageKind::Message { .. }))
                && (send.turn_record.is_some()
                    || (send.starts_turn && send.receiver_run_id.is_some()))
        }
        SessionMessageState::Refused
        | SessionMessageState::Replied
        | SessionMessageState::NotDelivered => false,
    }
}

/// A standalone terminal can leave the directory before its receipt arrives.
#[derive(Clone, Debug)]
pub struct TerminalReceiver {
    /// Original provider, which must verify the conversation's qualified reference.
    pub provider: ProviderId,
    /// Native id in that provider's original home.
    pub conversation: String,
}

/// A pending provider read, including the original terminal even before a turn was observed.
pub struct PendingSend {
    /// Latest disposition and original inputs, excluding the reminder body.
    pub send: SessionMessageUpdatedPayload,
    /// Private resolution of a terminal destination.
    pub receiver: Option<TerminalReceiver>,
}

/// Retain only messages the provider can still answer. A send returned by the provider
/// goes back into the paused queue and no longer belongs to this index.
pub fn open_send_statement(
    send: &SessionMessageUpdatedPayload,
    original: &str,
    latest: &str,
    receiver: Option<&TerminalReceiver>,
) -> WriteStatement {
    let open = is_open_send(send)
        && (send.is_terminal_target || send.state != SessionMessageState::Queued);
    let id = text_binding("@messageId", &send.message_id);
    if !open {
        return WriteStatement {
            sql: Cow::Borrowed(
                "DELETE FROM session_open_sends
                WHERE message_id = @messageId AND source_event_id = @original",
            ),
            bindings: StatementBindings::Named(vec![id, text_binding("@original", original)]),
            expected_row_count: None,
        };
    }
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO session_open_sends
                (message_id, source_session_id, target_session_id, source_event_id, latest_event_id,
                 terminal_provider, terminal_conversation, attempts)
            VALUES (@messageId, @source, @target, @original, @latest, @provider, @conversation,
                COALESCE((SELECT attempts FROM session_paused_message_queue
                  WHERE target_session_id = @target AND source_session_id = @source
                    AND source_event_id = @original), 1))
            ON CONFLICT(message_id) DO UPDATE SET latest_event_id = excluded.latest_event_id
            WHERE source_event_id = excluded.source_event_id
              AND source_session_id = excluded.source_session_id
              AND target_session_id = excluded.target_session_id",
        ),
        bindings: StatementBindings::Named(vec![
            id,
            text_binding("@source", &send.source_session_id),
            text_binding("@target", send.target_session_id.text().as_str()),
            text_binding("@original", original),
            text_binding("@latest", latest),
            nullable_text_binding("@provider", receiver.map(|r| r.provider.as_str())),
            nullable_text_binding("@conversation", receiver.map(|r| r.conversation.as_str())),
        ]),
        expected_row_count: Some(1),
    }
}

/// Read only in-flight sends, combining the latest provider state with the original contents.
pub fn open_sends(reader: &Connection) -> rusqlite::Result<Vec<PendingSend>> {
    static SENDS: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT COALESCE(q.terminal_route, original.payload),
                COALESCE(q.terminal_route, latest.payload),
                q.terminal_provider, q.terminal_conversation
            {} ORDER BY q.rowid",
            *OPEN
        )
    });
    reader
        .prepare_cached(&SENDS)?
        .query_map([], |row| {
            let original: SessionMessageUpdatedPayload =
                text_column(row, 0, |text| serde_json::from_str(&text))?;
            let mut latest: SessionMessageUpdatedPayload =
                text_column(row, 1, |text| serde_json::from_str(&text))?;
            check_route(&original, &latest)?;
            latest.attachments = original.attachments;
            // The receiver's original event owns a reminder until delivery. Never
            // accumulate all pending notes in the startup snapshot.
            latest.content = original
                .content
                .filter(|kind| !matches!(kind, SessionMessageKind::Reminder { .. }));
            let receiver = optional_text_column(row, 2, ProviderId::new)?
                .zip(row.get(3)?)
                .map(|(provider, conversation)| TerminalReceiver {
                    provider,
                    conversation,
                });
            Ok(PendingSend {
                send: latest,
                receiver,
            })
        })?
        .collect()
}
