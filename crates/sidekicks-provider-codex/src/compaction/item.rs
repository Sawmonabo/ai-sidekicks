//! The compaction items of a session's own conversation, the person's or Codex's own: the
//! session's compacting signal while one is open, the context readings held until it completes,
//! since a reading taken mid-compaction is the old history's, and its `session.context.compacted`
//! row, on the run whose turn it ran in, else on the session. Its completion in the turn the
//! person's compaction runs in settles that compaction `applied`.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::event::usage::SessionContextCompactedPayload;
use sidekicks_provider::run::delivery::{InboundDelivery, LateAppendableRow, SessionScopedRow};

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    CONTEXT_COMPACTION_ITEM_TYPE, ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD,
};
use crate::compaction::turn::CodexCompaction;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::frames::turns::codex_compaction_wait_key;
use crate::delivery::memory::CodexDeliveryMemory;
use crate::delivery::rows::CodexRow;
use crate::notification_routing::{CodexContextWindowReading, CodexRoutedFrames};
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::read_codex_object;

/// A compaction item open on the session's own conversation, with the newest context reading a
/// usage report gave while it is open; it leaves with its completion or its turn's end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexCompactionItem {
    /// The item's id.
    pub(crate) item_id: String,
    /// The turn it runs in.
    pub(crate) turn_id: String,
    /// The newest reading held back.
    pub(crate) held_reading: Option<CodexContextWindowReading>,
}

/// The members of an item frame the compaction reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactionItemFrame {
    turn_id: Option<String>,
    item: Option<FrameItem>,
}

/// The item an item frame carries.
#[derive(Deserialize)]
pub(super) struct FrameItem {
    #[serde(rename = "type")]
    item_type: Option<String>,
    id: Option<String>,
}

/// Holds `reading`, a usage report's reading of the session's own conversation, while a
/// compaction item is open there; answers it, to be published now, where none is.
pub(crate) fn hold_codex_compaction_reading(
    memory: &mut CodexDeliveryMemory,
    reading: CodexContextWindowReading,
) -> Option<CodexContextWindowReading> {
    match &mut memory.compaction_item {
        Some(item) => {
            item.held_reading = Some(reading);
            None
        }
        None => Some(reading),
    }
}

impl CodexFrameDelivery {
    /// Takes the `item/started` or `item/completed` of a compaction item on the session's own
    /// conversation, its frame `method` with `params`: the start opens the item; the completion
    /// closes it, hands the reading it held to `routed` to publish and lands the session's
    /// compacted row, settling the person's compaction `applied` in its proven turn. Answers
    /// whether the frame was a compaction item's, which draws nothing else.
    pub(crate) async fn deliver_compaction_item(
        &self,
        record: &mut CodexSessionRecord,
        method: &str,
        params: &RawValue,
        routed: &mut CodexRoutedFrames,
    ) -> bool {
        if method != ITEM_STARTED_METHOD && method != ITEM_COMPLETED_METHOD {
            return false;
        }
        let Some(frame) = read_codex_object::<CompactionItemFrame>(params.get()) else {
            return false;
        };
        let Some(item) = frame.item.filter(FrameItem::is_compaction_item) else {
            return false;
        };
        if method == ITEM_STARTED_METHOD {
            if let (Some(item_id), Some(turn_id)) = (item.id, frame.turn_id) {
                record.delivery.compaction_item = Some(CodexCompactionItem {
                    item_id,
                    turn_id,
                    held_reading: None,
                });
            }
            return true;
        }
        // Codex completes the item only once the compacted history replaced the old one; a
        // regular turn's own compaction sends the same item, which settles no one.
        if let Some(CodexCompaction::Running {
            turn_id: running,
            is_applied,
            ..
        }) = &mut record.delivery.compaction
            && frame.turn_id.as_deref() == Some(running.as_str())
        {
            *is_applied = true;
            self.dependencies
                .pending_compactions
                .observe_boundary(&codex_compaction_wait_key(record, &record.thread_id));
        }
        let closed = record
            .delivery
            .compaction_item
            .take_if(|open| item.id.as_deref() == Some(open.item_id.as_str()));
        routed
            .context_windows
            .extend(closed.and_then(|closed| closed.held_reading));
        let run = frame
            .turn_id
            .and_then(|turn_id| self.turn_row_run(record, &turn_id));
        let payload = SessionContextCompactedPayload {
            session_id: record.session_id,
            run_id: run.as_ref().map(|run| run.run_id),
            provider: DESCRIPTOR.provider_id(),
            pre_compaction_tokens: None,
            post_compaction_tokens: None,
            summary: None,
            source_epoch: None,
            source_position: None,
        };
        let delivery = match run {
            Some(run) => CodexRow::Late(LateAppendableRow::SessionContextCompacted(payload))
                .into_inbound(run.binding_id, None, None),
            None => InboundDelivery::SessionEvent {
                row: SessionScopedRow::ContextCompacted(payload),
            },
        };
        self.send(record, delivery, method).await;
        true
    }
}

impl FrameItem {
    /// Whether the item is a compaction item.
    pub(super) fn is_compaction_item(&self) -> bool {
        self.item_type.as_deref() == Some(CONTEXT_COMPACTION_ITEM_TYPE)
    }
}
