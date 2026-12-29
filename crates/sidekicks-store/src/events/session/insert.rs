//! The `session_events` row write, run on the database writer's connection: it reads the session's
//! head and inserts the row at the next sequence in one step, so two appends never derive one
//! sequence. The same step advances the session's projection cursor, because every projection row
//! an event moves is written in that event's own write. The run an event belongs to, which its
//! typed event names, is written to its own columns, and so is the workflow run whose own event it
//! is, so no write or read parses the payload for either. A piece of a run's reply or reasoning is
//! stamped with the row it joins: the newest earlier piece of the same run, type, provider message
//! and block, unless that row has since closed, decided here once so
//! every read sees the same rows; a stored part of a tool completion's patched files joins its
//! completion's row the same way, keyed by the completion's own id, and carries its place in the
//! file list. A tool completion's row is stamped with the call it completes, so the call's patch
//! read finds it by an index. It also owns the clock a row's `monotonic_ns` reads.

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use rusqlite::{Connection, OptionalExtension, named_params};
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::event::declared_variants::ProviderBlock;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::run_attribution::transcript_run_id_of;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;

use crate::database::schema::SESSION_EVENTS_RUN_INDEX;
use crate::database::schema::recovery::ProjectionCursorState;
use crate::database::statement::DATABASE_NOW_SQL;
use crate::events::content::append::stored_index;
use crate::events::content::codec::{BodyEncoder, StoredBody};
use crate::events::session::appender::UnsequencedEventEnvelope;
use crate::events::session::ownership::{READ_ONLY, writable};
use crate::transcript::rejoin::row_ending_sql;

/// The instant the daemon's clock counts from: the first read of [`monotonic_ns_now`], which the
/// daemon's start makes, so zero is the start.
static DAEMON_START: LazyLock<Instant> = LazyLock::new(Instant::now);

const INSERT_SESSION_EVENT_SQL: &str = "INSERT INTO session_events (
       id, session_id, sequence, occurred_at, monotonic_ns,
       category, type, actor, payload,
       correlation_id, causation_id, version, content_payload,
       run_id, run_version, turn_number, join_key, joins_sequence, target_run_id, tool_call_id,
       patch_file_index, patch_text_offset, workflow_run_id, historical
     ) VALUES (
       @id, @session_id, @sequence, @occurred_at, @monotonic_ns,
       @category, @type, @actor, @payload,
       @correlation_id, @causation_id, @version, @content_payload,
       @run_id, @run_version, @turn_number, @join_key, @joins_sequence, @target_run_id,
       @tool_call_id, @patch_file_index, @patch_text_offset, @workflow_run_id, @historical
     )";

const HEAD_SEQUENCE_SQL: &str = "SELECT sequence
       FROM session_events
      WHERE session_id = ?
      ORDER BY sequence DESC
      LIMIT 1";

/// The payload member that names the provider message a piece belongs to.
pub const PROVIDER_MESSAGE_ID_PAYLOAD_KEY: &str = "providerMessageId";
// The payload member that names the provider block a piece belongs to.
const PROVIDER_BLOCK_PAYLOAD_KEY: &str = "providerBlock";

/// The payload member that names the tool call a tool row belongs to.
pub const TOOL_CALL_ID_PAYLOAD_KEY: &str = "toolCallId";

// The row a new piece joins, as its first piece's sequence: the run's newest piece of its type
// under its key, unless an event ending the run's rows came after it, so a row takes pieces until
// exactly the events that end it. The newest piece is one search of the key's covering index, and
// the end check seeks by run and type, with no sort.
static JOINED_ROW_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT coalesce(newest.joins_sequence, newest.sequence)
       FROM (SELECT piece.sequence, piece.joins_sequence FROM session_events AS piece
              WHERE piece.session_id = @session_id AND piece.run_id = @run_id
                AND piece.type = @type AND piece.join_key = @join_key
              ORDER BY piece.sequence DESC
              LIMIT 1) AS newest
      WHERE NOT EXISTS (
        SELECT 1 FROM session_events AS ended INDEXED BY {SESSION_EVENTS_RUN_INDEX}
         WHERE ended.session_id = @session_id AND {row_ends}
           AND ended.run_id = @run_id AND ended.sequence > newest.sequence)",
        row_ends = row_ending_sql("ended"),
    )
});

