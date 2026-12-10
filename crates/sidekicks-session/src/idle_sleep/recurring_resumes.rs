//! The resumes the idle sleep begins on its own for a sleeping session's recurring job, at the
//! daemon's start and at each check: they wait in one queue for a few slots, so a start that finds
//! many such sessions brings their processes up a few at a time, never all together. A resume a
//! person's message or a held session asks for takes no slot and never waits behind them. A resume
//! for a recurring job that fails is tried again at a later check, each wait twice the one before
//! up to an hour.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;

use crate::idle_sleep::kept_schedules::holds_recurring_job;
use crate::idle_sleep::{SessionIdleSleep, SessionSleep, SleepPhase};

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

    // Waits for a resume slot, then resumes `session_id` while it still sleeps with a live
    // recurring job, no deferral and no wait after a failed resume, holding the slot until its
    // process is up or failed. A session woken, forgotten or deferred meanwhile, or whose resume
    // failed meanwhile, is left as it is, for a later check.
    async fn run_queued_resume(&self, session_id: SessionId) {
        // The slots close at the daemon's stop, which drops every resume still queued.
        let Ok(_slot) = self.resume_slots.acquire().await else {
            return;
        };
        let is_due = {
            let mut sessions = lock(&self.sessions);
            let Some(entry) = sessions.get_mut(&session_id) else {
                return;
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
        };
        if is_due {
            self.resume(session_id).await;
        }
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
