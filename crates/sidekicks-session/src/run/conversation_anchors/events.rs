//! Read the two anchor passes in log order, without materializing delivery bodies.

use std::sync::LazyLock;

use rusqlite::{Transaction, named_params};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageUpdatedPayload;
use sidekicks_provider::driver::record_reading::{ProviderStep, StepEffect};
use sidekicks_store::events::session::insert::{
    PROVIDER_MESSAGE_ID_PAYLOAD_KEY, TOOL_CALL_ID_PAYLOAD_KEY,
};
use sidekicks_store::events::session::read::{
    SELECTED_COLUMNS, SessionEventFilter, SessionEventReads, readable_event_sql,
};
use sidekicks_store::transcript::rejoin::stored_patch_part_sql;

use super::{
    AGENT_MESSAGE_SENT_EVENT_TYPE, ANCHOR_EVENT_TYPES, BACKGROUNDED, COMPACTION, COMPLETED,
    ConversationAnchorsReadError, FAILED, HELPER_END, HELPER_START, RECOVERY_EVENT_TYPES,
    RecoveryPrefix, SESSION_TOOL, THINKING_EVENT_TYPE, TOOL_CALL_OPENING_EVENT_TYPE,
    USER_MESSAGE_SENT_EVENT_TYPE,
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
    /// Consume exactly the recorded number of steps in provider order. One message
    /// can have several rows, or resume under the same id on either side of a tool call.
    pub fn take_imported(&self, steps: &mut Vec<ProviderStep>) -> bool {
        let Ok(count) = usize::try_from(self.added_steps) else {
            return false;
        };
        let Some(saved) = steps.get(..count) else {
            return false;
        };
        let mut rows = self.imported.iter();
        for step in saved {
            if !matches!(
                step.effect,
                StepEffect::ReadOnly | StepEffect::ReadOnlyCommand(_)
            ) {
                return false;
            }
            let mut matched = false;
            for draft in &step.rows {
                let kind = draft.event_type();
                if step_id_key(kind.as_str()).is_none() {
                    continue;
                }
                let Some((run_id, stored, id, block)) = rows.next() else {
                    return false;
                };
                if *run_id != step.item.run_id
                    || *stored != kind
                    || *id != step.item.provider_id
                    || *block != draft.provider_block()
                {
                    return false;
                }
                matched = true;
            }
            if !matched {
                return false;
            }
        }
        if rows.next().is_some() {
            return false;
        }
        steps.drain(..count);
        true
    }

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

/// The provider identity retained on the prompt, invocation, result or message piece.
pub(super) fn step_id_key(event_type: &str) -> Option<&'static str> {
    match event_type {
        USER_MESSAGE_SENT_EVENT_TYPE => Some("providerPromptDigest"),
        COMPACTION => Some("providerOccurrence"),
        HELPER_START | HELPER_END => Some("parentToolCallId"),
        TOOL_CALL_OPENING_EVENT_TYPE | COMPLETED | FAILED | BACKGROUNDED => {
            Some(TOOL_CALL_ID_PAYLOAD_KEY)
        }
        AGENT_MESSAGE_SENT_EVENT_TYPE | THINKING_EVENT_TYPE => {
            Some(PROVIDER_MESSAGE_ID_PAYLOAD_KEY)
        }
        _ => None,
    }
}
