//! Requests join one metered job until the copy starts. A daily alarm belongs
//! to that job once due, even if an immediate request arrived first.

use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::armed_instant::ArmedInstant;
use sidekicks_std::scheduler::budget::metered_job;
use sidekicks_std::scheduler::{
    JobCadence, JobCondition, ScheduleError, ScheduledJobHandle, Scheduler,
};
use sidekicks_store::database::writer::backup::BackupDestination;

use super::daily::Daily;
use super::publication::WritingBackup;
use super::{BACKUP_BUDGET, BackupTrigger, Backups};

/// Both the next alarm and the joinable job are selected under one lock.
#[derive(Default)]
pub(super) struct Requests {
    /// The alarm whose run is not due yet.
    pub(super) daily: Option<Arc<Daily>>,
    /// A job that can still pick up a stronger trigger.
    pub(super) pending: Option<PendingBackup>,
}

/// The job owns a due alarm until it schedules the next one at completion.
pub(super) struct PendingBackup {
    trigger: BackupTrigger,
    scheduled: ScheduledJobHandle,
    daily: Option<Arc<Daily>>,
}

/// Retires the pending slot on every exit, including a failure before copying.
pub(super) struct JoinedRequests {
    requests: Arc<Mutex<Requests>>,
    trigger: BackupTrigger,
    joined: OnceLock<Option<PendingBackup>>,
}

impl Backups {
    /// Manual requests and purges lift the daily wait for idle. Only a manual
    /// request bypasses the automatic setting. Fails after scheduler shutdown.
    pub(crate) fn request(
        self: &Arc<Self>,
        scheduler: &Scheduler,
        trigger: BackupTrigger,
    ) -> Result<(), ScheduleError> {
        self.enqueue(scheduler, trigger, SystemTime::now(), None)
    }

    /// Apply the earliest deadline and strongest trigger under one lock.
    /// A delayed alarm already claimed by another request has no more work.
    pub(super) fn enqueue(
        self: &Arc<Self>,
        scheduler: &Scheduler,
        trigger: BackupTrigger,
        now: SystemTime,
        fired: Option<&Arc<Daily>>,
    ) -> Result<(), ScheduleError> {
        let mut requests = lock(&self.requests);
        if let Some(fired) = fired
            && requests
                .daily
                .as_ref()
                .is_none_or(|alarm| !Arc::ptr_eq(fired, alarm))
        {
            return Ok(());
        }
        let due = requests.daily.as_ref().filter(|alarm| alarm.due <= now);
        let latest = due.map(|alarm| alarm.latest);
        let condition = match trigger {
            BackupTrigger::Now | BackupTrigger::AfterPurge => JobCondition::Always,
            BackupTrigger::Daily => match latest {
                Some(end) => JobCondition::WhileIdleUntil(end),
                None => return Ok(()),
            },
        };
        let Requests { pending, daily } = &mut *requests;
        let queued = if let Some(queued) = pending {
            if !queued.scheduled.allow_when(condition) {
                return Err(ScheduleError::Stopped { job: "backup" });
            }
            queued.trigger = queued.trigger.max(trigger);
            queued
        } else {
            let backups = Arc::downgrade(self);
            let job = metered_job(
                BACKUP_BUDGET,
                Box::new(move |stop| {
                    let backups = backups.upgrade();
                    async move {
                        match backups {
                            Some(backups) => backups.run(trigger, &stop).await,
                            None => Ok(None),
                        }
                    }
                    .boxed()
                }),
            );
            let scheduled = scheduler.schedule_job(
                "backup",
                condition,
                JobCadence::Delay(Duration::ZERO),
                job,
            )?;
            pending.insert(PendingBackup {
                trigger,
                scheduled,
                daily: None,
            })
        };
        if latest.is_some()
            && let Some(alarm) = daily.take()
        {
            ArmedInstant::arm(&alarm, None);
            queued.daily = Some(alarm);
        }
        Ok(())
    }
}

impl JoinedRequests {
    /// Guard the queued requests for the starting job.
    pub(super) fn new(backups: &Backups, trigger: BackupTrigger) -> Arc<Self> {
        Arc::new(Self {
            requests: Arc::clone(&backups.requests),
            trigger,
            joined: OnceLock::new(),
        })
    }

    /// A writer held behind earlier work still accepts stronger requests.
    /// The writer seals this job immediately before SQLite's first step.
    pub(super) fn destination(
        self: &Arc<Self>,
        path: PathBuf,
        active: Arc<WritingBackup>,
        held: Arc<File>,
    ) -> BackupDestination {
        let owner = Arc::downgrade(self);
        BackupDestination {
            path,
            held,
            // This also retains the destination lock through SQLite close
            // if the requesting task disappears during a step.
            verify_owner: Box::new(move || active.verify_stage()),
            starting: Box::new(move || {
                if let Some(joined) = owner.upgrade() {
                    joined.release();
                }
            }),
        }
    }

    /// Release a skipped run under the same lock as the trigger check, so a
    /// request is either seen or queues its own run.
    pub(super) fn release_if(&self, is_skipped: impl FnOnce(BackupTrigger) -> bool) -> bool {
        let mut requests = lock(&self.requests);
        let strongest = self.strongest(requests.pending.as_ref());
        if !is_skipped(strongest) {
            return false;
        }
        // Release decisions happen only before submitting a copy.
        assert!(self.joined.set(requests.pending.take()).is_ok());
        true
    }

    fn strongest(&self, pending: Option<&PendingBackup>) -> BackupTrigger {
        pending.map_or(self.trigger, |run| run.trigger.max(self.trigger))
    }

    /// Take the joined requests once. The run reads the resulting trigger
    /// after the copy, or releases an unstarted job before recording failure.
    pub(super) fn release(&self) -> BackupTrigger {
        let pending = self
            .joined
            .get_or_init(|| lock(&self.requests).pending.take());
        self.strongest(pending.as_ref())
    }
}

impl Drop for JoinedRequests {
    fn drop(&mut self) {
        let _joined = self.release();
        if let Some(alarm) = self.joined.take().flatten().and_then(|run| run.daily) {
            alarm.finished();
        }
    }
}
