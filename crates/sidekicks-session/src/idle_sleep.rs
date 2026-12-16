//! The idle sleep: one daemon-wide check every five minutes stops the process of a session idle for
//! thirty minutes with nothing holding it, deciding again under the session's transition lock, and
//! a message to a sleeping session wakes it first. What sleeps, and how, is the session's driver's:
//! a provider whose sessions never sleep answers no holds and stays awake. A recurring job the
//! provider keeps holds its session awake for as long as the provider reports it, since a sleeping
//! session's job makes no run; a wake-up or a one-shot job holds it until two minutes after it
//! fires. The kept fires are stored at each check, before a sleep and at the daemon's stop, just
//! before its drivers shut down, so the daemon's next start queues the resume of each sleeping
//! session that keeps a live recurring job, a few brought up at a time, arms the wake of every
//! other one two minutes before its next one-shot fire, through the program's scheduler on the
//! wall clock, and leaves the rest asleep; the rows of a session closed or deleted meanwhile go. A
//! driver also has the fires stored as soon as those it keeps change. A scheduled wake that fails
//! leaves the session asleep with the wake of its next fire armed, never the same fire again; a
//! resume for a recurring job that fails is queued again at a later check, each wait twice the one
//! before up to an hour. A resume the driver defers,
//! every run in progress waiting on the person, pausing or stopping, is no failure: it is tried
//! once more at once, and a second deferral leaves the session asleep until its live runs change,
//! the person's answer waking it.
//!
//! The run queue's provider sessions, the one place a session's process opens, tell the idle sleep
//! of each opening and close, and a sleeping session is brought up through them.
//!
//! A session's place: awake (its idle clock running once nothing holds it), stopping (under its
//! transition lock), asleep, or waking (one resume). A wake trigger while stopping is kept and
//! wakes the session once its process exited; triggers while waking join the one resume and are
//! answered in arrival order, each failed when the resume fails, which leaves the session asleep.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::idle_sleep::{KeptSchedule, SessionSleepState};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::session_wake::SessionWaker;
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::{JobCondition, ScheduleError, ScheduledJobHandle, Scheduler};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio::sync::{Notify, Semaphore, SetOnce, SetOnceError, oneshot};
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use crate::driver_resolution::read_session_driver;
use crate::idle_sleep::holds::{
    HoldSources, LiveRunStates, SessionHolds, read_live_runs, read_session_holds,
};
use crate::idle_sleep::kept_schedules::{
    FIRE_MARGIN, delete_schedules_statement, drop_expired_jobs, holds_recurring_job, next_wake_at,
    read_stored_schedules,
};
use crate::idle_sleep::openings::{SessionProcessFollower, SessionProcessWaker, SessionStartTurn};
use crate::idle_sleep::recurring_resumes::{QueuedResumeTurn, RESUME_SLOTS, ResumeRetry};
use crate::run::start_request::DaemonStopRefusal;

mod check;
mod holds;
pub mod kept_schedules;
pub mod openings;
mod recurring_resumes;

/// The statements the idle sleep prepares on a pooled connection: a session's live runs, its
/// waiting messages, its state, its lead's binding, and every session's kept schedules.
pub const IDLE_SLEEP_STATEMENT_CAPACITY: usize = 5;

/// How long a session stays idle, nothing holding it, before its process is stopped.
const IDLE_LIMIT: Duration = Duration::from_mins(30);

/// A scheduled wake's name in the program's log.
const SCHEDULED_WAKE_JOB: &str = "idle sleep scheduled wake";

