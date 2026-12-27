//! One session's event log read as transcript rows. Every event of a run is stamped with its run
//! position, its execution epoch and, when an undo rolled it back, the superseded marker; a
//! `agent.run.rolledBack` becomes the typed boundary row; an event naming no run is a general row.
//! A reply or reasoning the provider sent in pieces is one row, standing at its first piece, its
//! body the pieces joined through the read's head; a tool completion stored in parts of its
//! patched files is one row the same way. Every row carries its body, read for the whole
//! window in one statement; a large body is read as its size alone, so a page of large outputs
//! costs no more than their lengths. A reply drawn as markdown carries its block starts, only
//! those no later text can move while it is still arriving, or why its cut failed. Native task
//! operations are omitted, as is the landing notice for a refused current-account move.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde_json::{Map, Value};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::jsonrpc::byte_length::fits_budget;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::session::event_cursor::encode_event_cursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::tool::SESSION_TOOL_SUBJECT_PAYLOAD_KEY;
use sidekicks_contracts::transcript::content::TranscriptRowContent;
use sidekicks_contracts::transcript::limits::TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES;
use sidekicks_contracts::transcript::row::{
    RollbackBoundaryType, RunLifecycleCategory, RunScopedTranscriptEntry, TranscriptEntry,
    TranscriptReadRow, TranscriptRollbackBoundary,
};
use sidekicks_contracts::wire::instant::{NotAnInstant, WireInstant};
use sidekicks_contracts::wire::integer::count_bound;
use sidekicks_store::database::stored_column::json_object_column;
use sidekicks_store::events::content::codec::stored_body_place_sql;
use sidekicks_store::events::session::read::{
    MalformedStoredEventError, MalformedStoredEventFault, SessionEventReads, readable_event_sql,
    session_read_bound,
};
use sidekicks_store::transcript::rejoin::{RowReads, joined_body_of, joined_row_content_of};
use sidekicks_store::transcript::whole_patch::{
    OmittedPatches, PATCH_OUTPUT_PAYLOAD_KEY, named_patches,
};

use crate::agents::projection::is_refused_account_move;
use crate::messaging::exchanges::ended_exchange_sql;
use crate::transcript::block_cut::{BlockParse, prose_body_of, with_block_starts};
use crate::transcript::task_list_call::is_task_list_call;
use crate::transcript::tool::{imported_subject, stored_subject};
use crate::transcript::turn_attribution::{
    RunEventAttribution, RunTurnReads, SessionTurnAttribution, TurnAttributionError,
};

// An exchange can lie on another page, on either side of its provider's interruption.
static ENDED_EXCHANGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {}",
        ended_exchange_sql(
            "@session_id",
            "@run_id",
            "@turn_number",
            &readable_event_sql("exchange")
        )
    )
});

/// The most UTF-8 bytes a row's body is read with its row: a JSON string takes its text's bytes
/// plus its two quotes, so a longer body cannot travel inline and is read as its size alone.
pub(crate) const TRANSCRIPT_ROW_BODY_INLINE_MAX_UTF8_BYTES: i64 =
    count_bound(TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES - 2);

