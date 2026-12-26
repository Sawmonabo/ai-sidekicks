//! One job per account and one booking per wake time. Changes to the same
//! second coalesce while a helper call is in flight. A shared time stays booked until
//! its last timer lets go.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::{WakeRefusal, WakeReply, WakeTimer, WallClock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::armed_instant::{ARM_RETRY_DELAY, ArmedInstant, InstantJob};
use sidekicks_std::scheduler::{
    JobCondition, ScheduleError, ScheduledJobHandle, ScheduledJobOutcome, Scheduler,
};
use tokio::sync::Notify;

use super::resets::AccountWindows;
use super::{ObserverShared, TurnPurpose, WINDOW_START_JOB};
use crate::account::registry::HealthObserver;
use crate::account::registry::read_hold::ReadHold;
use crate::account::wake_helper::MachineWakeHelper;

struct Timer {
    job: Arc<ResetJob>,
    wake_resets: BTreeSet<SystemTime>,
    wake: bool,
}

// The account keeps one job. Only the currently enrolled job can retry a refused instant.
struct ResetJob {
    armed: ArmedInstant,
    observer: Weak<ObserverShared>,
    account: ProviderAccountId,
    check_at: SystemTime,
}

#[derive(Default)]
struct Timers {
    accounts: HashMap<ProviderAccountId, Timer>,
    // The account's home serializes paid reads. A later one always gets a new identity.
    admissions: HashMap<ProviderAccountId, (TurnPurpose, Option<Arc<()>>)>,
    pending: BTreeSet<u64>,
    reconcile: bool,
    recovery: Option<ScheduledJobHandle>,
    updating: bool,
    // A stop drops the service's timer handles as soon as any in-flight update ends.
    booked: Arc<tokio::sync::Mutex<HashMap<u64, Booking>>>,
}

impl Timers {
    // A newer observation can make an unsent start unnecessary during provider setup.
    // A pasted token's ordinary limits check has separate consent.
    fn withdraw_window(
        &mut self,
        id: &ProviderAccountId,
        generation: Option<CredentialGeneration>,
    ) {
        if let Some((TurnPurpose::Window(admitted), claim)) = self.admissions.get_mut(id)
            && generation.is_none_or(|generation| generation == *admitted)
        {
            *claim = None;
        }
    }

    fn withdraw(&mut self, previous: Timer) {
        ArmedInstant::arm(&previous.job, None);
        if previous.wake {
            self.pending
                .extend(previous.wake_resets.into_iter().map(booking_second));
        }
    }
}

// A lost reply can leave a wake on the machine. Keep it available for cancellation and
// allow the next look to confirm it again if the wake is still wanted.
struct Booking {
    reset: SystemTime,
    confirmed: bool,
    // A direct wake is canceled by dropping this handle. A helper owns its own queue.
    timer: Option<WakeTimer>,
}

enum WakeChange {
    Reconcile,
    Book(SystemTime),
    Cancel { second: u64, retry: bool },
}

/// Jobs change under account publication. Publication never waits for helper I/O.
pub(in crate::account::observer) struct WindowSchedule {
    scheduler: Arc<Scheduler>,
    observer: Weak<ObserverShared>,
    timers: Mutex<Option<Timers>>,
    idle: Notify,
    helper: Option<Arc<dyn MachineWakeHelper>>,
}