// A new session's cursor starts current; an existing one keeps its state, so a session marked for
// rebuilding stays marked until its rebuild lands.
static ADVANCE_PROJECTION_CURSOR_SQL: LazyLock<String> = LazyLock::new(|| {
    let current = <&'static str>::from(ProjectionCursorState::Current);
    format!(
        "INSERT INTO projection_cursors
    (id, session_id, last_sequence, state, updated_at)
  VALUES (@id, @session_id, @last_sequence, '{current}', {DATABASE_NOW_SQL})
  ON CONFLICT (session_id) DO UPDATE
    SET last_sequence = excluded.last_sequence,
        updated_at = excluded.updated_at"
    )
});

/// A `session_events` row as bound, before its sequence exists: the event in its stored form,
/// shared with the commit hook that publishes it, beside what only the row holds.
#[derive(Debug)]
pub struct SessionEventRow {
    /// The event as stored, its `occurredAt` in the form `YYYY-MM-DDTHH:MM:SS.sssZ`.
    pub envelope: Arc<UnsequencedEventEnvelope>,
    /// The payload as JSON text, serialized on the appending task.
    pub payload: String,
    /// [`monotonic_ns_now`] when the event was appended.
    pub monotonic_ns: i64,
    /// The event's body, kept out of the payload and encoded as the row is written, `None` when it
    /// carries none.
    pub content_payload: Option<StoredBody>,
}

/// Why a row was not written.
#[derive(Debug, thiserror::Error)]
pub enum SessionEventInsertError {
    /// A transfer has closed admission on this computer.
    #[error("{READ_ONLY}")]
    ReadOnly,
    /// SQLite refused a statement, or the stored head is not an integer.
    #[error("the session_events row write failed")]
    Database(#[from] rusqlite::Error),
    /// The session's stored head has no next sequence a safe integer holds, so a further sequence
    /// would read back as another.
    #[error(
        "session {}'s head sequence {head} has no next sequence within the safe integers",
        .session_id
    )]
    NoNextSequence {
        /// The session.
        session_id: SessionId,
        /// Its stored head sequence.
        head: i64,
    },
    /// zstd refused to compress the event's body.
    #[error("the event's body could not be compressed")]
    BodyEncoding(#[source] std::io::Error),
}

/// Nanoseconds since the daemon's start on the monotonic clock, the value a row's `monotonic_ns`
/// stores.
pub fn monotonic_ns_now() -> i64 {
    i64::try_from(DAEMON_START.elapsed().as_nanos())
        .expect("an i64 of nanoseconds covers 292 years of uptime")
}

