//! Each observed account's own repeating job on the daemon's scheduler: due every five minutes,
//! the first delays of accounts started together spread across those minutes, and a job restarted
//! by a read taken outside it, so its next run comes a whole interval after that read.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::{
    JobCadence, JobCondition, ScheduleError, ScheduledJobHandle, ScheduledJobOutcome, Scheduler,
};

use super::{ObserverShared, ProviderAccountObserver, ReadAsker};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::registry::RegisteredAccount;

/// How often an account is read.
pub const OBSERVATION_INTERVAL: Duration = Duration::from_mins(5);

const OBSERVATION_JOB: &str = "provider account observation";

// Give the account registry one chance to recover a missed row or a failed listing.
// A second failure waits for a later edit or daemon start.
const RECOVERY_DELAY: Duration = Duration::from_secs(1);

/// What a due job calls with its account; it starts the read and returns at once, so a read never
/// holds the scheduler's task.
pub(super) type ObservationDue = Arc<dyn Fn(ProviderAccountId, Weak<()>, ReadAsker) + Send + Sync>;

/// A completed interactive login needs its first free read as soon as the broker lets go.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FirstRead {
    SignIn(CredentialGeneration),
    After(Duration),
}

/// The observed accounts' jobs, one per account.
pub(super) struct ObservationSchedule {
    scheduler: Arc<Scheduler>,
    on_due: ObservationDue,
    maintenance_retry: Mutex<Option<ScheduledJobHandle>>,
    // None after stop. A job already running must not be able to rearm the observer.
    jobs: Mutex<Option<HashMap<ProviderAccountId, ObservationJob>>>,
}

struct ObservationJob {
    handle: ScheduledJobHandle,
    // A callback waiting for the provider cannot outlive its interval, even across
    // a rapid opt-out and opt-in. Only this slot keeps its claim alive.
    _claim: Arc<()>,
    recovering: bool,
}

impl FirstRead {
    /// Empty registrations and pasted credentials keep their normal interval. In particular,
    /// registering a token cannot bring forward a check that costs a model turn.
    pub(super) fn for_registration(account: &RegisteredAccount) -> Self {
        if account.observed_auth_mode == Some(ProviderAuthMode::OauthSubscription)
            && account.signed_in_at.is_some()
            && account.limits_read_at.is_none()
            && account
                .health
                .as_ref()
                .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated)
        {
            Self::SignIn(account.credential_generation)
        } else {
            Self::After(OBSERVATION_INTERVAL)
        }
    }
}

impl ObservationSchedule {
    /// Jobs on `scheduler` that call `on_due`.
    pub(super) fn new(scheduler: Arc<Scheduler>, on_due: ObservationDue) -> Self {
        Self {
            scheduler,
            on_due,
            maintenance_retry: Mutex::default(),
            jobs: Mutex::new(Some(HashMap::new())),
        }
    }

    /// The first delays of `count` accounts started together, spread evenly across one interval.
    pub(super) fn spread_first_delays(count: usize) -> impl Iterator<Item = Duration> {
        let slots = u32::try_from(count.max(1)).unwrap_or(u32::MAX);
        (0..slots).map(move |slot| OBSERVATION_INTERVAL * slot / slots)
    }

    /// Replace the account's job. Refused once the scheduler has stopped.
    pub(super) fn watch(
        &self,
        account_id: ProviderAccountId,
        first: FirstRead,
    ) -> Result<(), ScheduleError> {
        let mut jobs = lock(&self.jobs);
        let jobs = jobs.as_mut().ok_or(ScheduleError::Stopped {
            job: OBSERVATION_JOB,
        })?;
        let job = self.schedule(&account_id, first)?;
        if let Some(replaced) = jobs.insert(account_id, job) {
            replaced.handle.cancel();
        }
        Ok(())
    }

    /// Reserve the account's ordinary slot for one fresh read if it lacks an observation job.
    /// A watch, opt-out, removal or stop cancels it just like the ordinary job.
    pub(super) fn recover(
        &self,
        observer: Weak<ObserverShared>,
        account_id: &ProviderAccountId,
    ) -> Result<(), ScheduleError> {
        let mut jobs = lock(&self.jobs);
        let jobs = jobs.as_mut().ok_or(ScheduleError::Stopped {
            job: OBSERVATION_JOB,
        })?;
        if jobs.contains_key(account_id) {
            return Ok(());
        }
        let recovery = Arc::new(());
        let attempt = Arc::downgrade(&recovery);
        let id = account_id.clone();
        let handle = self.scheduler.schedule_job(
            OBSERVATION_JOB,
            JobCondition::Always,
            JobCadence::Delay(RECOVERY_DELAY),
            move |_| recover_watch(observer.clone(), id.clone(), attempt.clone()).boxed(),
        )?;
        jobs.insert(
            account_id.clone(),
            ObservationJob {
                handle,
                _claim: recovery,
                recovering: true,
            },
        );
        Ok(())
    }