/// Why the idle sleep could not read, stop or wake a session.
#[derive(Debug, thiserror::Error)]
pub enum IdleSleepError {
    /// The session is not one this daemon holds (`session.notFound`), or no registered driver
    /// answers its provider (`provider.notFound`).
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// SQLite refused a read of a hold or of the kept schedules, or a stored value did not read.
    #[error("a read of the idle sleep's holds or kept schedules failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The kept schedules were not stored.
    #[error("the idle sleep's kept schedules were not stored")]
    Write(#[from] WriteError),
    /// The session's driver failed a read of its holds, its stop or its resume.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The place a session's process opens failed to bring it up: the session closed or is being
    /// deleted, or its driver's wake or resume failed.
    #[error("the process of session {session_id} was not brought up")]
    ProcessNotWoken {
        /// The session.
        session_id: SessionId,
        /// Why.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
    /// The driver answered the session's wake with the session still asleep, as it does while
    /// every run in progress waits on the person, is pausing, or stops.
    #[error("the provider left session {session_id} asleep at its wake")]
    NotWoken {
        /// The session.
        session_id: SessionId,
    },
    /// The daemon stopped, or never handed the idle sleep the place a process opens, before the
    /// session's wake ended.
    #[error("the daemon stopped before the wake of session {session_id} ended")]
    WakeAbandoned {
        /// The session.
        session_id: SessionId,
    },
    /// The program's scheduler refused the check.
    #[error(transparent)]
    Schedule(#[from] ScheduleError),
}

/// What the idle sleep reads and acts through.
pub struct SessionIdleSleepDeps {
    /// The read pool the holds, the sessions' states and the kept schedules are read on.
    pub pool: Arc<DatabaseReadPool>,
    /// The writer the kept schedules are stored through.
    pub writer: Arc<DatabaseWriter>,
    /// The drivers a session's holds, stop and wake go through.
    pub providers: Arc<ProviderRegistry>,
    /// Where each session's log is damaged from, so its binding is read from the part before.
    pub read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The session-wide transition lock the stop holds.
    pub transition_lock: Arc<KeyedLock<SessionId>>,
    /// The sessions' running commands, each a hold.
    pub running_commands: Arc<RunningCommandSets>,
    /// The program's scheduler, which runs the check and each session's scheduled wake.
    pub scheduler: Arc<Scheduler>,
}

/// The daemon's one idle sleep; see the module doc. It is the sessions' [`SessionWaker`] and the
/// drivers' store of the timed fires they keep.
pub struct SessionIdleSleep {
    deps: SessionIdleSleepDeps,
    // Each session the idle sleep follows: every session woken or held in this daemon's life, and
    // every one with a stored schedule, until it is closed or deleted.
    sessions: Mutex<HashMap<SessionId, SessionSleep>>,
    // The place a sleeping session's process is brought up, handed once while the daemon wires its
    // services; it holds the idle sleep, so the idle sleep holds it weakly.
    process_waker: SetOnce<Weak<dyn SessionProcessWaker>>,
    // Every stop and resume under way, and every resume queued, which the daemon's stop waits for.
    transitions: TaskTracker,
    // The slots the resumes queued for a recurring job take, one per process coming up.
    resume_slots: Semaphore,
    // Wakes the resume waiting longest for a slot each time one is given back, and every one at
    // the daemon's stop and when a trigger joins a waking session.
    resume_slot_freed: Notify,
    check_job: Mutex<Option<ScheduledJobHandle>>,
    this: Weak<SessionIdleSleep>,
}

/// What a kept trigger is answered with: its session woke, or why it did not.
type WakeOutcome = Result<(), Arc<IdleSleepError>>;

// One session as the idle sleep follows it.
struct SessionSleep {
    phase: SleepPhase,
    // The holds the daemon's own parts took, each a `SleepHold`.
    registered_holds: usize,
    // The wake armed for the session's next timed fire while it sleeps.
    armed_wake: Option<ArmedWake>,
    // The fire a scheduled wake under way serves, so a failed wake arms the fire after it.
    served_fire: Option<Timestamp>,
    // The timed fires last read for the session, which its armed wake follows.
    kept_schedules: Vec<KeptSchedule>,
    // Whether `kept_schedules` is what is stored; a failed write leaves it for the next check.
    are_schedules_stored: bool,
    // The failed stores of the session's timed fires since the last that went through, so a
    // failure repeated at each check is logged once.
    store_failures: FailureEpisode,
    // The failed resumes for a recurring job since the last wake that went through, so a failure
    // repeated at each check is logged once.
    wake_failures: FailureEpisode,
    // Whether a resume for its recurring job waits in the queue for a slot.
    is_resume_queued: bool,
    // The wait before the next resume for its recurring job, after resumes that failed.
    resume_retry: ResumeRetry,
    // The session's live runs when the driver deferred its last resume twice, every run in
    // progress then waiting on the person: the check takes its recurring job up again only once
    // they differ. Cleared once the session is up.
    deferred_runs: Option<LiveRunStates>,
}

// A sleeping session's armed wake and the timed fire it comes two minutes before.
struct ArmedWake {
    job: ScheduledJobHandle,
    fire: Timestamp,
}

enum SleepPhase {
    // Its process is up; the idle clock runs from when its last hold was seen to end.
    Awake {
        idle_since: Option<Instant>,
    },
    // Its process is being stopped under the transition lock; each trigger waits for the exit.
    Stopping {
        kept: Vec<oneshot::Sender<WakeOutcome>>,
    },
    // Its process is stopped, or its state is unknown to this daemon, which a wake asks the driver.
    Asleep,
    // Its one resume is under way; each trigger waits for it, in arrival order.
    Waking {
        kept: Vec<oneshot::Sender<WakeOutcome>>,
    },
}

// How a stop under the lock ended.
enum StopOutcome {
    Asleep,
    Held,
    NeverSleeps,
}

/// A hold a part of the daemon keeps on a session's process, including a recording or call: while it lives the
/// session never sleeps, and its drop starts the session's idle clock.
pub struct SleepHold {
    idle_sleep: Weak<SessionIdleSleep>,
    session_id: SessionId,
}

impl SessionIdleSleep {
    /// The idle sleep over `deps`; [`SessionIdleSleep::start`] restores the kept schedules and
    /// starts the check.
    pub fn new(deps: SessionIdleSleepDeps) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            deps,
            sessions: Mutex::new(HashMap::new()),
            process_waker: SetOnce::new(),
            transitions: TaskTracker::new(),
            resume_slots: Semaphore::new(RESUME_SLOTS),
            resume_slot_freed: Notify::new(),
            check_job: Mutex::new(None),
            this: this.clone(),
        })
    }

