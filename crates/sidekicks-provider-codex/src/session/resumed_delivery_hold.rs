//! The hold on a resumed conversation's live notifications, from `thread/resume` until the restart
//! compare writes what its record read listed. After a resume Codex sends the pending asks and then
//! live notifications at once, with no replay, so an item the listing returned can also arrive
//! live, and a completion can arrive for a start the daemon never saw. The release drops the live
//! starts of the items the compare wrote and marks those starts seen in the reorder buffer, so each
//! item is written once and its live completion pairs. The hold keeps the bounds of the service's
//! hold for frames naming an unregistered thread; past its count or byte bound, or past its
//! release deadline, it fails the resume rather than drop a frame.

use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::reorder_buffer::NormalizedEventReorderBuffer;
use sidekicks_provider::driver::session_control::DriverResumeResult;
use tokio::time::Instant;

use crate::app_server_protocol::ITEM_STARTED_METHOD;
use crate::delivery::frames::CodexFrameDelivery;
use crate::notification_routing::{CodexRoutedFrames, CodexSessionRouting};
use crate::service::threads::CODEX_HELD_FRAME_MAX_BYTES;
use crate::session::state::{CODEX_THREAD_FRAME_ROUTER_CONFIG, CodexSessionRecord};

/// How long a resumed conversation's notifications wait for the restart compare's write before the
/// resume fails: the compare reads the conversation once and writes what it lacks.
const CODEX_RESUMED_DELIVERY_RELEASE_DEADLINE: Duration = Duration::from_secs(30);

/// One notification the hold keeps: its method and its params as Codex sent them.
type CodexResumedNotification = (String, Box<RawValue>);

/// Why a resumed conversation's hold failed its resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CodexResumedDeliveryHoldFailure {
    /// More notifications arrived than the hold keeps.
    #[error("Codex sent more after the resume than the hold keeps before the compare wrote")]
    CountBoundPassed,
    /// The held notifications' params passed the hold's byte bound.
    #[error("Codex sent more bytes after the resume than the hold keeps before the compare wrote")]
    ByteBoundPassed,
    /// The compare did not write before the hold's release deadline.
    #[error("the compare did not write before the resumed conversation's hold ran out")]
    DeadlinePassed,
}

/// A resumed conversation's hold on its live notifications, closed until a resume opens it. Closed,
/// it passes every notification on but the live start of an item the last release named.
pub(crate) struct CodexResumedDeliveryHold {
    max_held_frames: usize,
    max_held_bytes: usize,
    release_deadline: Duration,
    /// When the open hold must be released by, `None` while it is closed.
    deadline: Option<Instant>,
    /// The held notifications, in arrival order.
    held_frames: VecDeque<CodexResumedNotification>,
    /// The bytes of the held notifications' params.
    held_bytes: usize,
    /// The first bound the open hold passed; it holds nothing more once set.
    failure: Option<CodexResumedDeliveryHoldFailure>,
    /// The items the last release named whose live start has not come yet; each start is dropped
    /// once, so the set only shrinks until the next resume.
    written_item_ids: BTreeSet<String>,
}

// The item an `item/started` names.
#[derive(Deserialize)]
struct StartedItemParams {
    item: StartedItem,
}

#[derive(Deserialize)]
struct StartedItem {
    id: String,
}

impl CodexResumedDeliveryHold {
    /// A closed hold with the service hold's frame count and byte bound and the resume's release
    /// deadline.
    pub(crate) fn new() -> Self {
        Self::within(
            CODEX_THREAD_FRAME_ROUTER_CONFIG.max_pending_hold_frames,
            CODEX_HELD_FRAME_MAX_BYTES,
            CODEX_RESUMED_DELIVERY_RELEASE_DEADLINE,
        )
    }

    // A closed hold keeping at most `max_held_frames` and `max_held_bytes` of params, released
    // within `release_deadline` of its opening.
    fn within(max_held_frames: usize, max_held_bytes: usize, release_deadline: Duration) -> Self {
        Self {
            max_held_frames,
            max_held_bytes,
            release_deadline,
            deadline: None,
            held_frames: VecDeque::new(),
            held_bytes: 0,
            failure: None,
            written_item_ids: BTreeSet::new(),
        }
    }

