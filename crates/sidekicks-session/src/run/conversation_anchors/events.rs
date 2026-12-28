//! Read the two anchor passes in log order, without materializing delivery bodies.

use std::sync::LazyLock;

use rusqlite::{Transaction, named_params};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageUpdatedPayload;
use sidekicks_store::events::session::read::{
    SELECTED_COLUMNS, SessionEventFilter, SessionEventReads, readable_event_sql,
};
use sidekicks_store::transcript::rejoin::stored_patch_part_sql;

use super::{
    ANCHOR_EVENT_TYPES, ConversationAnchorsReadError, RECOVERY_EVENT_TYPES, RecoveryPrefix,
    SESSION_TOOL,
};
use crate::messaging::paused_queue::{delivery_metadata_sql, receiver_opening};

// Session tool calls are not receipts. A receipt needs its route and state,
// even if a large reminder or task result was stored inline on that event.
static ANCHORS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {SELECTED_COLUMNS} FROM (
            SELECT id, session_id, sequence, occurred_at, category, type, actor,
                   CASE WHEN type = @tool THEN {} ELSE payload END AS payload,
                   correlation_id, causation_id, version
              FROM session_events AS source
             WHERE session_id = @session AND sequence > @last
               AND type IN (SELECT value FROM json_each(@types))
               AND {} AND NOT {}
               AND (type != @tool OR json_type(source.payload, '$.messageId') IS NOT NULL)
        ) AS event ORDER BY event.sequence LIMIT @limit",
        delivery_metadata_sql("source"),
        readable_event_sql("source"),
        stored_patch_part_sql("source"),
    )
});

/// Recovery decisions establish which rows to count on the following pass.
#[derive(Clone, Copy)]
pub(super) enum Pass {
    /// Sparse recovery markers.
    Recovery,
    /// Ordered transcript events and receipt metadata.
    Anchors,
}

/// The caller holds one snapshot across selection, both passes and turn attribution.
pub(super) fn visit(
    reader: &Transaction<'_>,
    session_id: &SessionId,
    head: i64,
    pass: Pass,
    mut take: impl FnMut(&EventEnvelope) -> Result<(), ConversationAnchorsReadError>,
) -> Result<(), ConversationAnchorsReadError> {
    const PAGE_ROWS: i64 = 64;
    static TYPES: LazyLock<String> = LazyLock::new(|| {
        serde_json::to_string(&ANCHOR_EVENT_TYPES).expect("event names serialize")
    });
    let reads = SessionEventReads::new(reader, |_| None);
    let mut last = START_OF_LOG_POSITION;
    while last < head {
        let page = match pass {
            Pass::Recovery => reads.read_after(
                session_id,
                last,
                PAGE_ROWS,
                SessionEventFilter {
                    event_types: Some(&RECOVERY_EVENT_TYPES),
                    before_sequence: Some(head + 1),
                    is_sparse: true,
                },
            )?,
            Pass::Anchors => reads.read_envelopes(
                &ANCHORS,
                named_params! {
                    "@session": session_id.text().as_str(), "@read_bound": head + 1,
                    "@last": last, "@limit": PAGE_ROWS, "@types": TYPES.as_str(),
                    "@tool": SESSION_TOOL,
                },
            )?,
        };
        let Some(end) = page.last() else { break };
        last = i64::from(end.sequence);
        for event in &page {
            take(event)?;
        }
    }
    Ok(())
}

impl RecoveryPrefix {
    /// The native record can precede repair of the local delivery state. A claim
    /// identifies only an exact echo, never a delivery on its own.
    pub(super) fn note_receiver(
        &mut self,
        reader: &Transaction<'_>,
        message: &SessionMessageUpdatedPayload,
        read_bound: i64,
    ) -> rusqlite::Result<()> {
        let Ok(id) = QueueItemId::new(&message.message_id) else {
            return Ok(());
        };
        if let Some(address) = message.receiver_conversation {
            self.received.addressed.insert((address, id));
        } else if let Some((run, _)) = receiver_opening(reader, message, read_bound)?
            && message.run_id.is_none_or(|owner| owner == run)
        {
            self.first_openings.entry(run).or_default().push(id);
        }
        Ok(())
    }
}