    /// Hands the idle sleep the place a sleeping session's process is brought up, once, while the
    /// daemon wires its services and before the idle sleep starts. Fails with the handle when one
    /// was handed already.
    pub fn set_process_waker(
        &self,
        waker: Weak<dyn SessionProcessWaker>,
    ) -> Result<(), SetOnceError<Weak<dyn SessionProcessWaker>>> {
        self.process_waker.set(waker)
    }

    /// Takes up each open session the stored schedules name, counted asleep unless already
    /// followed awake: its recurring jobs past their expiry are dropped and its rows rewritten
    /// without them, as they are without a row that did not read, its resume is queued, never
    /// awaited, while it keeps a live one, and the wake of its next one-shot job is armed; the rows
    /// of a session closed or deleted go. Then schedules the check every five minutes. Fails when
    /// SQLite refuses the stored schedules' read or the scheduler refuses the check.
    pub async fn start(&self) -> Result<(), IdleSleepError> {
        let stored = self
            .deps
            .pool
            .read(ReadLength::Short, |reader| -> Result<_, IdleSleepError> {
                Ok(read_stored_schedules(reader)?)
            })
            .await?;
        self.delete_closed_sessions_schedules().await;
        let now = Timestamp::now();
        let mut unstored: Vec<(SessionId, Vec<KeptSchedule>)> = Vec::new();
        {
            let mut sessions = lock(&self.sessions);
            // An awake session keeps the fires its driver reports, which a store may have written
            // since; any other takes its rows.
            let awake: HashSet<SessionId> = sessions
                .iter()
                .filter(|(_, entry)| matches!(entry.phase, SleepPhase::Awake { .. }))
                .map(|(session_id, _)| *session_id)
                .collect();
            for (session_id, schedule) in stored.schedules {
                if awake.contains(&session_id) {
                    continue;
                }
                sessions
                    .entry(session_id)
                    .or_insert_with(SessionSleep::unknown)
                    .kept_schedules
                    .push(schedule);
            }
            // Its rows are written again, a sleeping session's from what did read and an awake
            // one's at its next store, so the row that did not goes and no resume reads it again.
            for session_id in stored.damaged_sessions {
                sessions
                    .entry(session_id)
                    .or_insert_with(SessionSleep::unknown)
                    .are_schedules_stored = false;
            }
            for (session_id, entry) in &mut *sessions {
                if !matches!(entry.phase, SleepPhase::Asleep) {
                    continue;
                }
                if let Some(schedules) = self.take_up_recurring_jobs(*session_id, entry, now) {
                    unstored.push((*session_id, schedules));
                }
                // A queued resume cancels this wake as it begins.
                self.arm_wake(*session_id, entry);
            }
        }
        for (session_id, schedules) in unstored {
            self.keep_schedules(session_id, &schedules).await;
        }
        let job = self.schedule_check()?;
        *lock(&self.check_job) = Some(job);
        Ok(())
    }

