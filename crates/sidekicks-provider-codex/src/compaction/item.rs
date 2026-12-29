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

mod child;
mod occurrences;
pub(crate) use child::ChildContexts;
pub(crate) use occurrences::CompactionOccurrences;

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
    thread_id: Option<String>,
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
    /// Handles a compaction item on its own thread. A helper never settles the
    /// session's compaction. On the lead, the start opens the item and completion
    /// closes it, hands the reading it held to `routed` to publish and lands the session's
    /// compacted row, settling the person's compaction `applied` in its proven turn. Answers
    /// whether the frame was a compaction item's, which draws nothing else.
    pub(crate) async fn deliver_compaction_item(
        &self,
        record: &mut CodexSessionRecord,
        method: &str,
        params: &RawValue,
        child_thread: Option<&str>,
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
        if let Some(thread) = child_thread {
            if let (Some(turn), Some(id)) = (
                frame.turn_id.filter(|id| !id.is_empty()),
                item.id.filter(|id| !id.is_empty()),
            ) {
                self.child_compaction(record, thread, &turn, id, method)
                    .await;
            }
            return true;
        }
        let run = frame
            .turn_id
            .as_deref()
            .and_then(|turn| self.turn_row_run(record, turn));
        if method == ITEM_STARTED_METHOD {
            if let (Some(item_id), Some(turn_id)) = (item.id, frame.turn_id) {
                if record
                    .delivery
                    .compaction_item
                    .as_ref()
                    .is_some_and(|open| open.turn_id == turn_id && open.item_id == item_id)
                    || run.as_ref().is_some_and(|run| {
                        record.delivery.compaction_occurrences.completed(
                            &record.thread_id,
                            &turn_id,
                            run.run_id,
                            &item_id,
                        )
                    })
                {
                    return true;
                }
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
        let closed = record.delivery.compaction_item.take_if(|open| {
            item.id.as_ref() == Some(&open.item_id) && frame.turn_id.as_ref() == Some(&open.turn_id)
        });
        routed
            .context_windows
            .extend(closed.and_then(|closed| closed.held_reading));
        let provider_occurrence = if let (Some(run), Some(turn), Some(id)) =
            (&run, frame.turn_id, item.id.filter(|id| !id.is_empty()))
        {
            let Some(occurrence) =
                record
                    .delivery
                    .complete_compaction(&record.thread_id, &turn, run.run_id, id)
            else {
                return true;
            };
            Some(occurrence)
        } else {
            None
        };
        let payload = SessionContextCompactedPayload {
            session_id: record.session_id,
            run_id: run.as_ref().map(|run| run.run_id),
            provider: DESCRIPTOR.provider_id(),
            provider_occurrence,
            trigger: None,
            duration_ms: None,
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
