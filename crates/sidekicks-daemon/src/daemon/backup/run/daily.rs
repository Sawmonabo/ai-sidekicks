//! The daily alarm falls at the first instant of the local day. It only
//! requests a metered backup. The joined job sets the next alarm when it ends.

use std::error::Error;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::armed_instant::{ArmedInstant, InstantJob};

use super::{BackupTrigger, Backups, last_finished_at};

// How long after the last run ended the daily run goes whatever runs.
const DAILY_LATEST_AFTER: Duration = Duration::from_hours(25);

/// One daily alarm, owned by the queue until due and then by the run it joined.
pub(super) struct Daily {
    timer: ArmedInstant,
    scheduler: Arc<Scheduler>,
    backups: Weak<Backups>,
    /// Earliest start on the local clock.
    pub(super) due: SystemTime,
    /// When the job must stop waiting for idle.
    pub(super) latest: SystemTime,
}

impl Backups {
    /// Schedule the first daily run. A failed last-run read fails startup.
    /// A refused timer is retried by the scheduler.
    pub(crate) async fn schedule_daily(
        self: &Arc<Self>,
        scheduler: &Arc<Scheduler>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let last_finished = self
            .read_last_run()
            .await?
            .and_then(|last_run| last_finished_at(&last_run));
        let now = SystemTime::now();
        match last_finished {
            Some(finished) => self.next_daily(scheduler, finished.min(now)),
            None => self.arm_daily(scheduler, now, now),
        }
        Ok(())
    }

    fn next_daily(self: &Arc<Self>, scheduler: &Arc<Scheduler>, finished: SystemTime) {
        let latest = finished + DAILY_LATEST_AFTER;
        let due = next_midnight(finished, &TimeZone::system()).unwrap_or(latest);
        self.arm_daily(scheduler, due.min(latest), latest);
    }

    /// Keep the alarm and its latest start together so a press can claim
    /// a due run even before the timer hands it to the scheduler.
    pub(super) fn arm_daily(
        self: &Arc<Self>,
        scheduler: &Arc<Scheduler>,
        due: SystemTime,
        latest: SystemTime,
    ) {
        let daily = Arc::new(Daily {
            timer: ArmedInstant::new(Arc::clone(scheduler), "daily backup", "daily backup retry"),
            scheduler: Arc::clone(scheduler),
            backups: Arc::downgrade(self),
            due,
            latest,
        });
        let mut requests = lock(&self.requests);
        requests.daily = Some(Arc::clone(&daily));
        ArmedInstant::arm(&daily, Some(due));
    }
}

impl Daily {
    /// The daily run ended, including when another trigger made the copy.
    pub(super) fn finished(&self) {
        if let Some(backups) = self.backups.upgrade() {
            backups.next_daily(&self.scheduler, SystemTime::now());
        }
    }
}

impl InstantJob for Daily {
    fn armed_instant(&self) -> &ArmedInstant {
        &self.timer
    }

    fn fire(
        self: Arc<Self>,
        instant: SystemTime,
    ) -> BoxFuture<'static, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            if let Some(backups) = self.backups.upgrade() {
                backups.enqueue(&self.scheduler, BackupTrigger::Daily, instant, Some(&self))?;
            }
            Ok(())
        }
        .boxed()
    }

    fn rearm(self: Arc<Self>) -> BoxFuture<'static, ()> {
        async move {
            if let Some(backups) = self.backups.upgrade() {
                let requests = lock(&backups.requests);
                if requests
                    .daily
                    .as_ref()
                    .is_some_and(|daily| Arc::ptr_eq(daily, &self))
                {
                    ArmedInstant::arm(&self, Some(self.due));
                }
            }
        }
        .boxed()
    }
}

// The first moment of the local day after the one holding `after`; `None` past jiff's range.
fn next_midnight(after: SystemTime, time_zone: &TimeZone) -> Option<SystemTime> {
    let day = Timestamp::try_from(after).ok()?.to_zoned(time_zone.clone());
    Some(SystemTime::from(day.tomorrow().ok()?.start_of_day().ok()?))
}