    /// Stops checking and waking on schedule and waits for every stop and resume under way: a stop
    /// in progress ends with its process's exit, a resume once its process is up or failed. The
    /// timed fires the drivers keep from then on are stored by [`Self::store_awake_schedules`].
    pub async fn stop(&self) {
        if let Some(job) = lock(&self.check_job).take() {
            job.cancel();
        }
        // A resume still queued is dropped, never begun.
        self.resume_slots.close();
        self.resume_slot_freed.notify_waiters();
        for entry in lock(&self.sessions).values_mut() {
            if let Some(armed) = entry.armed_wake.take() {
                armed.job.cancel();
            }
        }
        self.transitions.close();
        self.transitions.wait().await;
    }

    /// Holds `session_id`'s process up until the returned hold drops, waking the session first
    /// when it sleeps. Fails as the wake fails, holding nothing.
    pub async fn hold(&self, session_id: SessionId) -> Result<SleepHold, Arc<IdleSleepError>> {
        lock(&self.sessions)
            .entry(session_id)
            .or_insert_with(SessionSleep::unknown)
            .registered_holds += 1;
        let hold = SleepHold {
            idle_sleep: self.this.clone(),
            session_id,
        };
        self.wake(session_id).await?;
        Ok(hold)
    }

    // The idle sleep's own allocation, which outlives every call made on it.
    fn shared(&self) -> Arc<Self> {
        self.this
            .upgrade()
            .expect("the idle sleep lives in its allocation while a call runs on it")
    }

    // Answers once `session_id` is up: at once while awake, else behind the stop under way or the
    // one resume, which an asleep or unknown session starts.
    async fn wake(&self, session_id: SessionId) -> WakeOutcome {
        let woken = {
            let mut sessions = lock(&self.sessions);
            let entry = sessions
                .entry(session_id)
                .or_insert_with(SessionSleep::unknown);
            let (trigger, woken) = oneshot::channel();
            match &mut entry.phase {
                SleepPhase::Awake { idle_since } => {
                    *idle_since = None;
                    return Ok(());
                }
                SleepPhase::Stopping { kept } => kept.push(trigger),
                SleepPhase::Waking { kept } => {
                    kept.push(trigger);
                    // A queued resume of it waiting for a slot now goes on without one.
                    self.resume_slot_freed.notify_waiters();
                }
                SleepPhase::Asleep => self.begin_resume(session_id, entry, vec![trigger]),
            }
            woken
        };
        woken
            .await
            .unwrap_or_else(|_| Err(Arc::new(IdleSleepError::WakeAbandoned { session_id })))
    }

    // Wakes a sleeping `session_id` for its timed fire; one awake or waking is left as it is.
    fn wake_on_schedule(&self, session_id: SessionId) {
        let mut sessions = lock(&self.sessions);
        if let Some(entry) = sessions.get_mut(&session_id)
            && matches!(entry.phase, SleepPhase::Asleep)
        {
            entry.served_fire = entry.armed_wake.as_ref().map(|armed| armed.fire);
            self.begin_resume(session_id, entry, Vec::new());
        }
    }

    // Takes up sleeping `session_id`'s recurring jobs at `now`: drops each past its expiry, which a
    // resume does not restore, and queues its resume while a live one is left, since a sleeping
    // session's job makes no run, unless the driver deferred its last resume twice or the wait
    // after a failed one still runs. Answers its kept schedules where they are to be stored again.
    fn take_up_recurring_jobs(
        &self,
        session_id: SessionId,
        entry: &mut SessionSleep,
        now: Timestamp,
    ) -> Option<Vec<KeptSchedule>> {
        if drop_expired_jobs(&mut entry.kept_schedules, now) {
            entry.are_schedules_stored = false;
        }
        if holds_recurring_job(&entry.kept_schedules) && entry.deferred_runs.is_none() {
            self.queue_resume(session_id, entry);
        }
        (!entry.are_schedules_stored).then(|| entry.kept_schedules.clone())
    }

