//! The resumes the idle sleep begins on its own for a sleeping session's recurring job, at the
//! daemon's start and at each check: they wait for a few slots, each taken only while the
//! session's account is held free of a sign-in, so a start that finds many such sessions brings
//! their processes up a few at a time, never all together, a sign-in holds no slot and a wait for
//! a slot holds no account. A resume a person's message or a held session asks for takes no slot
//! and never waits behind them. A resume for a recurring job that fails is tried again at a later
//! check, each wait twice the one before up to an hour.

use std::pin::pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::SemaphorePermit;

use crate::idle_sleep::kept_schedules::holds_recurring_job;
use crate::idle_sleep::openings::{SessionStartTurn, StartTurnTake};
use crate::idle_sleep::{
    IdleSleepError, SessionIdleSleep, SessionSleep, SleepPhase, log_resume_failure,
};

/// How many queued resumes bring their processes up at once. Each slot is one provider process's
/// start, the costliest moment of its memory and processor, so two keep a start that finds many
/// sleeping sessions to two such starts at a time; a slot given back wakes the resume that has
/// waited longest for one.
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

/// The slot a queued resume of one session takes inside its wake while the session's account is
/// free: the first try that finds a slot checks the resume is still due and moves the session to
/// waking. The slot is kept until the resume ends, its try after a deferral included, unless a
/// sign-in or reset holds the account meanwhile, which gives it back to be taken again. A begun
/// resume that a person's message or a held session waits on goes on without a slot.
pub(super) struct QueuedResumeTurn<'a> {
    idle_sleep: &'a SessionIdleSleep,
    session_id: SessionId,
    slot: Mutex<Option<SemaphorePermit<'a>>>,
    // Whether a try read the session, which took its queued mark there.
    was_checked: AtomicBool,
    // Whether a try found the resume due and moved the session to waking.
    has_begun: AtomicBool,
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
            slot: Mutex::new(None),
            was_checked: AtomicBool::new(false),
            has_begun: AtomicBool::new(false),
        };
        self.resume(session_id, Some(&turn)).await;
    }
}

impl QueuedResumeTurn<'_> {
    /// Whether a try found the resume due, so the session moved to waking.
    pub(super) fn has_begun(&self) -> bool {
        self.has_begun.load(Ordering::Relaxed)
    }

    /// Settles a resume whose wake ended with no slot taken: one that ended before any try read
    /// the session lets the check queue it again, and `failure`, the wake's failure before its
    /// turn, counts as a failed resume, the next waiting as after one.
    pub(super) fn settle_untaken(&self, failure: Option<IdleSleepError>) {
        let logged = {
            let mut sessions = lock(&self.idle_sleep.sessions);
            let Some(entry) = sessions.get_mut(&self.session_id) else {
                return;
            };
            // A try that read the session took its mark, which a later check may have set again.
            if !self.was_checked.load(Ordering::Relaxed) {
                entry.is_resume_queued = false;
            }
            let Some(failure) = failure else {
                return;
            };
            // With no job left, no later check tries again, so it waits out nothing.
            let is_retried = holds_recurring_job(&entry.kept_schedules);
            if is_retried {
                entry.resume_retry.note_failure();
            }
            (!is_retried || entry.wake_failures.is_first_failure()).then_some((failure, is_retried))
        };
        if let Some((failure, is_retried)) = logged {
            log_resume_failure(self.session_id, &failure, is_retried);
        }
    }

    // Whether the resume has begun and a person's message or a held session waits on it, so it
    // takes no slot, as a resume they start takes none.
    fn is_asked_for(&self) -> bool {
        if !self.has_begun() {
            return false;
        }
        let sessions = lock(&self.idle_sleep.sessions);
        let Some(entry) = sessions.get(&self.session_id) else {
            return false;
        };
        matches!(&entry.phase, SleepPhase::Waking { kept } if !kept.is_empty())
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
    fn try_take(&self) -> StartTurnTake {
        let mut slot = lock(&self.slot);
        // The try after a deferral finds the slot its first try took, unless it was given back.
        if slot.is_some() || self.is_asked_for() {
            return StartTurnTake::Taken;
        }
        // None free, or closed at the daemon's stop, which the wait then answers.
        let Ok(free) = self.idle_sleep.resume_slots.try_acquire() else {
            return StartTurnTake::Busy;
        };
        self.was_checked.store(true, Ordering::Relaxed);
        if self.has_begun() || self.begin_if_due() {
            self.has_begun.store(true, Ordering::Relaxed);
            *slot = Some(free);
            StartTurnTake::Taken
        } else {
            // The turn's drop, which the wake's answer leads straight to, hands it on.
            drop(free);
            StartTurnTake::NotDue
        }
    }

    fn wait_until_free(&self) -> BoxFuture<'_, bool> {
        async move {
            let slots = &self.idle_sleep.resume_slots;
            let mut freed = pin!(self.idle_sleep.resume_slot_freed.notified());
            // Listening before the free slots and the waiting triggers are read, so a slot given
            // back or a trigger kept meanwhile wakes it.
            let is_woken = freed.as_mut().enable();
            if !is_woken
                && slots.available_permits() == 0
                && !slots.is_closed()
                && !self.is_asked_for()
            {
                freed.await;
            }
            !slots.is_closed()
        }
        .boxed()
    }

    fn pass_on(&self) {
        drop(lock(&self.slot).take());
        if self.idle_sleep.resume_slots.available_permits() > 0 {
            self.idle_sleep.resume_slot_freed.notify_one();
        }
    }
}

impl Drop for QueuedResumeTurn<'_> {
    // Gives any slot back and hands a free one on, so a woken resume that ended without taking
    // its slot, not due, failed or cut short, leaves no waiter asleep beside a free slot.
    fn drop(&mut self) {
        self.pass_on();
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
