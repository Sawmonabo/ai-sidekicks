//! When a due timer or job may run: at once, or only while the busy count the scheduler was started
//! with is zero, and then at the latest at an instant on the wall clock, which keeps running while
//! the machine sleeps. A run whose condition fails is parked beside the pending runs, holding
//! neither the scheduler's task nor the job task, and taken up when the busy count reaches zero or
//! its latest instant passes, whichever comes first; the count is followed, never polled. A job
//! queued behind a running one has its condition read once it is taken again.

use std::cell::LazyCell;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use tokio::time::Instant;

use super::armed_instant::ARM_RETRY_DELAY;
use super::{PendingRun, ScheduledJobHandle, SchedulerState};

/// When a due job may run, read against the busy count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobCondition {
    /// Whenever it falls due.
    Always,
    /// Only while the busy count is zero.
    WhileIdle,
    /// While the busy count is zero, or once the wall clock reaches this instant, however busy.
    WhileIdleUntil(SystemTime),
}

/// The due runs whose condition failed when they fell due, in the order they were parked.
#[derive(Default)]
pub(super) struct ParkedRuns {
    runs: Vec<PendingRun>,
    retry_at: Option<Instant>,
}

impl JobCondition {
    /// Whether a due run may go now. Read the wall clock only while busy
    /// and only for runs with an idle deadline.
    pub(super) fn allows(self, busy: u32, now: impl FnOnce() -> SystemTime) -> bool {
        busy == 0
            || match self {
                Self::Always => true,
                Self::WhileIdle => false,
                Self::WhileIdleUntil(end) => end <= now(),
            }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Always, _) | (_, Self::Always) => Self::Always,
            (Self::WhileIdle, condition) | (condition, Self::WhileIdle) => condition,
            (Self::WhileIdleUntil(a), Self::WhileIdleUntil(b)) => Self::WhileIdleUntil(a.min(b)),
        }
    }

    fn latest(self) -> Option<SystemTime> {
        match self {
            Self::Always | Self::WhileIdle => None,
            Self::WhileIdleUntil(latest) => Some(latest),
        }
    }
}

impl ScheduledJobHandle {
    /// Allow a pending run to start as soon as either its condition or `additional`
    /// permits it. Its due time and queue position stay unchanged. A change
    /// made while pending carries into future repeats. Nothing changes if
    /// already running. Returns false after cancellation or stop.
    pub fn allow_when(&self, additional: JobCondition) -> bool {
        let Some(shared) = self.scheduler.upgrade() else {
            return false;
        };
        let mut state = shared.lock_state();
        if state.is_stopped || self.is_canceled.load(Ordering::Relaxed) {
            return false;
        }
        let SchedulerState {
            pending_by_deadline,
            pending_by_instant,
            waiting_jobs,
            parked,
            ..
        } = &mut *state;
        let pending = pending_by_deadline
            .values_mut()
            .chain(pending_by_instant.values_mut())
            .chain(waiting_jobs.iter_mut());
        for run in pending {
            if run.job_id == self.job_id {
                run.condition = run.condition.or(additional);
                return true;
            }
        }
        if let Some(run) = parked.runs.iter_mut().find(|run| run.job_id == self.job_id) {
            run.condition = run.condition.or(additional);
            drop(state);
            shared.head_changed.notify_one();
        }
        true
    }
}

impl ParkedRuns {
    /// Parks `run`, whose condition failed when it fell due.
    pub(super) fn park(&mut self, run: PendingRun) {
        self.runs.push(run);
    }

    /// The first parked run whose owner lifted the idle wait, whose condition
    /// now allows it, or whose latest instant has passed.
    pub(super) fn take_released(
        &mut self,
        busy: u32,
        now: impl FnOnce() -> SystemTime,
    ) -> Option<PendingRun> {
        let now = LazyCell::new(now);
        let index = self
            .runs
            .iter()
            .position(|run| run.condition.allows(busy, || *now))?;
        Some(self.runs.remove(index))
    }

    fn next_limit(&self) -> Option<SystemTime> {
        self.runs
            .iter()
            .filter_map(|run| run.condition.latest())
            .min()
    }

    /// The earliest idle deadline, unless its wall-clock timer is awaiting a retry.
    pub(super) fn first_latest(&self) -> Option<SystemTime> {
        if self.retry_at.is_some() {
            None
        } else {
            self.next_limit()
        }
    }

    /// Retry one refused wall-clock arm on the monotonic clock. Every parked
    /// run keeps its original deadline and still responds to changes in activity.
    pub(super) fn defer_arm(&mut self) {
        self.retry_at = Some(Instant::now() + ARM_RETRY_DELAY);
    }

    /// Reconsider the deadline when the retry falls due or is no longer needed.
    pub(super) fn begin_retry(&mut self) {
        if let Some(retry) = self.retry_at
            && (retry <= Instant::now() || self.next_limit().is_none())
        {
            self.retry_at = None;
        }
    }

    /// An idle timer retry waits beside the scheduler's other monotonic deadlines.
    pub(super) fn retry_deadline(&self) -> Option<Instant> {
        self.retry_at
    }

    /// Whether no run is parked, so the count need not be followed.
    pub(super) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// Drops every parked run of the job `job_id`, answering whether one was parked.
    pub(super) fn cancel_job(&mut self, job_id: u64) -> bool {
        let parked_count = self.runs.len();
        self.runs.retain(|run| run.job_id != job_id);
        self.runs.len() < parked_count
    }

    /// The names of the parked runs, in the order they were parked.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.runs.iter().map(|run| run.name)
    }

    /// Takes every parked run out, for the stop to drop.
    pub(super) fn take_all(&mut self) -> Vec<PendingRun> {
        std::mem::take(&mut self.runs)
    }
}