    fn schedule(
        &self,
        account_id: &ProviderAccountId,
        first: FirstRead,
    ) -> Result<ObservationJob, ScheduleError> {
        let on_due = Arc::clone(&self.on_due);
        let due_account = account_id.clone();
        let claim = Arc::new(());
        let interval = Arc::downgrade(&claim);
        let (first_delay, mut asker) = match first {
            FirstRead::SignIn(generation) => (Duration::ZERO, ReadAsker::SignIn(generation)),
            FirstRead::After(delay) => (delay, ReadAsker::FirstCadence),
        };
        let handle = self.scheduler.schedule_repeating(
            OBSERVATION_JOB,
            JobCondition::Always,
            OBSERVATION_INTERVAL,
            first_delay,
            move |_| {
                on_due(due_account.clone(), interval.clone(), asker);
                asker = ReadAsker::Cadence;
                async { Ok(()) }.boxed()
            },
        )?;
        Ok(ObservationJob {
            handle,
            _claim: claim,
            recovering: false,
        })
    }

    /// Restart a watched account for a full interval, or wait out a paid check's
    /// remaining interval only if the same job still holds it. Fails after stop.
    pub(super) fn restart(
        &self,
        account_id: &ProviderAccountId,
        remaining: Option<(&Weak<()>, Duration)>,
    ) -> Result<(), ScheduleError> {
        // A concurrent opt-out must not be undone between the lookup and replacement.
        if let Some(job) = lock(&self.jobs)
            .as_mut()
            .and_then(|jobs| jobs.get_mut(account_id))
            && !job.recovering
            && remaining.is_none_or(|(claim, _)| claim.strong_count() != 0)
        {
            let delay = remaining.map_or(OBSERVATION_INTERVAL, |(_, delay)| delay);
            let next = self.schedule(account_id, FirstRead::After(delay))?;
            std::mem::replace(job, next).handle.cancel();
        }
        Ok(())
    }

    /// Removes `account_id`'s job.
    pub(super) fn forget(&self, account_id: &ProviderAccountId) {
        if let Some(job) = lock(&self.jobs)
            .as_mut()
            .and_then(|jobs| jobs.remove(account_id))
        {
            job.handle.cancel();
        }
    }

    /// Cancel every interval and pending recovery while allowing a later opt-in.
    pub(super) fn pause(&self) {
        if let Some(jobs) = lock(&self.jobs).as_mut() {
            for (_, job) in jobs.drain() {
                job.handle.cancel();
            }
        }
    }

    /// Retry a failed account listing once after a settings file repair. Re-read the
    /// live settings under publication when due so a later opt-out always wins.
    pub(super) fn recover_maintenance(
        &self,
        observer: Weak<ObserverShared>,
    ) -> Result<(), ScheduleError> {
        let mut retry = lock(&self.maintenance_retry);
        if retry.is_none() && lock(&self.jobs).is_some() {
            *retry = Some(self.scheduler.schedule_job(
                OBSERVATION_JOB,
                JobCondition::Always,
                JobCadence::Delay(RECOVERY_DELAY),
                move |_| retry_maintenance(observer.clone()).boxed(),
            )?);
        }
        Ok(())
    }

    /// Stops the schedule and removes every job.
    pub(super) fn forget_all(&self) {
        let jobs = lock(&self.jobs).take();
        if let Some(retry) = lock(&self.maintenance_retry).take() {
            retry.cancel();
        }
        if let Some(jobs) = jobs {
            for job in jobs.into_values() {
                job.handle.cancel();
            }
        }
    }
}

async fn retry_maintenance(observer: Weak<ObserverShared>) -> ScheduledJobOutcome {
    let Some(shared) = observer.upgrade() else {
        return Ok(());
    };
    let observer = ProviderAccountObserver { shared };
    let _publication = observer.shared.registry.publication().await;
    let schedule = &observer.shared.schedule;
    if lock(&schedule.maintenance_retry).take().is_some() && lock(&schedule.jobs).is_some() {
        observer.sync_maintenance(None).await?;
    }
    Ok(())
}

// Take the publication hold before claiming a due recovery, so no later setting or removal
// can be overtaken between checking the current row and applying its schedule.
async fn recover_watch(
    observer: Weak<ObserverShared>,
    account_id: ProviderAccountId,
    attempt: Weak<()>,
) -> ScheduledJobOutcome {
    let Some(shared) = observer.upgrade() else {
        return Ok(());
    };
    let observer = ProviderAccountObserver { shared };
    let _publication = observer.shared.registry.publication().await;
    if attempt.strong_count() == 0 {
        return Ok(());
    }
    let account = observer.shared.registry.read(account_id.clone()).await;
    {
        let mut jobs = lock(&observer.shared.schedule.jobs);
        let Some(jobs) = jobs.as_mut() else {
            return Ok(());
        };
        if attempt.strong_count() == 0 {
            return Ok(());
        }
        jobs.remove(&account_id);
    }
    match account {
        Ok(account) => observer.watch(&account)?,
        Err(ProviderAccountRegistryError::NotFound) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