// The wake protocol identifies a booking by whole seconds. Keep the original reset for
// the helper call and the timer, including its fractional second.
fn booking_second(reset: SystemTime) -> u64 {
    reset
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn release_held_resets(resets: &mut BTreeSet<SystemTime>, held_until: Option<&WireInstant>) {
    if let Some(until) = held_until.and_then(WireInstant::timestamp) {
        *resets = resets.split_off(&SystemTime::from(until));
    }
}

impl WindowSchedule {
    /// Timers on `scheduler`'s wall clock, with wakes where the machine supports them.
    pub(in crate::account::observer) fn new(
        scheduler: Arc<Scheduler>,
        helper: Option<Arc<dyn MachineWakeHelper>>,
        observer: Weak<ObserverShared>,
    ) -> Self {
        Self {
            scheduler,
            observer,
            timers: Mutex::new(Some(Timers::default())),
            idle: Notify::new(),
            helper,
        }
    }

    /// Replace this account's job and wakes together. A refused job stays enrolled for
    /// the scheduler's retry with only its current wakes. Fails if observation stopped.
    pub(super) fn arm(
        &self,
        id: &ProviderAccountId,
        wake: bool,
        windows: &AccountWindows,
        now: jiff::Timestamp,
    ) -> Result<(), ScheduleError> {
        // A reset may be behind us while its check still lies ahead.
        let mut wake_resets: BTreeSet<_> = windows.wake_resets(now).collect();
        let next = windows.next_check(now);
        release_held_resets(&mut wake_resets, windows.held_until.as_ref());
        let mut timers = lock(&self.timers);
        let timers = timers.as_mut().ok_or(ScheduleError::Stopped {
            job: WINDOW_START_JOB,
        })?;
        if windows.due_at(now).is_none() {
            timers.withdraw_window(id, None);
        }
        let Some(check_at) = next else {
            if let Some(previous) = timers.accounts.remove(id) {
                timers.withdraw(previous);
            }
            return Ok(());
        };
        if wake {
            timers
                .pending
                .extend(wake_resets.iter().copied().map(booking_second));
        }
        if let Some(timer) = timers.accounts.get_mut(id)
            && timer.job.check_at == check_at
        {
            if timer.wake {
                timers
                    .pending
                    .extend(timer.wake_resets.iter().copied().map(booking_second));
            }
            timer.wake_resets = wake_resets;
            timer.wake = wake;
            // A fire may have disarmed the job just before the clock moved back.
            // Reusing the same owner leaves an already armed instant alone.
            ArmedInstant::arm(&timer.job, Some(check_at));
            return Ok(());
        }
        if let Some(previous) = timers.accounts.remove(id) {
            timers.withdraw(previous);
        }
        let job = Arc::new(ResetJob {
            armed: ArmedInstant::new(
                Arc::clone(&self.scheduler),
                WINDOW_START_JOB,
                "provider account window retry",
            ),
            observer: self.observer.clone(),
            account: id.clone(),
            check_at,
        });
        ArmedInstant::arm(&job, Some(check_at));
        timers.accounts.insert(
            id.clone(),
            Timer {
                job,
                wake_resets,
                wake,
            },
        );
        Ok(())
    }

    /// Remove only this account's affected bookings as its stored hold advances.
    pub(in crate::account::observer) fn apply_hold(&self, id: &ProviderAccountId, hold: &ReadHold) {
        let mut timers = lock(&self.timers);
        let Some(timers) = timers.as_mut() else {
            return;
        };
        timers.withdraw_window(id, None);
        if let Some(timer) = timers.accounts.get_mut(id) {
            if timer.wake {
                timers
                    .pending
                    .extend(timer.wake_resets.iter().copied().map(booking_second));
            }
            release_held_resets(&mut timer.wake_resets, hold.held_until.as_ref());
        }
    }

    /// Apply the machine switches to every armed timer without scheduling an extra turn.
    pub(in crate::account::observer) fn configure(&self, start: bool, wake: bool) {
        let mut timers = lock(&self.timers);
        let Some(timers) = timers.as_mut() else {
            return;
        };
        // Startup and every machine switch change reconcile even an empty account set.
        timers.reconcile = self.helper.is_some();
        if !start {
            for timer in std::mem::take(&mut timers.accounts).into_values() {
                timers.withdraw(timer);
            }
        } else {
            for timer in timers.accounts.values_mut() {
                if timer.wake != wake {
                    timer.wake = wake;
                    timers
                        .pending
                        .extend(timer.wake_resets.iter().copied().map(booking_second));
                }
            }
        }
    }

    /// Withdraw a timer and its wake before a detached task can reapply an earlier setting.
    pub(in crate::account::observer) fn forget(&self, id: &ProviderAccountId) {
        if let Some(timers) = lock(&self.timers).as_mut() {
            timers.withdraw_window(id, None);
            if let Some(timer) = timers.accounts.remove(id) {
                timers.withdraw(timer);
            }
        }
    }

    /// Disarm every local timer and refuse any later attempt to rearm it.
    pub(in crate::account::observer) fn stop(&self) {
        let removed = lock(&self.timers).take();
        if let Some(timers) = removed {
            if let Some(retry) = timers.recovery {
                retry.cancel();
            }
            for timer in timers.accounts.into_values() {
                ArmedInstant::arm(&timer.job, None);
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
        timers.admissions.insert(id.clone(), (purpose, Some(claim)));
        Some(admission)
    }

    /// Withdraw an unsent start without dropping future wakes. A committed push
    /// can withdraw only a start on the credential it observed.
    pub(in crate::account::observer) fn withdraw_window(
        &self,
        id: &ProviderAccountId,
        generation: Option<CredentialGeneration>,
    ) {
        if let Some(timers) = lock(&self.timers).as_mut() {
            timers.withdraw_window(id, generation);
        }
    }

    /// Only a withdrawn window check may be revisited. Opt-out and credential
    /// replacement remove the entire admission, including its purpose.
    pub(super) fn needs_recheck(&self, id: &ProviderAccountId) -> bool {
        lock(&self.timers).as_ref().is_some_and(|timers| {
            matches!(
                timers.admissions.get(id),
                Some((TurnPurpose::Window(_), None))
            )
        })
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
                TurnPurpose::Window(_) => false,
            });
        }
    }

    /// Claim the wake queue for one task, picking up later changes before it ends.
    pub(super) fn begin_update(&self) -> bool {
        let mut timers = lock(&self.timers);
        let Some(timers) = timers.as_mut() else {
            return false;
        };
        if timers.updating || (timers.pending.is_empty() && !timers.reconcile) {
            return false;
        }
        timers.updating = true;
        true
    }

    fn next_update(
        &self,
        batch: &mut VecDeque<(u64, Option<SystemTime>)>,
        retries: &mut BTreeSet<u64>,
    ) -> Option<WakeChange> {
        let mut timers = lock(&self.timers);
        let timers = timers.as_mut()?;
        if std::mem::take(&mut timers.reconcile) {
            timers
                .pending
                .extend(batch.drain(..).map(|(second, _)| second));
            return Some(WakeChange::Reconcile);
        }
        loop {
            while let Some((second, reset)) = batch.pop_front() {
                // If the time changed during a helper call, the next batch decides it.
                if !timers.pending.contains(&second) {
                    retries.remove(&second);
                    return Some(reset.map_or(
                        WakeChange::Cancel {
                            second,
                            retry: true,
                        },
                        WakeChange::Book,
                    ));
                }
            }
            if timers.pending.is_empty() {
                break;
            }
            // Take one snapshot for all changed seconds, including shared wakes.
            let mut changes: BTreeMap<_, Option<SystemTime>> = std::mem::take(&mut timers.pending)
                .into_iter()
                .map(|second| (second, None))
                .collect();
            for timer in timers.accounts.values().filter(|timer| timer.wake) {
                for &reset in &timer.wake_resets {
                    if let Some(selected) = changes.get_mut(&booking_second(reset)) {
                        *selected = Some(selected.map_or(reset, |prior| prior.min(reset)));
                    }
                }
            }
            // Free stale bookings before requesting new ones, even if every old slot
            // was occupied and the new resets are earlier.
            for (second, reset) in changes {
                if reset.is_none() {
                    batch.push_front((second, reset));
                } else {
                    batch.push_back((second, reset));
                }
            }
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

    /// Direct timers must be restored by startup. A helper owns its timers across
    /// service restarts, so a slow helper never holds up startup.
    pub(in crate::account::observer) async fn wait_for_direct_timers(&self) {
        if self.helper.is_none() {
            self.wait_idle().await;
        }
    }

    /// Wait for the detached task to settle its changes, including any already in flight.
    pub(in crate::account::observer) async fn wait_idle(&self) {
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

    async fn bookings(&self) -> Option<tokio::sync::OwnedMutexGuard<HashMap<u64, Booking>>> {
        let booked = Arc::clone(&lock(&self.timers).as_ref()?.booked);
        Some(booked.lock_owned().await)
    }

    // Import only a complete inventory. Keep uncertain changes available for another
    // cancellation if the helper cannot report them. The current account set decides
    // which of the returned instants should be kept.
    async fn reconcile(&self, booked: &mut HashMap<u64, Booking>) -> bool {
        let Some(helper) = &self.helper else {
            return true;
        };
        let mut confirmed = true;
        let resets = match helper.booked().await {
            Ok(resets) => resets,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the wake helper's bookings could not be recovered"
                );
                confirmed = false;
                None
            }
        };
        let mut timers = lock(&self.timers);
        let Some(timers) = timers.as_mut() else {
            return true;
        };
        let Some(resets) = resets else {
            timers.pending.extend(
                booked
                    .iter()
                    .filter_map(|(&second, booking)| (!booking.confirmed).then_some(second)),
            );
            return confirmed;
        };
        timers.pending.extend(booked.keys().copied());
        booked.clear();
        for reset in resets {
            let second = booking_second(reset);
            timers.pending.insert(second);
            booked.insert(
                second,
                Booking {
                    reset,
                    confirmed: true,
                    timer: None,
                },
            );
        }
        true
    }

    // An empty account set or suspended parent has no later window check to
    // finish an interrupted cancellation. Rejoin this queue through the service
    // scheduler. The retry cannot start an account turn or install a helper.
    fn retry_changes(&self) {
        let mut timers = lock(&self.timers);
        let Some(timers) = timers.as_mut() else {
            return;
        };
        if timers.recovery.is_some() {
            return;
        }
        let shared = self.observer.clone();
        match self.scheduler.schedule(
            "retry window wake changes",
            JobCondition::Always,
            ARM_RETRY_DELAY,
            move |_| {
                if let Some(observer) = shared.upgrade() {
                    if let Some(timers) = lock(&observer.windows.timers).as_mut() {
                        timers.recovery = None;
                        timers.reconcile = true;
                    }
                    observer.spawn_wake_update();
                }
                async { Ok(()) }.boxed()
            },
        ) {
            Ok(retry) => timers.recovery = Some(retry),
            Err(error) => tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "the scheduler stopped before a wake retry"
            ),
        }
    }

    /// Check the current need for each changed time just before booking. Neither
    /// a failed booking nor a failed cancellation retries on an unrelated account's look.
    pub(super) async fn apply_pending(&self, clock: &dyn WallClock) {
        let Some(mut booked) = self.bookings().await else {
            return;
        };
        let now = clock.now();
        booked.retain(|_, booking| booking.reset > now);
        let mut inventory_confirmed = true;
        let mut batch = VecDeque::new();
        let mut retries = BTreeSet::new();
        while let Some(change) = self.next_update(&mut batch, &mut retries) {
            let reset = match change {
                WakeChange::Reconcile => {
                    inventory_confirmed = self.reconcile(&mut booked).await;
                    continue;
                }
                WakeChange::Book(reset) => reset,
                WakeChange::Cancel { second, retry } => {
                    cancel(self.helper.as_deref(), &mut booked, second).await;
                    if retry && booked.contains_key(&second) {
                        retries.insert(second);
                    }
                    continue;
                }
            };
            let second = booking_second(reset);
            if reset <= clock.now() {
                continue;
            }
            if let Some(booking) = booked.get_mut(&second)
                && booking.confirmed
            {
                // A direct wake can have fired even though the clock now reads
                // before its due time. A helper still owns its own queue.
                let Some(timer) = &mut booking.timer else {
                    continue;
                };
                match timer.take_signal() {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "could not verify a wake timer before replacing it"
                    ),
                }
                booked.remove(&second);
            }
            let Some(helper) = &self.helper else {
                // As on the wire, all resets within a second share its start.
                let reset = SystemTime::UNIX_EPOCH + Duration::from_secs(second);
                match clock.wake_for_reset(reset) {
                    Ok(Some(timer)) => {
                        booked.insert(
                            second,
                            Booking {
                                reset,
                                confirmed: true,
                                timer: Some(timer),
                            },
                        );
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a window's wake could not be scheduled"
                    ),
                }
                continue;
            };
            match helper.book(reset).await {
                Ok(WakeReply::Booked) => {
                    booked.insert(
                        second,
                        Booking {
                            reset,
                            confirmed: true,
                            timer: None,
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
                            timer: None,
                        },
                    );
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a window's wake could not be confirmed"
                    );
                }
            }
        }
        if !inventory_confirmed || booked.values().any(|booking| !booking.confirmed) {
            self.retry_changes();
        }
    }

    /// Before the last uninstall, retry each outstanding cancellation once. Never remove
    /// the helper while in use. Only an uninstaller that confirms cancellation itself
    /// can take over a booking the ordinary socket could not cancel.
    pub(in crate::account::observer) async fn release_wakes(&self, clock: &dyn WallClock) -> bool {
        self.wait_idle().await;
        let Some(mut booked) = self.bookings().await else {
            return false;
        };
        if !lock(&self.timers)
            .as_ref()
            .is_some_and(|timers| timers.accounts.values().all(|timer| !timer.wake))
        {
            return false;
        }
        let now = clock.now();
        booked.retain(|_, booking| booking.reset > now);
        for second in booked.keys().copied().collect::<Vec<_>>() {
            cancel(self.helper.as_deref(), &mut booked, second).await;
        }
        booked.is_empty()
            || self
                .helper
                .as_ref()
                .is_some_and(|helper| helper.cancels_on_removal())
    }
}

