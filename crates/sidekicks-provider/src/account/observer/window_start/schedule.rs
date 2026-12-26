//! One timer per account and one helper booking per wake time. Changes to the same
//! second coalesce while a helper call is in flight. A shared time stays booked until
//! its last timer lets go.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use futures::FutureExt as _;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{WakeRefusal, WakeReply, WallClock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::{JobCondition, ScheduleError, ScheduledJobHandle, Scheduler};
use tokio::sync::Notify;

use super::{TurnPurpose, WINDOW_START_JOB};
use crate::account::registry::HealthObserver;
use crate::account::wake_helper::MachineWakeHelper;

struct Timer {
    handle: ScheduledJobHandle,
    reset: SystemTime,
    wake: bool,
}

#[derive(Default)]
struct Timers {
    accounts: HashMap<ProviderAccountId, Timer>,
    // The account's home serializes paid reads. A later one always gets a new identity.
    admissions: HashMap<ProviderAccountId, (TurnPurpose, Arc<()>)>,
    pending: BTreeSet<u64>,
    updating: bool,
}

impl Timers {
    fn withdraw(&mut self, previous: Timer) {
        previous.handle.cancel();
        if previous.wake {
            self.pending.insert(booking_second(previous.reset));
        }
    }
}

// A lost reply can leave a wake on the machine. Keep it available for cancellation and
// allow the next look to confirm it again if the wake is still wanted.
struct Booking {
    reset: SystemTime,
    confirmed: bool,
}

enum WakeChange {
    Book(SystemTime),
    Cancel { second: u64, retry: bool },
}

/// Timers are updated under account publication. Only the helper's own operations wait
/// for the booked wakes, always after letting publication go.
pub(in crate::account::observer) struct WindowSchedule {
    scheduler: Arc<Scheduler>,
    on_due: Arc<dyn Fn(ProviderAccountId) + Send + Sync>,
    timers: Mutex<Option<Timers>>,
    idle: Notify,
    helper: Option<Arc<dyn MachineWakeHelper>>,
    booked: tokio::sync::Mutex<HashMap<u64, Booking>>,
}

