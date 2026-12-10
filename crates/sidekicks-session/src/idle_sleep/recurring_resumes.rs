//! The resumes the idle sleep begins on its own for a sleeping session's recurring job, at the
//! daemon's start and at each check: they wait in one queue for a few slots, each taken once the
//! session's account is free of a sign-in, so a start that finds many such sessions brings their
//! processes up a few at a time, never all together, and a sign-in holds no slot. A resume a
//! person's message or a held session asks for takes no slot and never waits behind them. A resume
//! for a recurring job that fails is tried again at a later check, each wait twice the one before
//! up to an hour.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::SemaphorePermit;

use crate::idle_sleep::kept_schedules::holds_recurring_job;
use crate::idle_sleep::openings::SessionStartTurn;
use crate::idle_sleep::{IdleSleepError, SessionIdleSleep, SessionSleep, SleepPhase};

/// How many queued resumes bring their processes up at once. Each slot is one provider process's
/// start, the costliest moment of its memory and processor, so two keep a start that finds many
/// sleeping sessions to two such starts at a time while the queue still drains in order.
pub(super) const RESUME_SLOTS: usize = 2;

/// The most checks a failed resume waits out before its next try: an hour at the check's five
/// minutes.
const LONGEST_RETRY_SPACING: u32 = 12;

/// Where a sleeping session's resumes for its recurring job stand after failures: how many
/// failed since the last that went through, and how many checks pass before the next try.
#[derive(Default)]
pub(super) struct ResumeRetry {
    failures: u32,
    checks_to_skip: u32,
}

/// The slot a queued resume of one session waits for inside its wake, once the session's account
/// is free: the first take checks the resume is still due and moves the session to waking.
pub(super) struct QueuedResumeTurn<'a> {
    idle_sleep: &'a SessionIdleSleep,
    session_id: SessionId,
    is_taken: AtomicBool,
}

impl SessionIdleSleep {
    /// Queues the resume of sleeping `session_id` for its recurring job, unless one is queued
    /// already or the wait after its last failed resume still runs, which this check counts down.
    pub(super) fn queue_resume(&self, session_id: SessionId, entry: &mut SessionSleep) {
        if entry.is_resume_queued || !entry.resume_retry.take_turn() {
            return;
        }
        entry.is_resume_queued = true;
        let idle_sleep = self.shared();
        self.transitions
            .spawn(async move { idle_sleep.run_queued_resume(session_id).await });
    }

    // Resumes `session_id` with a slot taken inside its wake once its account is free, while it
    // still sleeps with a live recurring job, no deferral and no wait after a failed resume,
    // holding the slot until its process is up or failed. A session woken, forgotten or deferred
    // meanwhile, or whose resume failed meanwhile, is left as it is, for a later check.
    async fn run_queued_resume(&self, session_id: SessionId) {
        let turn = QueuedResumeTurn {
            idle_sleep: self,
            session_id,
            is_taken: AtomicBool::new(false),
        };
        self.resume_in_turn(session_id, Some(&turn)).await;
    }
}

impl QueuedResumeTurn<'_> {
    /// Whether a take found the resume due, so the session moved to waking.
    pub(super) fn is_taken(&self) -> bool {
        self.is_taken.load(Ordering::Acquire)
    }

    /// Lets the check queue the session's resume again, where its wake ended before any take
    /// found it due. A wake that failed before its turn, its `failure`, counts as a failed resume:
    /// the next waits as after one, and the first failure in a run of them is logged.
    pub(super) fn drop_unbegun(&self, failure: Option<IdleSleepError>) {
        let mut sessions = lock(&self.idle_sleep.sessions);
        let Some(entry) = sessions.get_mut(&self.session_id) else {
            return;
        };
        entry.is_resume_queued = false;
        let Some(failure) = failure else {
            return;
        };
        entry.resume_retry.note_failure();
        let is_first_failure = entry.wake_failures.is_first_failure();
        drop(sessions);
        if is_first_failure {
            tracing::warn!(
                session_id = %self.session_id,
                error = &failure as &(dyn Error + 'static),
                "a sleeping session that keeps a recurring job was not resumed; it stays asleep \
                 and a later check tries again, each wait twice the one before up to an hour"
            );
        }
    }

    // Moves the session to waking where its queued resume is still due, answering whether it was.
    fn begin_if_due(&self) -> bool {
        let mut sessions = lock(&self.idle_sleep.sessions);
        let Some(entry) = sessions.get_mut(&self.session_id) else {
            return false;
        };
        let was_queued = std::mem::take(&mut entry.is_resume_queued);
        let is_due = was_queued
            && matches!(entry.phase, SleepPhase::Asleep)
            && entry.deferred_runs.is_none()
            && !entry.resume_retry.is_waiting()
            && holds_recurring_job(&entry.kept_schedules);
        if is_due {
            entry.enter_waking(Vec::new());
        }
        is_due
    }
}

impl SessionStartTurn for QueuedResumeTurn<'_> {
    fn take(&self) -> BoxFuture<'_, Option<SemaphorePermit<'_>>> {
        async move {
            // The slots close at the daemon's stop, which drops every resume still queued.
            let slot = self.idle_sleep.resume_slots.acquire().await.ok()?;
            // A second take, the try after a deferral, finds the session waking already.
            if self.is_taken() || self.begin_if_due() {
                self.is_taken.store(true, Ordering::Release);
                Some(slot)
            } else {
                None
            }
        }
        .boxed()
    }
}

impl ResumeRetry {
    /// Notes a failed resume: the next waits out one check fewer than twice as many as the last,
    /// from none after the first failure up to an hour.
    pub(super) fn note_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        let spacing = (1_u32 << (self.failures - 1).min(4)).min(LONGEST_RETRY_SPACING);
        self.checks_to_skip = spacing - 1;
    }

    // Whether a wait after a failed resume still runs, which a resume queued before that failure
    // keeps to as a check does.
    fn is_waiting(&self) -> bool {
        self.checks_to_skip > 0
    }

    // Whether this check may try the resume, counting down a wait it does not.
    fn take_turn(&mut self) -> bool {
        if self.checks_to_skip == 0 {
            return true;
        }
        self.checks_to_skip -= 1;
        false
    }
}
