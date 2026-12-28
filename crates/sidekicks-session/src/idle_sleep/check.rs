//! The idle sleep's check, a job on the program's scheduler every five minutes: each followed
//! session closed or deleted since is forgotten, each sleeping one that keeps a live recurring job
//! has its resume queued again unless its driver deferred it twice and its live runs have not
//! changed since, or the wait after its last failed resume still runs, and each awake one idle
//! past the limit with nothing holding it has its stop begun. Its reads are metered against its
//! processor budget.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::cloud::terminal::{OpenConversation, handoff_refused};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::idle_sleep::SessionSleepState;
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::budget::{BudgetTerm, JobBudget, JobWorkload, metered_job};
use sidekicks_std::scheduler::{JobCadence, JobCondition, ScheduleError, ScheduledJobHandle};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state;
use tokio::time::Instant;

use crate::idle_sleep::holds::read_live_runs;
use crate::idle_sleep::{
    IDLE_LIMIT, IdleSleepError, SessionIdleSleep, SessionSleep, SleepPhase, StopOutcome,
    answer_triggers,
};

/// How often the one check looks at every awake session.
const CHECK_INTERVAL: Duration = Duration::from_mins(5);

/// The check's name in the program's log.
const CHECK_JOB: &str = "idle sleep check";

/// The units the check's processor budget counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckWorkUnit {
    /// Runs, one each, for the fixed work every check does.
    Runs,
    /// Sessions the check looked at.
    Sessions,
}

/// The check's processor budget on its own threads: 1 ms for the work every check does and
/// 100 µs per session it looks at, its state, driver and hold reads and its schedule write; a
/// check of 20 sessions measured 1.4 to 1.8 ms under the meter in a test build.
const CHECK_BUDGET: JobBudget<CheckWorkUnit> = JobBudget::new(&[
    BudgetTerm {
        figure: Duration::from_millis(1),
        per: 1,
        unit: CheckWorkUnit::Runs,
    },
    BudgetTerm {
        figure: Duration::from_micros(100),
        per: 1,
        unit: CheckWorkUnit::Sessions,
    },
]);

