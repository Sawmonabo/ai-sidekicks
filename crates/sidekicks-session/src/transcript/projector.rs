//! One session's event log read as transcript rows. Every event of a run is stamped with its run
//! position, its execution epoch and, when an undo rolled it back, the superseded marker; a
//! `agent.run.rolledBack` becomes the typed boundary row; an event naming no run is a general row.
//! A reply or reasoning the provider sent in pieces is one row, standing at its first piece, its
//! body the pieces joined through the read's head; a tool completion stored in parts of its
//! patched files is one row the same way. Every row carries its body, read for the whole
//! window in one statement; a large body is read as its size alone, so a page of large outputs
//! costs no more than their lengths. A reply drawn as markdown carries its block starts, only
//! those no later text can move while it is still arriving, or why its cut failed. A row of a tool
//! call the session's driver reads as a change to the agent's task list stands as no row.

use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::event_cursor::encode_event_cursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::content::TranscriptRowContent;
use sidekicks_contracts::transcript::limits::TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES;
use sidekicks_contracts::transcript::row::{
    RollbackBoundaryType, RunLifecycleCategory, RunScopedTranscriptEntry, TranscriptEntry,
    TranscriptOmittedPatch, TranscriptReadRow, TranscriptRollbackBoundary,
};
use sidekicks_contracts::wire::instant::{NotAnInstant, WireInstant};
use sidekicks_contracts::wire::integer::count_bound;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_store::events::session::read::{
    MalformedStoredEventError, MalformedStoredEventFault, SessionEventReads, readable_event_sql,
    session_read_bound,
};
use sidekicks_store::transcript::rejoin::{RowReads, joined_body_of, joined_row_content_of};
use sidekicks_store::transcript::whole_patch::OMITTED_PATCHES_PAYLOAD_KEY;

use crate::messaging::exchanges::ended_exchange_sql;
use crate::run::agent::read_session_lead;
use crate::service::ProviderDriverLookup;
use crate::transcript::block_cut::{BlockParse, prose_body_of, with_block_starts};
use crate::transcript::task_list_call::is_task_list_call;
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
/// session's reads stop. An event of a tool call the driver `driver_of` answers for the session's
/// provider reads as a task-list change stands as no row; a session whose provider no driver
/// answers keeps every row. Fails with [`TranscriptProjectionError::Attribution`] on an
/// `agent.run.rolledBack` that does not match its contract or a seed read that fails, with
/// [`TranscriptProjectionError::Database`] when the bodies' or the session's provider's read
/// fails, and with [`TranscriptProjectionError::Malformed`] on a tool completion whose list of
/// left-out files does not read.
pub(crate) fn project_window<DamagedFrom>(
    reader: &Connection,
    read_damaged_from_sequence: DamagedFrom,
    driver_of: &ProviderDriverLookup,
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
    let task_list_driver = read_session_lead(reader, session_id, read_bound)?
        .and_then(|lead| driver_of(&lead.binding.provider_name));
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
            match is_exchange_interruption(reader, session_id, event, read_bound) {
                Ok(true) => return None,
                Ok(false) => {}
                Err(error) => return Some(Err(error.into())),
            }
            // A body too large to travel is not loaded, so the call is asked without it.
            let body = match &content {
                TranscriptRowContent::Available { body, .. } => Some(body.as_str()),
                TranscriptRowContent::Unavailable { .. } | TranscriptRowContent::Large { .. } => {
                    None
                }
            };
            let is_dropped = task_list_driver
                .as_deref()
                .is_some_and(|driver| is_task_list_call(driver, event, body));
            (!is_dropped).then(|| row_of(event, attributed, content))
        })
        .collect()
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

fn row_of(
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
            content,
            category: event.category,
            event_type: event.event_type.0.clone(),
            payload: event.payload.clone(),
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
            content,
            category: event.category,
            event_type: event.event_type.0.clone(),
            run_id: stamp.run_id,
            position: stamp.position,
            epoch: stamp.epoch,
            superseded: stamp.superseded,
            unseen: stamp.unseen,
            payload: event.payload.clone(),
        }),
    })
}

/// The patches a tool completion's row names as left out.
type OmittedPatches = BoundedVec<TranscriptOmittedPatch, 1, { usize::MAX }>;

// The patches a tool completion's row leaves out: every file its producer named, when its body is
// too large to travel with the row and the list names one. A list that does not read is a malformed
// stored row.
fn omitted_patches_of(
    event: &EventEnvelope,
    content: &TranscriptRowContent,
) -> Result<Option<OmittedPatches>, MalformedStoredEventError> {
    if event.event_type.0.as_str() != SessionEventType::AgentToolCallCompleted.as_str()
        || !matches!(content, TranscriptRowContent::Large { .. })
    {
        return Ok(None);
    }
    let Some(patches) = event.payload.get(OMITTED_PATCHES_PAYLOAD_KEY) else {
        return Ok(None);
    };
    if patches.as_array().is_some_and(Vec::is_empty) {
        return Ok(None);
    }
    serde_json::from_value(patches.clone())
        .map(Some)
        .map_err(|cause| MalformedStoredEventError {
            event_id: event.id.as_str().to_owned(),
            session_id: event.session_id.to_string(),
            sequence: i64::from(event.sequence),
            fault: MalformedStoredEventFault::Column {
                column: "payload",
                cause: Some(Box::new(cause)),
            },
        })
}