    // Moves sleeping `session_id` to waking with the `kept` triggers waiting on it and starts its
    // one resume.
    fn begin_resume(
        &self,
        session_id: SessionId,
        entry: &mut SessionSleep,
        kept: Vec<oneshot::Sender<WakeOutcome>>,
    ) {
        entry.enter_waking(kept);
        let idle_sleep = self.shared();
        self.transitions
            .spawn(async move { idle_sleep.resume(session_id, None).await });
    }

    // Resumes `session_id` through its driver and answers each kept trigger in arrival order: up,
    // the session awake, or the failure, the session left asleep with its next wake armed. A
    // failure no trigger waits on is logged, once per run of failures where a later check tries
    // again; a resume the driver deferred twice is neither logged nor tried again by the check.
    // A queued resume's wake takes `queued_turn` first: one whose turn found it no longer due
    // changes nothing, and one whose wake failed before its turn waits as after a failed resume,
    // unless the daemon's stop ended it.
    async fn resume(&self, session_id: SessionId, queued_turn: Option<&QueuedResumeTurn<'_>>) {
        let start_turn = queued_turn.map(|turn| turn as &dyn SessionStartTurn);
        let mut outcome = self.wake_process(session_id, start_turn).await;
        if let Some(turn) = queued_turn
            && !turn.has_begun()
        {
            let failure = match outcome {
                Ok(()) | Err(IdleSleepError::NotWoken { .. }) => None,
                // The daemon's stop drops every queued resume unlogged.
                Err(failure) => (!DaemonStopRefusal::is_among_causes(&failure)
                    && !self.resume_slots.is_closed())
                .then_some(failure),
            };
            turn.settle_untaken(failure);
            return;
        }
        if matches!(outcome, Err(IdleSleepError::NotWoken { .. })) {
            // The deferral settled each pausing or stopping run its answer named gone before it
            // answered, so a second deferral leaves only runs held on the person, whose answer
            // wakes the session; a third try would find the same.
            outcome = self.wake_process(session_id, start_turn).await;
        }
        let outcome = outcome.map_err(Arc::new);
        let is_deferred = matches!(
            &outcome,
            Err(failure) if matches!(**failure, IdleSleepError::NotWoken { .. })
        );
        // The daemon's stop is no failure of the resume: neither logged nor waited out.
        let is_stopped = matches!(
            &outcome,
            Err(failure) if DaemonStopRefusal::is_among_causes(&**failure)
        );
        // Kept only for a session whose recurring job the check takes up; a read that fails keeps
        // no deferral, so the next check tries the resume again.
        let holds_job = lock(&self.sessions)
            .get(&session_id)
            .is_some_and(|entry| holds_recurring_job(&entry.kept_schedules));
        let deferred_runs = if is_deferred && holds_job {
            read_live_runs(&self.deps.pool, session_id)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        session_id = %session_id,
                        error = error as &(dyn Error + 'static),
                        "a deferred session's runs were not read; the next check tries its resume"
                    );
                })
                .ok()
        } else {
            None
        };
        let (kept, logged_failure) = {
            let mut sessions = lock(&self.sessions);
            let Some(entry) = sessions.get_mut(&session_id) else {
                return;
            };
            let next = match outcome {
                Ok(()) => SleepPhase::Awake { idle_since: None },
                Err(_) => SleepPhase::Asleep,
            };
            // Only this resume moves its session out of waking.
            let kept = match std::mem::replace(&mut entry.phase, next) {
                SleepPhase::Waking { kept } => kept,
                SleepPhase::Awake { .. } | SleepPhase::Stopping { .. } | SleepPhase::Asleep => {
                    Vec::new()
                }
            };
            entry.deferred_runs = deferred_runs;
            let is_retried = holds_recurring_job(&entry.kept_schedules);
            let logged_failure = match &outcome {
                Err(failure) if kept.is_empty() && !is_deferred && !is_stopped => (!is_retried
                    || entry.wake_failures.is_first_failure())
                .then(|| (Arc::clone(failure), is_retried)),
                Ok(()) | Err(_) => None,
            };
            if outcome.is_err() {
                if is_retried && !is_deferred && !is_stopped {
                    entry.resume_retry.note_failure();
                }
                // No wake is armed again past the daemon's stop, which cancelled them all.
                if !is_stopped {
                    self.arm_wake(session_id, entry);
                }
            } else {
                entry.served_fire = None;
                entry.wake_failures.mark_succeeded();
                entry.resume_retry = ResumeRetry::default();
            }
            (kept, logged_failure)
        };
        if let Some((failure, is_retried)) = logged_failure {
            log_resume_failure(session_id, &failure, is_retried);
        }
        answer_triggers(kept, &outcome);
    }

    // Brings the session's process up through the place a process opens, never straight through
    // its driver, so a conversation is resumed once.
    async fn wake_process(
        &self,
        session_id: SessionId,
        start_turn: Option<&dyn SessionStartTurn>,
    ) -> Result<(), IdleSleepError> {
        let waker = self
            .process_waker
            .get()
            .and_then(Weak::upgrade)
            .ok_or(IdleSleepError::WakeAbandoned { session_id })?;
        let state = waker
            .wake_process(session_id, start_turn)
            .await
            .map_err(|cause| IdleSleepError::ProcessNotWoken { session_id, cause })?;
        match state {
            SessionSleepState::Awake => Ok(()),
            SessionSleepState::Asleep => Err(IdleSleepError::NotWoken { session_id }),
        }
    }

    // Stops `session_id`'s process under its transition lock once every hold, read again there,
    // still finds none; a trigger that came while it stopped wakes it after the exit.
    async fn stop_session(&self, session_id: SessionId) {
        let held = self.deps.transition_lock.acquire(session_id).await;
        if !self.begin_stopping(session_id) {
            return;
        }
        let stopped = self.stop_unless_held(session_id).await;
        let (still_awake, is_wake_due) = {
            let mut sessions = lock(&self.sessions);
            let Some(entry) = sessions.get_mut(&session_id) else {
                return;
            };
            let next = match &stopped {
                Ok(StopOutcome::Asleep) => SleepPhase::Asleep,
                Ok(StopOutcome::Held) => SleepPhase::Awake { idle_since: None },
                // Tried again once the session is idle for the limit once more.
                Ok(StopOutcome::NeverSleeps) | Err(_) => SleepPhase::Awake {
                    idle_since: Some(Instant::now()),
                },
            };
            // Only this stop moves its session out of stopping.
            let kept = match std::mem::replace(&mut entry.phase, next) {
                SleepPhase::Stopping { kept } => kept,
                SleepPhase::Awake { .. } | SleepPhase::Asleep | SleepPhase::Waking { .. } => {
                    Vec::new()
                }
            };
            match (&stopped, kept.is_empty() && entry.registered_holds == 0) {
                (Ok(StopOutcome::Asleep), true) => {
                    self.arm_wake(session_id, entry);
                    (Vec::new(), false)
                }
                (Ok(StopOutcome::Asleep), false) => {
                    entry.phase = SleepPhase::Waking { kept };
                    (Vec::new(), true)
                }
                (Ok(StopOutcome::Held | StopOutcome::NeverSleeps) | Err(_), _) => (kept, false),
            }
        };
        if let Err(error) = &stopped {
            tracing::warn!(
                session_id = %session_id,
                error = error as &(dyn Error + 'static),
                "an idle session's stop failed; it stays awake"
            );
        }
        // Each trigger kept while the stop decided against it finds its session up.
        answer_triggers(still_awake, &Ok(()));
        // The resume takes no transition lock, so it is let go first.
        drop(held);
        if is_wake_due {
            self.resume(session_id, None).await;
        }
    }

    // Moves `session_id` to stopping while it is still awake, unheld and idle past the limit.
    fn begin_stopping(&self, session_id: SessionId) -> bool {
        let mut sessions = lock(&self.sessions);
        let Some(entry) = sessions.get_mut(&session_id) else {
            return false;
        };
        let is_due = entry.registered_holds == 0
            && matches!(
                entry.phase,
                SleepPhase::Awake { idle_since: Some(since) }
                    if Instant::now().duration_since(since) >= IDLE_LIMIT
            );
        if is_due {
            entry.phase = SleepPhase::Stopping { kept: Vec::new() };
        }
        is_due
    }

    // Reads every hold again and, with none and no trigger come since, stops the process.
    async fn stop_unless_held(&self, session_id: SessionId) -> Result<StopOutcome, IdleSleepError> {
        let driver = self.session_driver(session_id).await?;
        let holds = self.read_holds(driver.as_ref(), session_id).await?;
        // Stored before the stop, so the daemon's next start finds what wakes the session; a
        // session whose fires were not stored stays awake, so the next check stores them again.
        let are_schedules_stored = self.keep_schedules(session_id, &holds.schedules).await;
        if !are_schedules_stored || holds.is_held || self.is_triggered_while_stopping(session_id) {
            return Ok(StopOutcome::Held);
        }
        Ok(match driver.sleep_session(session_id).await? {
            SessionSleepState::Asleep => StopOutcome::Asleep,
            SessionSleepState::Awake => StopOutcome::NeverSleeps,
        })
    }

    fn is_awake_and_unheld(&self, session_id: SessionId) -> bool {
        lock(&self.sessions).get(&session_id).is_some_and(|entry| {
            entry.registered_holds == 0 && matches!(entry.phase, SleepPhase::Awake { .. })
        })
    }

    fn is_triggered_while_stopping(&self, session_id: SessionId) -> bool {
        lock(&self.sessions).get(&session_id).is_some_and(|entry| {
            entry.registered_holds > 0
                || matches!(&entry.phase, SleepPhase::Stopping { kept } if !kept.is_empty())
        })
    }

    async fn read_holds(
        &self,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
    ) -> Result<SessionHolds, IdleSleepError> {
        let sources = HoldSources {
            pool: &self.deps.pool,
            running_commands: &self.deps.running_commands,
            driver,
        };
        read_session_holds(&sources, session_id, Timestamp::now()).await
    }

    // Stops following a closed or deleted session: its scheduled wake and stored schedules go. A
    // stop or resume under way finishes first; the next check forgets it then.
    async fn forget(&self, session_id: SessionId) -> Result<(), IdleSleepError> {
        {
            let mut sessions = lock(&self.sessions);
            let is_settled = sessions.get(&session_id).is_some_and(|entry| {
                matches!(entry.phase, SleepPhase::Awake { .. } | SleepPhase::Asleep)
            });
            if !is_settled {
                return Ok(());
            }
            if let Some(armed) = sessions
                .remove(&session_id)
                .and_then(|entry| entry.armed_wake)
            {
                armed.job.cancel();
            }
        }
        self.deps
            .writer
            .write(vec![delete_schedules_statement(session_id)])
            .await?;
        Ok(())
    }

    // Arms the wake of sleeping `session_id` for its next timed fire, in place of any armed one;
    // after a scheduled wake that failed, the next fire past the one it served. A wake the
    // scheduler refuses is written to the log; the session then wakes for a message only.
    fn arm_wake(&self, session_id: SessionId, entry: &mut SessionSleep) {
        if let Some(armed) = entry.armed_wake.take() {
            armed.job.cancel();
        }
        let now = Timestamp::now();
        let from = entry
            .served_fire
            .take()
            .map_or(now, |served| served.max(now));
        let Some(wake_at) = next_wake_at(&entry.kept_schedules, from) else {
            return;
        };
        let waking = self.this.clone();
        let scheduled = self.deps.scheduler.schedule_at(
            SCHEDULED_WAKE_JOB,
            JobCondition::Always,
            SystemTime::from(wake_at),
            move |_| {
                if let Some(idle_sleep) = waking.upgrade() {
                    idle_sleep.wake_on_schedule(session_id);
                }
                async { Ok(()) }.boxed()
            },
        );
        match scheduled {
            Ok(job) => {
                entry.armed_wake = Some(ArmedWake {
                    job,
                    fire: wake_at + FIRE_MARGIN,
                });
            }
            Err(error) => tracing::warn!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "a sleeping session's scheduled wake could not be armed"
            ),
        }
    }

    async fn session_driver(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<dyn ProviderDriver>, IdleSleepError> {
        let (_, _, driver) = read_session_driver::<IdleSleepError>(
            &self.deps.pool,
            &self.deps.providers,
            self.deps.read_damaged_from_sequence.as_ref(),
            session_id,
        )
        .await?;
        Ok(driver)
    }

    /// Waits for every stop and resume under way, so a test reads where they left each session.
    #[cfg(test)]
    pub(crate) async fn settle_transitions(&self) {
        self.transitions.close();
        self.transitions.wait().await;
        self.transitions.reopen();
    }
}