enum StopReason<'a> {
    Idle,
    External(RuntimeBindingId),
    Terminal(&'a RuntimeBinding),
    Scratch(BoxFuture<'a, Result<(), DriverError>>),
}

impl SessionIdleSleep {
    /// Schedules the check every five minutes, metered against its budget. Fails when the
    /// scheduler refuses it.
    pub(super) fn schedule_check(&self) -> Result<ScheduledJobHandle, ScheduleError> {
        let checking = self.this.clone();
        self.deps.scheduler.schedule_job(
            CHECK_JOB,
            JobCondition::Always,
            JobCadence::Repeating {
                first_delay: CHECK_INTERVAL,
                interval: CHECK_INTERVAL,
            },
            metered_job(
                CHECK_BUDGET,
                Box::new(move |_stop| {
                    let checking = checking.clone();
                    async move {
                        let Some(idle_sleep) = checking.upgrade() else {
                            return Ok(None);
                        };
                        let sessions = idle_sleep.check().await;
                        let mut workload = JobWorkload::of(CheckWorkUnit::Runs, 1);
                        workload.add(
                            CheckWorkUnit::Sessions,
                            u64::try_from(sessions).unwrap_or(u64::MAX),
                        );
                        Ok(Some(workload))
                    }
                    .boxed()
                }),
            ),
        )
    }

    /// The check: every followed session closed or deleted since is forgotten, each sleeping one
    /// that keeps a live recurring job has its resume queued, its expired jobs dropped first,
    /// unless its driver deferred its last resume twice and its live runs have not changed since,
    /// or the wait after its last failed resume still runs, and each
    /// awake one idle past the limit with nothing holding it is stopped under its lock. A session
    /// whose check fails is written to the log and checked again next time. Answers how many
    /// sessions it looked at.
    pub(crate) async fn check(&self) -> usize {
        let now = Instant::now();
        let wall_now = Timestamp::now();
        let followed: Vec<SessionId> = lock(&self.sessions).keys().copied().collect();
        let looked_at = followed.len();
        for session_id in followed {
            if let Err(error) = self.check_session(session_id, now, wall_now).await {
                tracing::warn!(
                    session_id = %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the idle sleep could not check a session; its next check tries again"
                );
            }
        }
        looked_at
    }

    async fn check_session(
        &self,
        session_id: SessionId,
        now: Instant,
        wall_now: Timestamp,
    ) -> Result<(), IdleSleepError> {
        let state = self
            .deps
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, IdleSleepError> {
                    Ok(read_session_state(reader, &session_id)?)
                },
            )
            .await?;
        match state {
            None | Some(SessionState::Closed | SessionState::PurgeRequested) => {
                return self.forget(session_id).await;
            }
            Some(SessionState::Provisioning | SessionState::Active | SessionState::Archived) => {}
        }
        self.release_changed_deferral(session_id).await?;
        // A resume that failed is tried again here, as long as the session keeps a live job, no
        // deferral of its driver stands and the wait after the failure has passed.
        let unstored = {
            let mut sessions = lock(&self.sessions);
            match sessions.get_mut(&session_id) {
                Some(entry) if matches!(entry.phase, SleepPhase::Asleep) => {
                    self.take_up_recurring_jobs(session_id, entry, wall_now)
                }
                Some(_) | None => None,
            }
        };
        if let Some(schedules) = unstored {
            self.keep_schedules(session_id, &schedules).await;
        }
        if !self.is_awake_and_unheld(session_id) {
            return Ok(());
        }
        let (driver, leg) = self.session_driver(session_id).await?;
        let holds = self.read_holds(driver.as_ref(), session_id).await?;
        self.keep_schedules(session_id, &holds.schedules).await;
        if !(holds.prevents_release && holds.is_held)
            && let Some(leg) = leg
            && matches!(
                driver
                    .conversation_writer(session_id, &leg, WriterRead::Current)
                    .await,
                ConversationWriter::External | ConversationWriter::Reconciling
            )
        {
            if !holds.prevents_release {
                self.release_external(session_id, leg.id);
            }
            return Ok(());
        }
        let is_due = {
            let mut sessions = lock(&self.sessions);
            match sessions.get_mut(&session_id) {
                Some(SessionSleep {
                    phase: SleepPhase::Awake { idle_since },
                    registered_holds: 0,
                    ..
                }) => {
                    if holds.is_held {
                        *idle_since = None;
                        false
                    } else {
                        let since = *idle_since.get_or_insert(now);
                        now.duration_since(since) >= IDLE_LIMIT
                    }
                }
                Some(_) | None => false,
            }
        };
        if is_due {
            let idle_sleep = self.shared();
            self.transitions
                .spawn(async move { idle_sleep.stop_session(session_id, StopReason::Idle).await });
        }
        Ok(())
    }

    /// On observing another writer, release an idle process without waiting
    /// for the next scheduled check. The transition inspects the same binding,
    /// its external owner and all active work before closing the process.
    pub fn release_external(&self, session_id: SessionId, binding: RuntimeBindingId) {
        if !self.is_awake_and_unheld(session_id) {
            return;
        }
        let idle_sleep = self.shared();
        self.transitions.spawn(async move {
            idle_sleep
                .stop_session(session_id, StopReason::External(binding))
                .await;
        });
    }

    // Stops `session_id`'s process under its transition lock once every hold, read again there,
    // still finds none; a trigger that came while it stopped wakes it after the exit.
    async fn stop_session(&self, session_id: SessionId, reason: StopReason<'_>) {
        let held = self.deps.transition_lock.acquire(session_id).await;
        if self.begin_stopping(session_id, &reason).is_none() {
            return;
        }
        let external = matches!(reason, StopReason::External(_));
        let stopped = self.stop_unless_held(session_id, reason).await;
        let released = external && matches!(stopped, Ok(StopOutcome::Asleep));
        let is_wake_due = self.settle_stop(session_id, stopped);
        drop(held);
        if released {
            self.deps.writer_changes.add(session_id);
        }
        if is_wake_due {
            self.resume(session_id, None).await;
        }
    }

    /// Release an idle lead before taking a native snapshot under the session transition.
    /// A live command, unresolved request, writer change or unsafe stop prevents capture.
    pub async fn release_for_transfer(
        &self,
        hold: &KeyHold<'_, SessionId>,
    ) -> Result<bool, IdleSleepError> {
        let session = *hold.key();
        let (driver, binding) = self.session_driver(session).await?;
        let Some(binding) = binding else {
            return Ok(driver.session_process_state(&session) == SessionProcessState::Down);
        };
        let reason = StopReason::Terminal(&binding);
        let Some(was_asleep) = self.begin_stopping(session, &reason) else {
            return Ok(false);
        };
        let stopped = self.stop_unless_held(session, reason).await;
        let released = matches!(stopped, Ok(StopOutcome::Asleep))
            && !self.is_triggered_while_stopping(session);
        self.settle_handoff(
            session,
            if was_asleep {
                Ok(StopOutcome::Asleep)
            } else {
                stopped
            },
        );
        Ok(released)
    }

    /// Release only the exact lead the person saw, then reserve its conversation
    /// through PTY exit. The caller retains the account and transition through startup.
    /// A queued wake must run through normal admission after this transfer.
    /// Fails when the binding changed, the provider is busy, or the handoff cannot be verified.
    pub async fn continue_in_terminal(
        &self,
        hold: &KeyHold<'_, SessionId>,
        binding: RuntimeBinding,
        folder: PathBuf,
        posture: ExecutionPosture,
        mode: SessionMode,
        open: OpenConversation,
    ) -> Result<(), HandlerError> {
        let session_id = *hold.key();
        let (driver, current) = self
            .session_driver(session_id)
            .await
            .map_err(|_| handoff_refused())?;
        if current.as_ref() != Some(&binding) {
            return Err(handoff_refused());
        }
        let terminal = driver
            .terminal_handoff()
            .ok_or_else(handoff_refused)?
            .prepare(session_id, &binding, folder, posture, mode)
            .await?;
        let reason = StopReason::Terminal(&binding);
        let was_asleep = self
            .begin_stopping(session_id, &reason)
            .ok_or_else(handoff_refused)?;
        let stopped = self.stop_unless_held(session_id, reason).await;
        let answer = if matches!(stopped, Ok(StopOutcome::Asleep)) {
            async {
                let (_, current) = self
                    .session_driver(session_id)
                    .await
                    .map_err(|_| handoff_refused())?;
                if current.as_ref() != Some(&binding)
                    || self
                        .read_holds(driver.as_ref(), session_id)
                        .await
                        .map_err(|_| handoff_refused())?
                        .is_held
                    || driver
                        .conversation_writer(session_id, &binding, WriterRead::Current)
                        .await
                        != ConversationWriter::Available
                    || (self.deps.read_damaged_from_sequence)(&session_id).is_some()
                    || self.is_triggered_while_stopping(session_id)
                {
                    return Err(handoff_refused());
                }
                let writer = terminal
                    .processes
                    .reserve_terminal(
                        terminal.reference,
                        session_id,
                        Arc::clone(&self.deps.writer_changes),
                    )
                    .ok_or_else(handoff_refused)?;
                open(terminal.program, writer).await
            }
            .await
        } else {
            Err(handoff_refused())
        };
        let outcome = if was_asleep {
            Ok(StopOutcome::Asleep)
        } else {
            stopped
        };
        self.settle_handoff(session_id, outcome);
        answer
    }

    // A changed definition cannot inherit process settings from a sleeping provider.
    // Keep the conversation at rest until normal admission opens it with its new snapshot.
    pub(super) async fn stop_scratch(
        &self,
        session_id: SessionId,
        close: BoxFuture<'_, Result<(), DriverError>>,
    ) -> bool {
        let reason = StopReason::Scratch(close);
        let Some(was_asleep) = self.begin_stopping(session_id, &reason) else {
            return false;
        };
        let stopped = self.stop_unless_held(session_id, reason).await;
        let released = matches!(stopped, Ok(StopOutcome::Asleep));
        self.settle_handoff(
            session_id,
            if was_asleep && !released {
                Ok(StopOutcome::Asleep)
            } else {
                stopped
            },
        );
        released
    }

    fn settle_handoff(&self, session_id: SessionId, outcome: Result<StopOutcome, IdleSleepError>) {
        if self.settle_stop(session_id, outcome) {
            let idle = self.shared();
            self.transitions.spawn(async move {
                idle.resume(session_id, None).await;
            });
        }
    }

    fn settle_stop(
        &self,
        session_id: SessionId,
        stopped: Result<StopOutcome, IdleSleepError>,
    ) -> bool {
        let (still_awake, is_wake_due) = {
            let mut sessions = lock(&self.sessions);
            let Some(entry) = sessions.get_mut(&session_id) else {
                return false;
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
        is_wake_due
    }

    // An explicit handoff may start from sleep, including on the first request after restart.
    // Return the previous phase so that a refused handoff never wakes an idle process.
    fn begin_stopping(&self, session_id: SessionId, reason: &StopReason<'_>) -> Option<bool> {
        let mut sessions = lock(&self.sessions);
        let entry = if matches!(reason, StopReason::Terminal(_) | StopReason::Scratch(_)) {
            sessions
                .entry(session_id)
                .or_insert_with(SessionSleep::unknown)
        } else {
            sessions.get_mut(&session_id)?
        };
        let was_asleep = matches!(entry.phase, SleepPhase::Asleep);
        let is_due = entry.registered_holds == 0
            && match (&entry.phase, reason) {
                (SleepPhase::Awake { .. }, StopReason::External(_))
                | (
                    SleepPhase::Awake { .. } | SleepPhase::Asleep,
                    StopReason::Terminal(_) | StopReason::Scratch(_),
                ) => true,
                (
                    SleepPhase::Awake {
                        idle_since: Some(since),
                    },
                    StopReason::Idle,
                ) => Instant::now().duration_since(*since) >= IDLE_LIMIT,
                _ => false,
            };
        if is_due {
            entry.phase = SleepPhase::Stopping { kept: Vec::new() };
        }
        is_due.then_some(was_asleep)
    }

    // Reads every hold again and, with none and no trigger come since, stops the process.
    async fn stop_unless_held(
        &self,
        session_id: SessionId,
        reason: StopReason<'_>,
    ) -> Result<StopOutcome, IdleSleepError> {
        let (driver, leg) = self.session_driver(session_id).await?;
        let expected = match &reason {
            StopReason::Idle | StopReason::Scratch(_) => None,
            StopReason::External(id) => Some((
                leg.filter(|leg| &leg.id == id),
                ConversationWriter::External,
            )),
            StopReason::Terminal(binding) => Some((
                leg.filter(|leg| leg == *binding),
                ConversationWriter::Available,
            )),
        };
        if let Some((leg, writer)) = expected {
            let Some(leg) = leg else {
                return Ok(StopOutcome::Held);
            };
            let current = driver
                .conversation_writer(session_id, &leg, WriterRead::Current)
                .await;
            // A terminal that exited while the desktop was busy can still have
            // invalidated this process. A replacement cannot inherit that fact.
            if current != writer
                && !(writer == ConversationWriter::External
                    && current == ConversationWriter::Reconciling)
            {
                return Ok(StopOutcome::Held);
            }
        }
        let holds = self.read_holds(driver.as_ref(), session_id).await?;
        // Stored before the stop, so the daemon's next start finds what wakes the session; a
        // session whose fires were not stored stays awake, so the next check stores them again.
        // A resting scratch chat can still have a scheduled wake in storage. A cold
        // provider has no schedule reading with which to replace it.
        let are_schedules_stored = (matches!(reason, StopReason::Scratch(_))
            && driver.session_process_state(&session_id) == SessionProcessState::Down)
            || self.keep_schedules(session_id, &holds.schedules).await;
        let held = match reason {
            StopReason::Idle | StopReason::Terminal(_) => holds.is_held,
            StopReason::Scratch(_) => holds.is_held || holds.has_runs,
            StopReason::External(_) => holds.prevents_release,
        };
        if !are_schedules_stored || held || self.is_triggered_while_stopping(session_id) {
            return Ok(StopOutcome::Held);
        }
        if let StopReason::Scratch(close) = reason {
            if matches!(
                driver.session_process_state(&session_id),
                SessionProcessState::Restarting | SessionProcessState::StoppedAfterCrashLoop
            ) {
                return Ok(StopOutcome::Held);
            }
            close.await?;
            return Ok(StopOutcome::Asleep);
        }
        if matches!(reason, StopReason::Terminal(_)) {
            match driver.session_process_state(&session_id) {
                SessionProcessState::Down => return Ok(StopOutcome::Asleep),
                SessionProcessState::Live => {}
                SessionProcessState::Restarting | SessionProcessState::StoppedAfterCrashLoop => {
                    return Ok(StopOutcome::Held);
                }
            }
        }
        Ok(match driver.sleep_session(session_id).await? {
            SessionSleepState::Asleep => StopOutcome::Asleep,
            SessionSleepState::Awake => StopOutcome::NeverSleeps,
        })
    }

    // Lets go the deferral of sleeping `session_id`'s resume once its live runs differ from those
    // the deferral found, as when the person stops the run held on them instead of answering, so
    // the check takes its recurring job up again. Fails as the read of its runs fails.
    async fn release_changed_deferral(&self, session_id: SessionId) -> Result<(), IdleSleepError> {
        let deferred_runs = lock(&self.sessions)
            .get(&session_id)
            .filter(|entry| matches!(entry.phase, SleepPhase::Asleep))
            .and_then(|entry| entry.deferred_runs.clone());
        let Some(deferred_runs) = deferred_runs else {
            return Ok(());
        };
        let live_runs = read_live_runs(&self.deps.pool, session_id).await?;
        if live_runs != deferred_runs
            && let Some(entry) = lock(&self.sessions).get_mut(&session_id)
            && entry.deferred_runs.as_ref() == Some(&deferred_runs)
        {
            entry.deferred_runs = None;
        }
        Ok(())
    }
}
