//! A child keeps the person's message. Its acceptance may name a different run, and an edit
//! or cancellation names no run. The original queue ID links those events even across pages.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use rusqlite::named_params;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::count_entries_fitting_one_frame;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::limits::TRANSCRIPT_READ_LIMIT_MAX;
use sidekicks_contracts::transcript::operations::{
    CHILD_QUEUE_OUTCOMES, ReadEntries, child_queue_outcome, child_queue_send,
};
use sidekicks_contracts::transcript::row::TranscriptReadRow;
use sidekicks_contracts::transcript::run_facts::USER_MESSAGE_EVENT_TYPE;
use sidekicks_contracts::transcript::turn_attribution::QUEUE_ITEM_ID_PAYLOAD_KEY;
use sidekicks_contracts::wire::integer::count_bound;
use sidekicks_store::database::schema::{SESSION_EVENTS_RUN_INDEX, SchemaPart};
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::events::session::read::{
    SELECTED_COLUMNS, SessionEventReads, SessionLogReadError, readable_event_sql,
};

static OUTCOMES: LazyLock<String> =
    LazyLock::new(|| sql_list_of(CHILD_QUEUE_OUTCOMES.map(SessionEventType::as_str)));

/// Seek the outcome of one send without walking the session beyond this page.
pub(crate) fn schema_part() -> SchemaPart {
    SchemaPart::new(
        "child_queue_outcomes",
        format!(
            "CREATE INDEX idx_child_queue_outcomes ON session_events(
                 session_id, json_extract(payload, '$.{QUEUE_ITEM_ID_PAYLOAD_KEY}'), sequence)
               WHERE json_valid(payload) AND type IN ({});",
            *OUTCOMES,
        ),
    )
}

/// Look up only this child's sends, including those before the cursor. A receipt already filed
/// under the child comes back through the main run lookup.
pub(super) fn outcomes_sql() -> String {
    format!(
        "SELECT outcome.* FROM session_events AS sent INDEXED BY {SESSION_EVENTS_RUN_INDEX}
         CROSS JOIN session_events AS outcome
          WHERE sent.session_id = @session_id AND sent.type = '{USER_MESSAGE_EVENT_TYPE}'
            AND sent.run_id IS NOT NULL AND sent.run_id IN own AND {sent} AND json_valid(sent.payload)
            AND outcome.session_id = sent.session_id
            AND json_valid(outcome.payload) AND outcome.type IN ({types})
            AND json_extract(outcome.payload, '$.{key}') = json_extract(sent.payload, '$.{key}')
            AND outcome.sequence > @after_position AND outcome.sequence > sent.sequence
            AND outcome.target_run_id IS NULL
            AND (outcome.run_id IS NULL OR outcome.run_id NOT IN own)",
        sent = readable_event_sql("sent"),
        types = *OUTCOMES,
        key = QUEUE_ITEM_ID_PAYLOAD_KEY,
    )
}

/// Look beyond a continuing page only for its own messages. A fork's queue rows are all marked
/// admitted, so only the original events say which messages the person removed or replaced.
pub(super) fn later_outcomes<DamagedFrom>(
    reads: &SessionEventReads<'_, DamagedFrom>,
    session: SessionId,
    rows: &[TranscriptReadRow],
    after: i64,
) -> Result<Vec<EventEnvelope>, SessionLogReadError>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64>,
{
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT {SELECTED_COLUMNS} FROM session_events AS event
              WHERE event.session_id = @session_id AND event.sequence > @after
                AND json_valid(event.payload) AND event.type IN ({})
                AND json_extract(event.payload, '$.{QUEUE_ITEM_ID_PAYLOAD_KEY}')
                    IN (SELECT value FROM json_each(@items))
                AND {}
              ORDER BY event.sequence LIMIT @count",
            *OUTCOMES,
            readable_event_sql("event"),
        )
    });
    let mut items: HashSet<_> = rows.iter().filter_map(child_queue_send).collect();
    for item in rows.iter().filter_map(child_queue_outcome) {
        items.remove(&item);
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<_> = items.into_iter().map(|(_, id)| id).collect();
    reads.read_envelopes(
        &SQL,
        named_params! {
            "@session_id": session.text().as_str(),
            "@after": after,
            "@items": serde_json::to_string(&items).expect("queue IDs serialize"),
            "@read_bound": reads.read_bound(&session, None),
            "@count": count_bound(items.len()),
        },
    )
}

/// Charge each outcome with its send, once, wherever the page ends. If the cut falls between
/// them, carry the outcome separately while leaving the cursor before all unread entries.
pub(super) fn fit_page(
    rows: &mut Vec<TranscriptReadRow>,
    later: Vec<TranscriptReadRow>,
    budget: usize,
) -> Option<ReadEntries<1>> {
    let mut outcomes: HashMap<_, _> = rows
        .iter()
        .chain(&later)
        .filter_map(|row| Some((child_queue_outcome(row)?, row)))
        .collect();
    let mut charged = Vec::with_capacity(rows.len() + later.len());
    let mut ends = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        if child_queue_outcome(row).is_none_or(|id| outcomes.remove(&id).is_some()) {
            charged.push(row);
        }
        if let Some(outcome) = child_queue_send(row).and_then(|id| outcomes.remove(&id)) {
            charged.push(outcome);
        }
        ends.push(charged.len());
    }
    // Splitting one JSON array into two costs one extra pair of brackets. The three arrays
    // (earlier runs, entries and outcomes) also share the enclosing brackets and two commas.
    let count = count_entries_fitting_one_frame(
        &charged,
        TRANSCRIPT_READ_LIMIT_MAX,
        budget.saturating_sub(6),
        json_utf8_byte_length,
    )
    .expect("transcript rows serialize");
    let keep = ends
        .partition_point(|end| *end <= count)
        .max(1)
        .min(rows.len());
    let mut waiting: HashSet<_> = rows[..keep].iter().filter_map(child_queue_send).collect();
    let outcomes: Vec<_> = rows
        .drain(keep..)
        .chain(later)
        .filter(|row| child_queue_outcome(row).is_some_and(|id| waiting.remove(&id)))
        .collect();
    ReadEntries::new(outcomes)
}