    /// Opens the hold at `now`, as `thread/resume` is sent, forgetting what an earlier release
    /// named.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the restart compare's hold release, which the driver contract calls"
        )
    )]
    pub(crate) fn open(&mut self, now: Instant) {
        self.deadline = Some(now + self.release_deadline);
        self.held_frames.clear();
        self.held_bytes = 0;
        self.failure = None;
        self.written_item_ids.clear();
    }

    /// Holds a notification while the hold is open, else hands it back to be routed; a live start
    /// of an item the last release named is dropped, since the compare wrote it. An open hold past
    /// its count or byte bound, or its deadline at `now`, keeps its failure for the release and
    /// holds nothing more.
    pub(crate) fn hold_or_pass(
        &mut self,
        method: String,
        params: Box<RawValue>,
        now: Instant,
    ) -> Option<CodexResumedNotification> {
        let Some(deadline) = self.deadline else {
            return (!self.is_written_start(&method, &params)).then_some((method, params));
        };
        if self.failure.is_some() {
            return None;
        }
        if now >= deadline {
            self.fail(CodexResumedDeliveryHoldFailure::DeadlinePassed);
            return None;
        }
        self.held_bytes += params.get().len();
        self.held_frames.push_back((method, params));
        if self.held_frames.len() > self.max_held_frames {
            self.fail(CodexResumedDeliveryHoldFailure::CountBoundPassed);
        } else if self.held_bytes > self.max_held_bytes {
            self.fail(CodexResumedDeliveryHoldFailure::ByteBoundPassed);
        }
        None
    }

    /// Closes the hold at `now` with the items the compare wrote: their starts are marked seen in
    /// `reorder_buffer`, so a live completion pairs, and their live starts are dropped, held or
    /// later. Answers the held notifications left to route, in arrival order. Fails with the bound
    /// the hold passed, or the deadline when `now` is past it.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the restart compare's hold release, which the driver contract calls"
        )
    )]
    pub(crate) fn release<Event>(
        &mut self,
        written_item_ids: BTreeSet<String>,
        reorder_buffer: &mut NormalizedEventReorderBuffer<Event>,
        now: Instant,
    ) -> Result<Vec<CodexResumedNotification>, CodexResumedDeliveryHoldFailure> {
        let deadline = self.deadline.take();
        let held_frames = std::mem::take(&mut self.held_frames);
        self.held_bytes = 0;
        if let Some(failure) = self.failure.take() {
            return Err(failure);
        }
        if deadline.is_some_and(|deadline| now >= deadline) {
            return Err(CodexResumedDeliveryHoldFailure::DeadlinePassed);
        }
        for item_id in &written_item_ids {
            reorder_buffer.mark_initiation_seen(item_id);
        }
        self.written_item_ids = written_item_ids;
        Ok(held_frames
            .into_iter()
            .filter(|(method, params)| !self.is_written_start(method, params))
            .collect())
    }

    // Whether the notification is the start of an item the compare wrote, forgetting the item when
    // it is, since its start comes once. A start whose item names no id is routed as it came.
    fn is_written_start(&mut self, method: &str, params: &RawValue) -> bool {
        if method != ITEM_STARTED_METHOD || self.written_item_ids.is_empty() {
            return false;
        }
        serde_json::from_str::<StartedItemParams>(params.get())
            .is_ok_and(|started| self.written_item_ids.remove(&started.item.id))
    }

    // Keeps the first failure and lets go of what the hold kept.
    fn fail(&mut self, failure: CodexResumedDeliveryHoldFailure) {
        self.failure.get_or_insert(failure);
        self.held_frames.clear();
        self.held_bytes = 0;
    }
}

impl CodexResumedDeliveryHoldFailure {
    /// The resume's answer for this failure: failed, with the run left for the person to
    /// reconcile.
    #[expect(
        dead_code,
        reason = "the restart compare's hold release, which the driver contract calls"
    )]
    pub(crate) fn resume_result(self) -> DriverResumeResult {
        DriverResumeResult::Failed {
            recovery_condition: RecoveryCondition::RecoveryNeeded,
            provider_failure_detail: FreeFormText::new(self.to_string())
                .expect("the hold's failure is non-blank and within the cap"),
        }
    }
}

impl CodexSessionRouting {
    /// Releases the session's resumed conversation once the restart compare wrote the items
    /// `written_item_ids` names, and routes what the hold kept. Fails as the hold failed, which
    /// fails the resume.
    #[expect(
        dead_code,
        reason = "the restart compare's hold release, which the driver contract calls"
    )]
    pub(crate) async fn release_resumed_deliveries(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        written_item_ids: BTreeSet<String>,
    ) -> Result<CodexRoutedFrames, CodexResumedDeliveryHoldFailure> {
        let released = self.resumed_delivery_hold.release(
            written_item_ids,
            &mut record.delivery.reorder_buffer,
            Instant::now(),
        )?;
        let mut routed = CodexRoutedFrames::default();
        for (method, params) in released {
            routed.extend(
                self.route_notification(delivery, record, method, params)
                    .await,
            );
        }
        Ok(routed)
    }
}

#[cfg(test)]
mod tests;