/// Inserts `row` at its session's next sequence on the writer's `connection`, its body encoded by
/// `encoder`, advances the session's projection cursor to it, and returns that sequence. Run inside
/// the writer's transaction; refuses when the stored head is not an integer or has no next safe
/// integer, or when zstd refuses the body.
pub fn insert_session_event(
    connection: &Connection,
    encoder: &mut BodyEncoder,
    row: &SessionEventRow,
) -> Result<SafeInt<0>, SessionEventInsertError> {
    let event = &*row.envelope;
    // Activation releases the incoming owner in the prelude of this same transaction.
    if !writable(connection, event.session_id())? {
        let Some(frozen) = &event.frozen_usage else {
            return Err(SessionEventInsertError::ReadOnly);
        };
        frozen.get_or_init(|| ());
    }
    let session_id = event.session_id().text();
    let run = event.run();
    let run_id = run.map(|run| run.run_id.text());
    let head: Option<i64> = connection
        .prepare_cached(HEAD_SEQUENCE_SQL)?
        .query_row([session_id.as_str()], |head_row| head_row.get(0))
        .optional()?;
    let sequence = match head {
        None => SafeInt::ZERO,
        Some(head) => head
            .checked_add(1)
            .and_then(|next| u64::try_from(next).ok())
            .and_then(SafeInt::new)
            .ok_or_else(|| SessionEventInsertError::NoNextSequence {
                session_id: event.session_id(),
                head,
            })?,
    };
    let stored_sequence = i64::from(sequence);
    // A piece with no run, a voice call's spoken answer, lands whole and always starts its row.
    let join_key = run_id.as_ref().and_then(|_| join_key_of(event));
    let patch_place = event.patch_part().map(|part| part.place);
    let joins_sequence: Option<i64> = match (&run_id, &join_key) {
        (Some(run_id), Some(join_key)) => joined_row(
            connection,
            &session_id,
            run_id,
            event.event_type(),
            join_key,
        )?,
        _ => None,
    };
    // An event that is no run's own but names one, an intervention naming its target, is filed
    // under that run.
    let target_run_id = run
        .is_none()
        .then(|| transcript_run_id_of(Some(event.payload())))
        .flatten();
    let tool_call_id = (run.is_some()
        && joins_sequence.is_none()
        && event.event_type() == SessionEventType::AgentToolCallCompleted)
        .then(|| event.payload().get(TOOL_CALL_ID_PAYLOAD_KEY))
        .flatten()
        .and_then(Value::as_str);
    let content_payload = row
        .content_payload
        .as_ref()
        .map(|body| encoder.encode(body))
        .transpose()
        .map_err(SessionEventInsertError::BodyEncoding)?;
    connection
        .prepare_cached(INSERT_SESSION_EVENT_SQL)?
        .execute(named_params! {
            "@id": event.id.as_str(),
            "@session_id": session_id.as_str(),
            "@sequence": stored_sequence,
            "@occurred_at": event.occurred_at.as_str(),
            "@monotonic_ns": row.monotonic_ns,
            "@category": event.category().as_str(),
            "@type": event.event_type().as_str(),
            "@actor": event.actor.as_ref().map(FreeFormText::as_str),
            "@payload": row.payload,
            "@correlation_id": event.correlation_id.as_ref().map(FreeFormText::as_str),
            "@causation_id": event.causation_id.as_ref().map(FreeFormText::as_str),
            "@version": event.version.as_str(),
            "@content_payload": content_payload,
            "@run_id": run_id.as_ref().map(UuidText::as_str),
            "@run_version": run.and_then(|run| run.run_version).map(i64::from),
            "@turn_number": run.and_then(|run| run.turn_number).map(i64::from),
            "@join_key": join_key,
            "@joins_sequence": joins_sequence,
            "@target_run_id": target_run_id,
            "@tool_call_id": tool_call_id,
            "@patch_file_index": patch_place.map(|place| stored_index(place.file_index)),
            "@patch_text_offset": patch_place
                .and_then(|place| place.text_offset)
                .map(stored_index),
            "@historical": event.historical,
            "@workflow_run_id": event.workflow_run_id().as_ref().map(UuidText::as_str),
        })?;
    // Runs for the service's own sentinel session too, whose cursor is written and never read.
    connection
        .prepare_cached(&ADVANCE_PROJECTION_CURSOR_SQL)?
        .execute(named_params! {
            "@id": mint_uuid_v7().to_string(),
            "@session_id": session_id.as_str(),
            "@last_sequence": stored_sequence,
        })?;
    Ok(sequence)
}

/// The open row this piece would join now. Recovery uses the same owner, block and
/// row-ending check as the writer. Fails on a database read error.
pub(super) fn joined_row(
    connection: &Connection,
    session_id: &UuidText,
    run_id: &UuidText,
    event_type: SessionEventType,
    join_key: &str,
) -> rusqlite::Result<Option<i64>> {
    connection
        .prepare_cached(&JOINED_ROW_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.as_str(),
                "@run_id": run_id.as_str(),
                "@type": event_type.as_str(),
                "@join_key": join_key,
            },
            |joined| joined.get(0),
        )
        .optional()
}

/// The native block of a reply or thought. Fails if a stored block is malformed.
pub fn provider_block_of(
    kind: SessionEventType,
    payload: &Map<String, Value>,
) -> Result<Option<ProviderBlock>, serde_json::Error> {
    if !matches!(
        kind,
        SessionEventType::AgentMessageSent | SessionEventType::AgentThinkingUpdated
    ) {
        return Ok(None);
    }
    payload
        .get(PROVIDER_BLOCK_PAYLOAD_KEY)
        .map(ProviderBlock::deserialize)
        .transpose()
}

/// The provider message and block, including the response attempt, identify one prose row.
pub(super) fn prose_key(payload: &Map<String, Value>) -> String {
    serde_json::to_string(&(
        payload.get(PROVIDER_MESSAGE_ID_PAYLOAD_KEY),
        payload.get(PROVIDER_BLOCK_PAYLOAD_KEY),
    ))
    .expect("two JSON values serialize")
}