impl ResetJob {
    // Cancellation can race work the scheduler has already handed off.
    fn while_current(self: &Arc<Self>, apply: impl FnOnce(&Arc<ObserverShared>)) {
        let Some(observer) = self.observer.upgrade() else {
            return;
        };
        let timers = lock(&observer.windows.timers);
        if let Some(timers) = timers.as_ref()
            && let Some(timer) = timers.accounts.get(&self.account)
            && Arc::ptr_eq(&timer.job, self)
        {
            apply(&observer);
        }
    }
}

impl InstantJob for ResetJob {
    fn armed_instant(&self) -> &ArmedInstant {
        &self.armed
    }

    fn fire(self: Arc<Self>, _instant: SystemTime) -> BoxFuture<'static, ScheduledJobOutcome> {
        async move {
            self.while_current(|observer| {
                // The clock can move back between the signal and this handoff.
                if self.check_at > observer.wall_clock.now() {
                    ArmedInstant::arm(&self, Some(self.check_at));
                } else {
                    Arc::clone(observer).spawn_window_start(self.account.clone());
                }
            });
            Ok(())
        }
        .boxed()
    }

    fn rearm(self: Arc<Self>) -> BoxFuture<'static, ()> {
        async move {
            self.while_current(|_| {
                ArmedInstant::arm(&self, Some(self.check_at));
            });
        }
        .boxed()
    }
}

async fn cancel(
    helper: Option<&dyn MachineWakeHelper>,
    booked: &mut HashMap<u64, Booking>,
    second: u64,
) {
    let Some(helper) = helper else {
        booked.remove(&second);
        return;
    };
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
