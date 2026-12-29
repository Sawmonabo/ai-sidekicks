//! The hold on a resumed conversation's live notifications, from `thread/resume` until the restart
//! compare writes what its record read listed. Codex reissues pending asks asynchronously while
//! notifications are already arriving, so an item the listing returned can also arrive
//! live. Only an invocation with no recorded end needs its live completion paired. Delivery
//! drops repeated rows only after the router identifies their run. As with unregistered threads,
//! a hold past its count or byte bound or release deadline fails the resume.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;

use crate::app_server_protocol::{TURN_COMPLETED_METHOD, TURN_STARTED_METHOD};
use crate::session::inbound::CodexNotification;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::turn_evidence::CodexTurnStatus;
use serde::Deserialize;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::record_reading::WrittenItems;
use sidekicks_provider::driver::session_control::ResumedRunHalt;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::CodexDeliveryMemory;
use crate::notification_routing::{CodexRoutedFrames, CodexSessionRouting};
use crate::run::routes::CodexRunRoutes;
use crate::run::turn_interrupt::{CodexTurnInterrupt, interrupt_codex_turn};
use crate::service::threads::CODEX_HELD_FRAME_MAX_BYTES;
use crate::session::background_terminals::end_codex_turn_commands;
use crate::session::slots::no_live_session_refusal;
use crate::session::state::{CODEX_THREAD_FRAME_ROUTER_CONFIG, CodexSessionRecord};

/// How long a resumed conversation's notifications wait for the restart compare's write before the
/// resume fails: the compare reads the conversation once and writes what it lacks.
const CODEX_RESUMED_DELIVERY_RELEASE_DEADLINE: Duration = Duration::from_secs(30);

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
    /// The original dial ended before the compare could release it.
    #[error("the resumed Codex connection closed before comparison finished")]
    Disconnected,
    /// A late caller cannot release a different resume.
    #[error("this binding no longer holds the resumed conversation")]
    BindingChanged,
}

