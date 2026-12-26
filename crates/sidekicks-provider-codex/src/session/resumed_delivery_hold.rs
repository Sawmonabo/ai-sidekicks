//! The hold on a resumed conversation's live notifications, from `thread/resume` until the restart
//! compare writes what its record read listed. After a resume Codex sends the pending asks and then
//! live notifications at once, with no replay, so an item the listing returned can also arrive
//! live. Only an invocation with no recorded end needs its live completion paired. Delivery
//! drops repeated rows only after the router identifies their run. As with unregistered threads,
//! a hold past its count or byte bound or release deadline fails the resume.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use crate::app_server_protocol::{TURN_COMPLETED_METHOD, TURN_STARTED_METHOD};
use crate::transport::connection::read_codex_object;
use crate::turn_evidence::CodexTurnStatus;
use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_provider::driver::record_reading::WrittenItems;
use tokio::time::Instant;

use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::CodexDeliveryMemory;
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
    TooManyFrames,
    /// The held notifications' params passed the hold's byte bound.
    #[error("Codex sent more bytes after the resume than the hold keeps before the compare wrote")]
    ByteLimitExceeded,
    /// The compare did not write before the hold's release deadline.
    #[error("the compare did not write before the resumed conversation's hold ran out")]
    DeadlineExpired,
}

/// A resumed conversation's hold on its live notifications, closed until a resume opens it. Closed,
/// it passes every notification to the router.
pub(crate) struct CodexResumedDeliveryHold {
    max_held_frames: usize,
    max_held_bytes: usize,
    release_deadline: Duration,
    /// When the open hold must be released by, `None` while it is closed.
    deadline: Option<Arc<Instant>>,
    /// The held notifications, in arrival order.
    held_frames: VecDeque<CodexResumedNotification>,
    /// The bytes of the held notifications' params.
    held_bytes: usize,
    /// The first bound the open hold passed; it holds nothing more once set.
    failure: Option<CodexResumedDeliveryHoldFailure>,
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
        }
    }

    /// Open for the original queue so a held input shares this hold's deadline.
    pub(crate) fn open_for(&mut self, record: &CodexSessionRecord) {
        self.open(Instant::now());
        if let Some(deadline) = &self.deadline {
            record.inbound.answer_echo.during(deadline);
        }
    }

    /// Opens the hold at `now`, as `thread/resume` is sent.
    pub(crate) fn open(&mut self, now: Instant) {
        self.deadline = Some(Arc::new(now + self.release_deadline));
        self.held_frames.clear();
        self.held_bytes = 0;
        self.failure = None;
    }

    /// Holds a notification while the hold is open, else hands it back to be routed. A hold past
    /// its count or byte bound, or its deadline at `now`, keeps its failure for the release and
    /// holds nothing more.
    pub(crate) fn hold_or_pass(
        &mut self,
        method: String,
        params: Box<RawValue>,
        now: Instant,
    ) -> Option<CodexResumedNotification> {
        let Some(&deadline) = self.deadline.as_deref() else {
            return Some((method, params));
        };
        if self.failure.is_some() {
            return None;
        }
        if now >= deadline {
            self.fail(CodexResumedDeliveryHoldFailure::DeadlineExpired);
            return None;
        }
        self.held_bytes += params.get().len();
        self.held_frames.push_back((method, params));
        if self.held_frames.len() > self.max_held_frames {
            self.fail(CodexResumedDeliveryHoldFailure::TooManyFrames);
        } else if self.held_bytes > self.max_held_bytes {
            self.fail(CodexResumedDeliveryHoldFailure::ByteLimitExceeded);
        }
        None
    }

    /// A refused steer may need a fresh turn while the compare still
    /// buffers the terminal frame. Do not consume or reorder any frame.
    pub(crate) fn ended(&self, thread: &str, turn: &str) -> bool {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Frame {
            thread_id: String,
            turn: Turn,
        }
        #[derive(Deserialize)]
        struct Turn {
            id: String,
            status: Option<String>,
        }
        for (method, params) in self.held_frames.iter().rev() {
            if !matches!(method.as_str(), TURN_STARTED_METHOD | TURN_COMPLETED_METHOD) {
                continue;
            }
            let Some(frame) = read_codex_object::<Frame>(params.get()) else {
                return false;
            };
            if frame.thread_id == thread {
                return method == TURN_COMPLETED_METHOD
                    && frame.turn.id == turn
                    && frame
                        .turn
                        .status
                        .as_deref()
                        .and_then(CodexTurnStatus::read)
                        .is_some_and(CodexTurnStatus::is_terminal);
            }
        }
        false
    }

    /// Releases notifications in order at `now` after delivery learns which rows were written.
    /// Fails if the hold passed its bounds or deadline.
    pub(crate) fn release(
        &mut self,
        written_items: WrittenItems,
        delivery: &mut CodexDeliveryMemory,
        now: Instant,
    ) -> Result<Vec<CodexResumedNotification>, CodexResumedDeliveryHoldFailure> {
        let deadline = self.deadline.take();
        let held_frames = std::mem::take(&mut self.held_frames);
        self.held_bytes = 0;
        if let Some(failure) = self.failure.take() {
            return Err(failure);
        }
        if deadline.is_some_and(|deadline| now >= *deadline) {
            return Err(CodexResumedDeliveryHoldFailure::DeadlineExpired);
        }
        delivery.restore_written_items(written_items);
        Ok(held_frames.into_iter().collect())
    }

    // Keeps the first failure and lets go of what the hold kept.
    fn fail(&mut self, failure: CodexResumedDeliveryHoldFailure) {
        self.failure.get_or_insert(failure);
        self.held_frames.clear();
        self.held_bytes = 0;
    }
}

impl CodexSessionRouting {
    /// Releases the session's resumed conversation once the restart compare wrote the items
    /// `written_items` names, and routes what the hold kept. Fails as the hold failed, which
    /// fails the resume.
    pub(crate) async fn release_resumed_deliveries(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        written_items: WrittenItems,
    ) -> Result<CodexRoutedFrames, CodexResumedDeliveryHoldFailure> {
        let released = self.resumed_delivery_hold.release(
            written_items,
            &mut record.delivery,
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