/// Why a window of events could not be projected into rows.
#[derive(Debug, thiserror::Error)]
pub enum TranscriptProjectionError {
    /// SQLite refused the bodies' read, or a stored size is not a safe integer.
    #[error("the read of a transcript window's bodies failed")]
    Database(#[from] rusqlite::Error),
    /// An event could not be attributed to its turn.
    #[error(transparent)]
    Attribution(#[from] TurnAttributionError),
    /// A stored row does not hold its event's form: a tool completion's list of the files it
    /// left out does not read.
    #[error(transparent)]
    Malformed(#[from] MalformedStoredEventError),
    /// A provider binding change could not be read to check its settlement.
    #[error(transparent)]
    Event(#[from] SessionEventReadError),
    /// An event's stored time is not an instant with its seconds and offset, which only a write
    /// outside the append path can leave.
    #[error("the event at sequence {sequence} holds a time that is not a full instant")]
    OccurredAt {
        /// The event's sequence.
        sequence: u64,
        /// Why the time is not an instant.
        #[source]
        cause: NotAnInstant,
    },
}

/// One row per event of `rows`, events of `session_id`'s log that each stand as a row, in
/// ascending order, each stamped and carrying its body joined through `head`, read on `reader`, a
/// reply's cut into blocks by `parse`; `read_damaged_from_sequence` answers where a damaged
/// session's reads stop. Native task-list calls are omitted. Fails with
/// [`TranscriptProjectionError::Attribution`] on a malformed `agent.run.rolledBack` or a failed
/// seed read, [`TranscriptProjectionError::Database`] on a failed database read, and
/// [`TranscriptProjectionError::Malformed`] on an unreadable list of omitted files or
/// [`TranscriptProjectionError::Event`] on an unreadable binding change.
pub(crate) fn project_window<DamagedFrom>(
    reader: &Connection,
    read_damaged_from_sequence: DamagedFrom,
    session_id: &SessionId,
    rows: &[EventEnvelope],
    head: i64,
    parse: BlockParse,
) -> Result<Vec<TranscriptReadRow>, TranscriptProjectionError>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64>,
{
    let session_reads = SessionEventReads::new(reader, &read_damaged_from_sequence);
    let row_sequences: Vec<i64> = rows.iter().map(|row| i64::from(row.sequence)).collect();
    let row_reads = RowReads::new(&session_reads, reader, session_id);
    let mut members_by_row = row_reads.row_members(
        &row_sequences,
        head,
        TRANSCRIPT_ROW_BODY_INLINE_MAX_UTF8_BYTES,
    )?;
    // The replies whose text travels and may be cut into blocks, each with its last piece, so the
    // ones still arriving are cut holding back their last blocks.
    let prose_rows: Vec<(i64, i64)> = rows
        .iter()
        .filter(|event| prose_body_of(event.event_type.0.as_str(), &event.payload).is_some())
        .filter_map(|event| {
            let sequence = i64::from(event.sequence);
            let members = members_by_row.get(&sequence)?;
            let last = members.last()?;
            members
                .iter()
                .all(|member| member.text.is_some())
                .then_some((sequence, last.sequence))
        })
        .collect();
    let unended_rows = row_reads.unended_rows(&prose_rows, head)?;
    let read_bound = session_read_bound(&read_damaged_from_sequence, session_id, None);
    let reads = RunTurnReads::new(reader, &read_damaged_from_sequence);
    let mut attribution = SessionTurnAttribution::new(*session_id);
    rows.iter()
        .filter_map(|event| {
            let sequence = i64::from(event.sequence);
            let body = members_by_row.remove(&sequence).and_then(joined_body_of);
            let content = with_block_starts(
                joined_row_content_of(&event.payload, body.as_ref()),
                prose_body_of(event.event_type.0.as_str(), &event.payload),
                !unended_rows.contains(&sequence),
                parse,
            );
            // Every event is attributed, a dropped one too, so the fold holds what the log holds.
            let attributed = match attribution.attribute(&reads, event) {
                Ok(attributed) => attributed,
                Err(error) => return Some(Err(TranscriptProjectionError::from(error))),
            };
            match is_omitted(reader, session_id, event, read_bound) {
                Ok(true) => None,
                Ok(false) => Some(row_of(reader, event, attributed, content)),
                Err(error) => Some(Err(error)),
            }
        })
        .collect()
}

fn is_omitted(
    reader: &Connection,
    session_id: &SessionId,
    event: &EventEnvelope,
    read_bound: i64,
) -> Result<bool, TranscriptProjectionError> {
    if event.event_type.as_str() == SessionEventType::AgentProviderBindingChanged.as_str()
        && let SessionEvent::AgentProviderBindingChanged(change) =
            SessionEvent::from_envelope(event)?
        && change.session_id == *session_id
    {
        return Ok(is_refused_account_move(
            reader,
            &change,
            i64::from(event.sequence),
            read_bound,
        )?);
    }
    Ok(
        is_task_list_call(event)
            || is_exchange_interruption(reader, session_id, event, read_bound)?,
    )
}

fn is_exchange_interruption(
    reader: &Connection,
    session_id: &SessionId,
    event: &EventEnvelope,
    read_bound: i64,
) -> rusqlite::Result<bool> {
    if event.event_type.0.as_str() != SessionEventType::AgentTurnInterrupted.as_str()
        || event.payload.contains_key("cause")
    {
        return Ok(false);
    }
    reader.prepare_cached(&ENDED_EXCHANGE_SQL)?.query_row(
        named_params! {
            "@session_id": session_id.text().as_str(),
            "@run_id": event.payload.get("runId").and_then(serde_json::Value::as_str),
            "@turn_number": event.payload.get("turnNumber").and_then(serde_json::Value::as_i64),
            "@read_bound": read_bound,
        },
        |row| row.get(0),
    )
}

// A terminal import has no hosted call update. Keep the original input for
// the model and expose only the same subject as Find and a nested read.
fn invocation_subject(
    reader: &Connection,
    event: &EventEnvelope,
    content: &TranscriptRowContent,
) -> rusqlite::Result<String> {
    match content {
        TranscriptRowContent::Available { body, .. } => Ok(imported_subject(body.as_str())),
        TranscriptRowContent::Large { .. } => {
            static INPUT: LazyLock<String> = LazyLock::new(|| {
                format!(
                    "SELECT {} FROM session_events AS opening
                      WHERE opening.session_id = ?1 AND opening.id = ?2",
                    stored_body_place_sql("opening")
                )
            });
            reader.prepare_cached(&INPUT)?.query_row(
                [event.session_id.text().as_str(), event.id.as_str()],
                |row| stored_subject(reader, row, 0),
            )
        }
        TranscriptRowContent::Unavailable { .. } => Ok(String::new()),
    }
}

// A projected row can recover visible text without changing the event log.
fn row_payload(
    reader: &Connection,
    event: &EventEnvelope,
    content: &TranscriptRowContent,
) -> rusqlite::Result<Map<String, Value>> {
    let mut payload = event.payload.clone();
    if event.event_type.as_str() == SessionEventType::AgentToolCallInvoked.as_str()
        && payload
            .get("action")
            .and_then(|action| action.get("appToolFamily"))
            .and_then(Value::as_str)
            == Some("session")
    {
        let subject = invocation_subject(reader, event, content)?;
        // Leave space for the inline body and the row's envelope on this page.
        if !subject.is_empty()
            && fits_budget(
                &(&payload, &subject),
                PAGE_MAX_BYTES - TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES,
            )
            .is_ok()
        {
            payload.insert(
                SESSION_TOOL_SUBJECT_PAYLOAD_KEY.into(),
                Value::String(subject),
            );
        }
        return Ok(payload);
    }
    // A paused receiver kept the words in its earlier queue event. That event may
    // be outside this window. Resolve only the same endpoint's readable prior body.
    if event.event_type.as_str() != SessionEventType::SessionToolUpdated.as_str()
        || payload.contains_key("content")
        || !matches!(
            payload.get("state").and_then(Value::as_str),
            Some("queued" | "delivered" | "replied")
        )
        || payload.get("targetSessionId").and_then(Value::as_str)
            != Some(event.session_id.text().as_str())
    {
        return Ok(payload);
    }
    static MESSAGE_BODY: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT original.payload FROM session_events AS original
         WHERE original.session_id = @session AND original.type = @type
           AND original.correlation_id = @message AND {}
           AND json_extract(original.payload, '$.messageId') = @message
           AND json_extract(original.payload, '$.sourceSessionId') = @source
           AND json_extract(original.payload, '$.targetSessionId') = @session
           AND json_type(original.payload, '$.content') IS NOT NULL
         ORDER BY original.sequence LIMIT 1",
            readable_event_sql("original")
        )
    });
    let original = reader
        .prepare_cached(&MESSAGE_BODY)?
        .query_row(
            named_params! {
                "@session": event.session_id.text().as_str(),
                "@type": event.event_type.as_str(),
                "@read_bound": i64::from(event.sequence),
                "@message": payload.get("messageId").and_then(Value::as_str),
                "@source": payload.get("sourceSessionId").and_then(Value::as_str),
            },
            |row| json_object_column(row, 0),
        )
        .optional()?;
    if let Some(mut original) = original {
        for member in ["content", "attachments"] {
            if let Some(value) = original.remove(member) {
                payload.insert(member.to_owned(), value);
            }
        }
    }
    Ok(payload)
}

fn row_of(
    reader: &Connection,
    event: &EventEnvelope,
    attributed: Option<RunEventAttribution>,
    content: TranscriptRowContent,
) -> Result<TranscriptReadRow, TranscriptProjectionError> {
    let omitted_patches = omitted_patches_of(event, &content)?;
    let timestamp =
        WireInstant::try_from(event.occurred_at.as_str().to_owned()).map_err(|cause| {
            TranscriptProjectionError::OccurredAt {
                sequence: event.sequence.get(),
                cause,
            }
        })?;
    let cursor = encode_event_cursor(i64::from(event.sequence))
        .expect("an envelope's sequence is a safe integer");
    // A system event names no actor, which the row leaves out.
    let actor = event.actor.clone().flatten();
    let Some(RunEventAttribution { stamp, rollback }) = attributed else {
        return Ok(TranscriptReadRow::General(TranscriptEntry {
            id: event.id.clone(),
            session_id: event.session_id,
            sequence: event.sequence,
            cursor,
            actor,
            timestamp,
            child_run_summary: None,
            omitted_patches,
            payload: row_payload(reader, event, &content)?,
            content,
            category: event.category,
            event_type: event.event_type.0.clone(),
        }));
    };
    Ok(match rollback {
        Some(rollback) => TranscriptReadRow::RollbackBoundary(TranscriptRollbackBoundary {
            id: event.id.clone(),
            session_id: event.session_id,
            sequence: event.sequence,
            cursor,
            actor,
            timestamp,
            child_run_summary: None,
            omitted_patches,
            content,
            category: RunLifecycleCategory::Value,
            event_type: RollbackBoundaryType::Value,
            run_id: stamp.run_id,
            position: stamp.position,
            epoch: stamp.epoch,
            superseded: stamp.superseded,
            unseen: stamp.unseen,
            payload: rollback,
        }),
        None => TranscriptReadRow::Run(RunScopedTranscriptEntry {
            id: event.id.clone(),
            session_id: event.session_id,
            sequence: event.sequence,
            cursor,
            actor,
            timestamp,
            child_run_summary: None,
            omitted_patches,
            payload: row_payload(reader, event, &content)?,
            content,
            category: event.category,
            event_type: event.event_type.0.clone(),
            run_id: stamp.run_id,
            position: stamp.position,
            epoch: stamp.epoch,
            superseded: stamp.superseded,
            unseen: stamp.unseen,
        }),
    })
}

// Only a small, available patch-only body already carries its files. A completion with
// printed output keeps every patch separate even when the output itself travels inline.
fn omitted_patches_of(
    event: &EventEnvelope,
    content: &TranscriptRowContent,
) -> Result<Option<OmittedPatches>, MalformedStoredEventError> {
    if event.event_type.0.as_str() != SessionEventType::AgentToolCallCompleted.as_str()
        || (matches!(content, TranscriptRowContent::Available { .. })
            && !event.payload.contains_key(PATCH_OUTPUT_PAYLOAD_KEY))
    {
        return Ok(None);
    }
    named_patches(&event.payload).map_err(|cause| MalformedStoredEventError {
        event_id: event.id.as_str().to_owned(),
        session_id: event.session_id.to_string(),
        sequence: i64::from(event.sequence),
        fault: MalformedStoredEventFault::Column {
            column: "payload",
            cause: Some(Box::new(cause)),
        },
    })
}