impl SessionSleep {
    // A session whose state this daemon does not know: a wake asks its driver.
    fn unknown() -> Self {
        Self {
            phase: SleepPhase::Asleep,
            registered_holds: 0,
            armed_wake: None,
            served_fire: None,
            kept_schedules: Vec::new(),
            are_schedules_stored: true,
            store_failures: FailureEpisode::default(),
            wake_failures: FailureEpisode::default(),
            is_resume_queued: false,
            resume_retry: ResumeRetry::default(),
            deferred_runs: None,
        }
    }

    // Moves the sleeping session to waking with the `kept` triggers waiting on its one resume,
    // which the caller runs, and cancels its armed wake.
    fn enter_waking(&mut self, kept: Vec<oneshot::Sender<WakeOutcome>>) {
        self.phase = SleepPhase::Waking { kept };
        if let Some(armed) = self.armed_wake.take() {
            armed.job.cancel();
        }
    }
}

impl Drop for SleepHold {
    fn drop(&mut self) {
        let Some(idle_sleep) = self.idle_sleep.upgrade() else {
            return;
        };
        let mut sessions = lock(&idle_sleep.sessions);
        if let Some(entry) = sessions.get_mut(&self.session_id) {
            entry.registered_holds = entry.registered_holds.saturating_sub(1);
            if entry.registered_holds == 0
                && let SleepPhase::Awake { idle_since } = &mut entry.phase
            {
                *idle_since = Some(Instant::now());
            }
        }
    }
}