/// The key a piece of a run's reply or reasoning joins its row by: its provider message's id and
/// content block, as one JSON text; for a tool completion that names patched files, its own id,
/// and for each stored part of its files, that completion's id; `None` for every other event.
fn join_key_of(event: &UnsequencedEventEnvelope) -> Option<String> {
    if let Some(part) = event.patch_part() {
        return Some(part.completion_id.as_str().to_owned());
    }
    let payload = event.payload();
    if matches!(
        event.event_type(),
        SessionEventType::AgentMessageSent | SessionEventType::AgentThinkingUpdated
    ) {
        return Some(prose_key(payload));
    }
    event
        .is_patch_bearing()
        .then(|| event.id.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rusqlite::params;
    use serde_json::{Value, json};
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_contracts::wire::integer::MAX_SAFE_SIGNED_INTEGER;

    use super::{SessionEventInsertError, insert_session_event};
    use crate::database::schema::schema_parts;
    use crate::database::writer::test_file::{TestDatabase, session_event_row, test_session_id};
    use crate::events::content::codec::BodyEncoder;
    use crate::events::session::read::SessionEventReads;
    use crate::events::test_log::{AT, SessionTestLog};
    use crate::transcript::rejoin::RowReads;

    // The row each of `sequences` joins, `None` for an anchor.
    fn joins_of(reader: &rusqlite::Connection, sequences: &[i64]) -> Vec<Option<i64>> {
        sequences
            .iter()
            .map(|sequence| {
                reader
                    .query_row(
                        "SELECT joins_sequence FROM session_events WHERE sequence = ?1",
                        [sequence],
                        |row| row.get(0),
                    )
                    .expect("the test reads the stamp")
            })
            .collect()
    }

    // Killed by a join key without the piece's block: a later block of the message, such as its
    // text after a tool call, or a retried response's block under the same message id, joining
    // the first block's row.
    #[test]
    fn a_piece_joins_only_its_own_block_of_its_own_response() {
        let log = SessionTestLog::new(schema_parts());
        let (anchor, _) = log.reply("m1", Some((0, 1)), "First ");
        let (joined, _) = log.reply("m1", Some((0, 1)), "block.");
        let (later_block, _) = log.reply("m1", Some((2, 1)), "After the tool call.");
        let (retried, _) = log.reply("m1", Some((0, 2)), "Retried.");

        let joins = joins_of(&log.reader(), &[anchor, joined, later_block, retried]);

        assert_eq!(joins, [None, Some(anchor), None, None]);
    }

    // Killed by the guard checking the head rather than its successor, which fails the write on
    // the log's unique sequence as a database error, and by a sequence past the safe integers
    // being written.
    #[test]
    fn a_session_at_the_highest_safe_sequence_refuses_the_next_event_and_writes_nothing() {
        let database = TestDatabase::new(schema_parts());
        let connection = database.opener()().expect("the test creates its database");
        let session_id = test_session_id();
        connection
            .execute(
                "INSERT INTO session_events
                   (id, session_id, sequence, occurred_at, monotonic_ns, category, type, payload)
                 VALUES (?1, ?2, ?3, ?4, 0, 'sessionLifecycle', 'session.created', '{}')",
                params![
                    mint_uuid_v7().to_string(),
                    session_id.text().as_str(),
                    MAX_SAFE_SIGNED_INTEGER,
                    WireInstant::now().as_str(),
                ],
            )
            .expect("the test writes the session's head");

        let refusal = insert_session_event(
            &connection,
            &mut BodyEncoder::new(),
            &session_event_row(&session_id),
        )
        .expect_err("no sequence follows the highest safe one");

        assert!(
            matches!(
                refusal,
                SessionEventInsertError::NoNextSequence { session_id: refused, head }
                    if refused == session_id && head == MAX_SAFE_SIGNED_INTEGER
            ),
            "{refusal:?}"
        );
        let (rows, cursors): (i64, i64) = connection
            .query_row(
                "SELECT (SELECT count(*) FROM session_events WHERE session_id = ?1),
                        (SELECT count(*) FROM projection_cursors WHERE session_id = ?1)",
                [session_id.text().as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the test reads what was written");
        assert_eq!((rows, cursors), (1, 0));
    }

    #[derive(Clone, Copy, Debug)]
    enum ReplyRun {
        Lead,
        Helper,
        NumberedHelper,
    }

    // A provider helper with no numbered turn must finish its last reply at completion.
    // An open turn still accepts late pieces after its run ends. The read and the next write
    // must agree on which rows are open, even when another run uses the same key.
    #[rstest]
    #[case::a_rollback(
        ReplyRun::Lead,
        "agent.run.rolledBack",
        json!({ "runVersion": 2, "targetPosition": 0 }),
        true
    )]
    #[case::a_turn_end(
        ReplyRun::Lead,
        "agent.turn.completed",
        json!({ "runVersion": 1, "turnNumber": 1 }),
        true
    )]
    #[case::a_run_end(
        ReplyRun::Lead,
        "agent.run.completed",
        json!({ "runVersion": 2, "previousState": "running", "newState": "completed" }),
        false
    )]
    #[case::a_helper_end_without_a_turn(
        ReplyRun::Helper,
        "agent.run.completed",
        json!({ "runVersion": 2, "previousState": "running", "newState": "completed" }),
        true
    )]
    #[case::a_helper_end_before_its_turn_end(
        ReplyRun::NumberedHelper,
        "agent.run.completed",
        json!({ "runVersion": 2, "previousState": "running", "newState": "completed" }),
        false
    )]
    fn an_event_ending_a_row_ends_the_rejoin_of_its_key(
        #[case] run: ReplyRun,
        #[case] ending_type: &str,
        #[case] mut ending_payload: Value,
        #[case] is_row_ending: bool,
    ) {
        let log = SessionTestLog::new(schema_parts());
        let other_run = RunId::try_from(mint_uuid_v7()).expect("a run id");
        if matches!(run, ReplyRun::Helper | ReplyRun::NumberedHelper) {
            log.run_queued(log.run_id, Some(other_run));
        }
        if matches!(run, ReplyRun::NumberedHelper) {
            log.write(
                json!({
                    "type": "agent.turn.started",
                    "payload": {
                        "sessionId": log.session_id,
                        "runId": log.run_id,
                        "runVersion": 1,
                        "turnNumber": 1,
                    },
                }),
                None,
            );
        }
        let (anchor, _) = log.reply("m1", Some((0, 1)), "Before ");
        let (joined, _) = log.reply("m1", Some((0, 1)), "the end.");
        let (other, _) = log.piece(
            "agent.message.sent",
            other_run,
            "m1",
            Some((0, 1)),
            "Elsewhere.",
            AT,
        );
        ending_payload["sessionId"] = json!(log.session_id);
        ending_payload["runId"] = json!(log.run_id);
        let (ending, _) = log.write(
            json!({ "type": ending_type, "payload": ending_payload }),
            None,
        );
        let (after, _) = log.reply("m1", Some((0, 1)), "After the end.");

        let reader = log.reader();
        let joins = joins_of(&reader, &[anchor, joined, other, after]);
        let after_joins = (!is_row_ending).then_some(anchor);
        assert_eq!(joins, [None, Some(anchor), None, after_joins]);
        let reads = SessionEventReads::new(&reader, &|_: &SessionId| None);
        let rows = RowReads::new(&reads, &reader, &log.session_id);
        let unended = rows
            .unended_rows(&[(anchor, joined)], ending)
            .expect("the rows read");
        assert_eq!(unended.is_empty(), is_row_ending, "{unended:?}");

        let row_sequences: Vec<i64> = rows
            .rows_after(anchor - 1, None, 10)
            .expect("the rows read")
            .iter()
            .map(|row| i64::from(row.sequence))
            .collect();
        let members = rows
            .row_members(&row_sequences, after, i64::MAX)
            .expect("the rows' pieces read");
        let bodies: Vec<String> = row_sequences
            .iter()
            .map(|sequence| {
                members
                    .get(sequence)
                    .into_iter()
                    .flatten()
                    .filter_map(|member| member.text.as_deref())
                    .collect()
            })
            .collect();
        let expected: &[&str] = if is_row_ending {
            &["Before the end.", "Elsewhere.", "", "After the end."]
        } else {
            &["Before the end.After the end.", "Elsewhere.", ""]
        };
        assert_eq!(bodies, expected);
    }
}