// The wake protocol identifies a booking by whole seconds. Keep the original reset for
// the helper call and the timer, including its fractional second.
fn booking_second(reset: SystemTime) -> u64 {
    reset
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl WindowSchedule {
    /// Timers on `scheduler`'s wall clock, with wakes where the machine supports them.
    pub(in crate::account::observer) fn new(
        scheduler: Arc<Scheduler>,
        helper: Option<Arc<dyn MachineWakeHelper>>,
        on_due: Arc<dyn Fn(ProviderAccountId) + Send + Sync>,
    ) -> Self {
        Self {
            scheduler,
            on_due,
            timers: Mutex::new(Some(Timers::default())),
            idle: Notify::new(),
            helper,
            booked: tokio::sync::Mutex::default(),
        }
    }

    /// Replace this account's timer and wake together, or clear both. Fails when the
    /// scheduler cannot arm the timer or the observer has stopped.
    pub(super) fn arm(
        &self,
        id: &ProviderAccountId,
        wake: bool,
        reset: Option<SystemTime>,
    ) -> Result<(), ScheduleError> {
        let mut timers = lock(&self.timers);
        let timers = timers.as_mut().ok_or(ScheduleError::Stopped {
            job: WINDOW_START_JOB,
        })?;
        let previous = if let Some(reset) = reset {
            let on_due = Arc::clone(&self.on_due);
            let due_account = id.clone();
            let handle = self.scheduler.schedule_at(
                WINDOW_START_JOB,
                JobCondition::Always,
                reset,
                move |_| {
                    on_due(due_account.clone());
                    async { Ok(()) }.boxed()
                },
            )?;
            let wake = wake && self.helper.is_some();
            if wake {
                timers.pending.insert(booking_second(reset));
            }
            timers.accounts.insert(
                id.clone(),
                Timer {
                    handle,
                    reset,
                    wake,
                },
            )
        } else {
            timers.accounts.remove(id)
        };
        if let Some(previous) = previous {
            timers.withdraw(previous);
        }
        Ok(())
    }

    /// Apply the machine switches to every armed timer without scheduling an extra turn.
    pub(in crate::account::observer) fn configure(&self, start: bool, wake: bool) {
        let mut timers = lock(&self.timers);
        let Some(timers) = timers.as_mut() else {
            return;
        };
        if !start {
            for timer in std::mem::take(&mut timers.accounts).into_values() {
                timers.withdraw(timer);
            }
        } else if self.helper.is_some() {
            for timer in timers.accounts.values_mut() {
                if timer.wake != wake {
                    timer.wake = wake;
                    timers.pending.insert(booking_second(timer.reset));
                }
            }
        }
    }

    /// Withdraw a timer and its wake before a detached task can reapply an earlier setting.
    pub(in crate::account::observer) fn forget(&self, id: &ProviderAccountId) {
        if let Some(timers) = lock(&self.timers).as_mut()
            && let Some(timer) = timers.accounts.remove(id)
        {
            timers.withdraw(timer);
        }
    }

    /// Disarm every local timer and refuse any later attempt to rearm it.
    pub(in crate::account::observer) fn stop(&self) {
        if let Some(timers) = lock(&self.timers).take() {
            for timer in timers.accounts.into_values() {
                timer.handle.cancel();
            }
            self.idle.notify_waiters();
        }
    }

    /// Whether the observer still accepts work after the provider's setup waits.
    pub(super) fn is_running(&self) -> bool {
        lock(&self.timers).is_some()
    }

    /// Issue one revocable dispatch identity while account publication is held. Stopping
    /// drops the entire set, including a turn that is waiting on its provider's launcher.
    pub(super) fn admit(&self, id: &ProviderAccountId, purpose: TurnPurpose) -> Option<Weak<()>> {
        let mut timers = lock(&self.timers);
        let timers = timers.as_mut()?;
        let claim = Arc::new(());
        let admission = Arc::downgrade(&claim);
        timers.admissions.insert(id.clone(), (purpose, claim));
        Some(admission)
    }

    /// A retired credential withdraws any unsent request.
    pub(in crate::account::observer) fn withdraw(&self, id: &ProviderAccountId) {
        if let Some(timers) = lock(&self.timers).as_mut() {
            timers.admissions.remove(id);
        }
    }

    /// A window opt-out leaves ordinary token checks alone. Only a manual check
    /// survives a freshness opt-out.
    pub(in crate::account::observer) fn opt_out(&self, keep_checks: bool) {
        if let Some(timers) = lock(&self.timers).as_mut() {
            timers.admissions.retain(|_, (purpose, _)| match purpose {
                TurnPurpose::Limits(writer, _) => keep_checks || *writer == HealthObserver::Probe,
                TurnPurpose::Window => false,
            });
        }
    }

    /// Claim the helper queue for one task, picking up later changes before it ends.
    pub(super) fn begin_update(&self) -> bool {
        let mut timers = lock(&self.timers);
        let Some(timers) = timers.as_mut() else {
            return false;
        };
        if timers.updating || timers.pending.is_empty() {
            return false;
        }
        timers.updating = true;
        true
    }

    fn next_update(&self, retries: &mut BTreeSet<u64>) -> Option<WakeChange> {
        let mut timers = lock(&self.timers);
        let timers = timers.as_mut()?;
        if let Some(second) = timers.pending.pop_first() {
            // A new request for this time supersedes any failed cancellation.
            retries.remove(&second);
            return Some(
                timers
                    .accounts
                    .values()
                    .filter(|timer| timer.wake)
                    .map(|timer| timer.reset)
                    .find(|reset| booking_second(*reset) == second)
                    .map_or(
                        WakeChange::Cancel {
                            second,
                            retry: true,
                        },
                        WakeChange::Book,
                    ),
            );
        }
        // A new or rearmed timer always queues its time above before this lock drops.
        if let Some(second) = retries.pop_first() {
            return Some(WakeChange::Cancel {
                second,
                retry: false,
            });
        }
        timers.updating = false;
        self.idle.notify_waiters();
        None
    }

    /// Wait for the detached task to settle its changes, including any already in flight.
    pub(super) async fn wait_idle(&self) {
        loop {
            let idle = self.idle.notified();
            if !lock(&self.timers)
                .as_ref()
                .is_some_and(|timers| timers.updating)
            {
                return;
            }
            idle.await;
        }
    }

    /// Check the current need for each changed time just before its helper call. Neither
    /// a failed booking nor a failed cancellation retries on an unrelated account's look.
    pub(super) async fn apply_pending(&self, clock: &dyn WallClock) {
        let helper = self.helper.as_deref().expect("only a helper queues wakes");
        let mut booked = self.booked.lock().await;
        let now = clock.now();
        booked.retain(|_, booking| booking.reset > now);
        let mut retries = BTreeSet::new();
        while let Some(change) = self.next_update(&mut retries) {
            let reset = match change {
                WakeChange::Book(reset) => reset,
                WakeChange::Cancel { second, retry } => {
                    cancel(helper, &mut booked, second).await;
                    if retry && booked.contains_key(&second) {
                        retries.insert(second);
                    }
                    continue;
                }
            };
            let second = booking_second(reset);
            if reset <= clock.now() || booked.get(&second).is_some_and(|booking| booking.confirmed)
            {
                continue;
            }
            match helper.book(reset).await {
                Ok(WakeReply::Booked) => {
                    booked.insert(
                        second,
                        Booking {
                            reset,
                            confirmed: true,
                        },
                    );
                }
                Ok(reply) => tracing::warn!(
                    reply = %reply, "the wake helper did not book a window's wake"
                ),
                Err(error) => {
                    booked.insert(
                        second,
                        Booking {
                            reset,
                            confirmed: false,
                        },
                    );
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a window's wake could not be confirmed"
                    );
                }
            }
        }
    }

    /// Before the last uninstall, retry each outstanding cancellation once. Never remove
    /// the helper while a timer still needs it or a booking may remain on the machine.
    pub(in crate::account::observer) async fn release_wakes(&self, clock: &dyn WallClock) -> bool {
        let Some(helper) = &self.helper else {
            return true;
        };
        self.wait_idle().await;
        let mut booked = self.booked.lock().await;
        if !lock(&self.timers)
            .as_ref()
            .is_some_and(|timers| timers.accounts.values().all(|timer| !timer.wake))
        {
            return false;
        }
        let now = clock.now();
        booked.retain(|_, booking| booking.reset > now);
        for second in booked.keys().copied().collect::<Vec<_>>() {
            cancel(helper.as_ref(), &mut booked, second).await;
        }
        booked.is_empty()
    }
}

async fn cancel(helper: &dyn MachineWakeHelper, booked: &mut HashMap<u64, Booking>, second: u64) {
    let Some(booking) = booked.get_mut(&second) else {
        return;
    };
    booking.confirmed = false;
    match helper.cancel(booking.reset).await {
        Ok(WakeReply::Canceled | WakeReply::Refused(WakeRefusal::NotBooked)) => {
            booked.remove(&second);
        }
        Ok(reply) => tracing::warn!(
            reply = %reply, "the wake helper did not cancel a window's wake"
        ),
        Err(error) => tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "a window's wake could not be canceled"
        ),
    }
}