impl SessionProcessFollower for SessionIdleSleep {
    fn follow_awake(&self, session_id: SessionId) {
        let mut sessions = lock(&self.sessions);
        let entry = sessions
            .entry(session_id)
            .or_insert_with(SessionSleep::unknown);
        // A stop or resume under way settles the session itself.
        if matches!(entry.phase, SleepPhase::Asleep) {
            if let Some(armed) = entry.armed_wake.take() {
                armed.job.cancel();
            }
            entry.phase = SleepPhase::Awake { idle_since: None };
            entry.deferred_runs = None;
            entry.resume_retry = ResumeRetry::default();
        }
    }

    fn forget_closed(&self, session_id: SessionId) {
        let idle_sleep = self.shared();
        self.transitions.spawn(async move {
            if let Err(error) = idle_sleep.forget(session_id).await {
                tracing::warn!(
                    session_id = %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a closed session's timed fires were not removed; the next check tries again"
                );
            }
        });
    }
}

impl SessionWaker for SessionIdleSleep {
    fn wake_for_message(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.wake(session_id)
                .await
                .map_err(|failure| Box::new(failure) as Box<dyn Error + Send + Sync>)
        }
        .boxed()
    }
}

// Logs `session_id`'s failed resume: one a later check tries again where `is_retried`, else a
// scheduled wake's.
fn log_resume_failure(session_id: SessionId, failure: &IdleSleepError, is_retried: bool) {
    if is_retried {
        tracing::warn!(
            session_id = %session_id,
            error = failure as &(dyn Error + 'static),
            "a sleeping session that keeps a recurring job was not resumed; it stays asleep and a \
             later check tries again, each wait twice the one before up to an hour"
        );
    } else {
        tracing::warn!(
            session_id = %session_id,
            error = failure as &(dyn Error + 'static),
            "a sleeping session's scheduled wake failed; it stays asleep"
        );
    }
}

// Answers each kept trigger with `outcome`, in arrival order.
fn answer_triggers(kept: Vec<oneshot::Sender<WakeOutcome>>, outcome: &WakeOutcome) {
    for trigger in kept {
        // A trigger whose caller stopped waiting no longer listens.
        trigger.send(outcome.clone()).unwrap_or_default();
    }
}

#[cfg(test)]
mod tests;