/// A resumed conversation's hold on its live notifications, closed until a resume opens it. Closed,
/// it passes every notification to the router.
pub(crate) struct CodexResumedDeliveryHold {
    max_held_frames: usize,
    max_held_bytes: usize,
    release_deadline: Duration,
    /// When the open hold must be released by, `None` while it is closed.
    deadline: Option<Arc<Instant>>,
    /// A later binding can reuse both the queue and the connection.
    binding_id: Option<RuntimeBindingId>,
    /// A new dial on the same service cannot inherit the old delivery queue.
    connection: Weak<CodexAppServerConnection>,
    /// The held notifications, in arrival order.
    held_frames: VecDeque<CodexNotification>,
    /// Positions of completions already present when their thread's scan ended.
    /// The queue only appends until release, so these never name a later frame.
    scanned_completions: HashSet<usize>,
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
            binding_id: None,
            connection: Weak::new(),
            held_frames: VecDeque::new(),
            scanned_completions: HashSet::new(),
            held_bytes: 0,
            failure: None,
        }
    }

    /// Open for the original queue so a held input shares this hold's deadline.
    pub(crate) fn open_for(&mut self, record: &CodexSessionRecord) {
        self.open(Instant::now());
        self.binding_id.clone_from(&record.binding_id);
        let Ok(connection) = record.service.connection() else {
            self.disconnect();
            return;
        };
        self.connection = Arc::downgrade(&connection);
        if let Some(deadline) = &self.deadline {
            record.inbound.answer_echo.during(deadline);
        }
    }

    /// Opens the hold at adoption, before routing any frame queued during resume.
    pub(crate) fn open(&mut self, now: Instant) {
        self.deadline = Some(Arc::new(now + self.release_deadline));
        self.held_frames.clear();
        self.scanned_completions.clear();
        self.held_bytes = 0;
        self.failure = None;
    }

    /// The session's existing timer also owns this deadline. A failed hold stays closed
    /// to new frames until rebind, without repeatedly waking the actor.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.deadline
            .as_deref()
            .copied()
            .filter(|_| self.failure.is_none())
    }

    /// Retire the held frames even when neither a frame nor a release ever comes.
    pub(crate) fn expire(&mut self, now: Instant) {
        if self.next_deadline().is_some_and(|deadline| now >= deadline) {
            self.fail(CodexResumedDeliveryHoldFailure::DeadlineExpired);
        }
    }

    /// The actor's service lost its connection.
    pub(crate) fn disconnect(&mut self) {
        if self.deadline.is_some() && self.failure.is_none() {
            self.fail(CodexResumedDeliveryHoldFailure::Disconnected);
        }
    }

    /// Require the original binding and live dial at both halt and release.
    fn check(
        &mut self,
        record: &CodexSessionRecord,
        binding: &RuntimeBindingId,
    ) -> Result<Arc<CodexAppServerConnection>, CodexResumedDeliveryHoldFailure> {
        if self.binding_id.as_ref() != Some(binding)
            || record.binding_id != self.binding_id
            || self.deadline.is_none()
        {
            return Err(CodexResumedDeliveryHoldFailure::BindingChanged);
        }
        self.expire(Instant::now());
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if let Ok(connection) = record.service.connection()
            && !connection.is_closed()
            && self.connection.ptr_eq(&Arc::downgrade(&connection))
        {
            return Ok(connection);
        }
        self.disconnect();
        Err(CodexResumedDeliveryHoldFailure::Disconnected)
    }

    /// A targeted interrupt is acknowledged when Codex settles the named turn.
    /// Its end notification is still held here, so waiting for dispatch would
    /// wait on our own release. Let the real end settle only the turn.
    pub(crate) async fn halt(
        &mut self,
        record: &mut CodexSessionRecord,
        routes: &CodexRunRoutes,
        halt: ResumedRunHalt,
    ) -> Result<(Arc<CodexAppServerConnection>, bool), DriverError> {
        if record.session_id != halt.binding.session_id {
            return Err(CodexResumedDeliveryHoldFailure::BindingChanged.into());
        }
        let connection = self.check(record, &halt.binding.binding_id)?;
        let deadline = self
            .next_deadline()
            .ok_or(CodexResumedDeliveryHoldFailure::BindingChanged)?;
        // While handling this call the actor cannot service its ordinary timer.
        let target = self.halt_turn(record, routes, halt, &connection);
        if let Ok(result) = tokio::time::timeout_at(deadline, target).await {
            Ok((connection, result?))
        } else {
            let failure = CodexResumedDeliveryHoldFailure::DeadlineExpired;
            self.fail(failure);
            Err(failure.into())
        }
    }

    async fn halt_turn(
        &mut self,
        record: &mut CodexSessionRecord,
        routes: &CodexRunRoutes,
        halt: ResumedRunHalt,
        connection: &CodexAppServerConnection,
    ) -> Result<bool, DriverError> {
        let session_id = halt.binding.session_id;
        let binding = &halt.binding.binding_id;
        let changed = || no_live_session_refusal(session_id);
        let run_id = halt.run_id;
        let (thread, turn) = if let Some(helper) = halt.subagent_id {
            let thread = helper.as_str();
            let route = routes.helper_route(run_id);
            if let Some(route) = &route
                && (route.session_id != session_id
                    || route.thread_id != thread
                    || !routes.controls_helper(run_id, route)
                    || !record
                        .delivery
                        .child_run_by_thread_id
                        .get(thread)
                        .is_some_and(|child| {
                            child.binding_id == route.binding_id
                                && child
                                    .bound
                                    .as_ref()
                                    .is_some_and(|child| child.child_run_id == run_id)
                        }))
            {
                return Err(changed().into());
            }
            (thread.to_owned(), route.and_then(|route| route.turn_id))
        } else {
            if halt.interrupt
                && let Some(sent) = record.last_steer_send.clone()
            {
                sent.await;
            }
            let turn = record.newest_active_turn_for_run(run_id).map(str::to_owned);
            if turn.is_some()
                && (routes.session_id_for(run_id) != Some(session_id)
                    || routes.binding_for(run_id).is_none_or(|route| {
                        route.session_id != session_id || route.agent_id != record.lead_agent_id
                    }))
            {
                return Err(changed().into());
            }
            (record.thread_id.clone(), turn)
        };
        let mut interrupted = false;
        if halt.interrupt {
            let turn = turn.as_deref().ok_or_else(changed)?;
            self.check(record, binding)?;
            if !record.service.registered_on(&record.inbound, &thread)
                || routes.command_run(session_id, &thread, Some(turn)) != Some(run_id)
            {
                return Err(changed().into());
            }
            if !self.ended(&thread, turn) {
                interrupted = interrupt_codex_turn(connection, &thread, turn).await?
                    == CodexTurnInterrupt::Stopped;
                end_codex_turn_commands(connection, &thread, turn).await;
                self.check(record, binding)?;
            }
        }
        if let Some(turn) = turn {
            if thread == record.thread_id {
                record.pause_run_id_by_turn_id.remove(&turn);
                lock(&routes.helper_holds).forget_turn(session_id, &thread, &turn);
            }
            record.held_continuation_turn_ids.insert(turn);
        }
        Ok(interrupted)
    }

    /// Holds a notification while the hold is open, else hands it back to be routed. A hold past
    /// its count or byte bound, or its deadline at `now`, keeps its failure for the release and
    /// holds nothing more.
    pub(crate) fn hold_or_pass(
        &mut self,
        frame: CodexNotification,
        now: Instant,
    ) -> Option<CodexNotification> {
        if self.deadline.is_none() {
            return Some(frame);
        }
        self.expire(now);
        if self.failure.is_some() {
            return None;
        }
        self.held_bytes += frame.params.get().len();
        self.held_frames.push_back(frame);
        if self.held_frames.len() > self.max_held_frames {
            self.fail(CodexResumedDeliveryHoldFailure::TooManyFrames);
        } else if self.held_bytes > self.max_held_bytes {
            self.fail(CodexResumedDeliveryHoldFailure::ByteLimitExceeded);
        }
        None
    }

    /// A completed spawn on this dial can own an admission. Compactions
    /// completed after this thread's scan cannot match its imported boundaries.
    pub(super) fn finish_history_scan(
        &mut self,
        connection: &Arc<CodexAppServerConnection>,
        thread_id: &str,
    ) -> HashSet<(String, String)> {
        use crate::app_server_protocol::ITEM_COMPLETED_METHOD;
        use crate::service::supervisor::routing::read_codex_frame_threads;
        let mut launches = HashSet::new();
        if self.deadline.is_none() || !self.connection.ptr_eq(&Arc::downgrade(connection)) {
            return launches;
        }
        for (index, frame) in self.held_frames.iter().enumerate() {
            if frame.method != ITEM_COMPLETED_METHOD {
                continue;
            }
            let observed = read_codex_frame_threads(&frame.method, &frame.params);
            if observed.thread_id.as_deref() != Some(thread_id) {
                continue;
            }
            self.scanned_completions.insert(index);
            launches.extend(
                observed
                    .spawned_helpers
                    .into_iter()
                    .filter_map(|helper| Some((helper.thread_id, helper.call_id?))),
            );
        }
        launches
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
        for CodexNotification { method, params, .. } in self.held_frames.iter().rev() {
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
    ) -> Result<Vec<CodexNotification>, CodexResumedDeliveryHoldFailure> {
        self.expire(now);
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if let Some(deadline) = self.next_deadline() {
            tracing::debug!(
                frames = self.held_frames.len(),
                max_frames = self.max_held_frames,
                bytes = self.held_bytes,
                max_bytes = self.max_held_bytes,
                elapsed = ?self.release_deadline.saturating_sub(deadline.saturating_duration_since(now)),
                limit = ?self.release_deadline,
                "Codex released resumed deliveries after comparison"
            );
        }
        self.deadline = None;
        self.binding_id = None;
        self.connection = Weak::new();
        let held_frames = std::mem::take(&mut self.held_frames);
        self.held_bytes = 0;
        delivery.restore_written_items(written_items);
        delivery.compaction_occurrences.resume(
            self.scanned_completions
                .drain()
                .filter_map(|index| held_frames.get(index)),
        );
        Ok(held_frames.into_iter().collect())
    }

    // Keeps the first failure and lets go of what the hold kept.
    fn fail(&mut self, failure: CodexResumedDeliveryHoldFailure) {
        tracing::warn!(%failure, frames = self.held_frames.len(), bytes = self.held_bytes,
            "Codex resume could not release its pending deliveries");
        self.failure = Some(failure);
        self.held_frames.clear();
        self.scanned_completions.clear();
        self.held_bytes = 0;
    }
}

impl From<CodexResumedDeliveryHoldFailure> for DriverError {
    fn from(error: CodexResumedDeliveryHoldFailure) -> Self {
        Self::Internal(Box::new(error))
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
        binding: &RuntimeBindingId,
        written_items: WrittenItems,
    ) -> Result<CodexRoutedFrames, CodexResumedDeliveryHoldFailure> {
        self.resumed_delivery_hold.check(record, binding)?;
        let released = self.resumed_delivery_hold.release(
            written_items,
            &mut record.delivery,
            Instant::now(),
        )?;
        let mut routed = CodexRoutedFrames::default();
        for frame in released {
            routed.extend(self.route_notification(delivery, record, frame).await);
        }
        Ok(routed)
    }
}

#[cfg(test)]
mod tests;
