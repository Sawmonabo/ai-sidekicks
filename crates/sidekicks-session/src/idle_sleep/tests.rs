use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::{SignedDuration, Timestamp};
use sidekicks_contracts::command::AgentCommandEndedPayload;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::WallClockTimer;
use sidekicks_provider::command::running_set::{CommandEndingAppender, RunningCommandSets};
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::driver::idle_sleep::{IdleSleepHolds, KeptSchedule, SessionSleepState};
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::driver::test_registry::registry_of_first_provider;
use sidekicks_provider::port::session_wake::SessionWaker as _;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{TestDatabase, insert_lead, test_session_id};
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio::sync::{oneshot, watch};

use super::openings::{
    SessionProcessFollower as _, SessionProcessWaker, SessionStartTurn, StartTurnTake,
};
use super::{SessionIdleSleep, SessionIdleSleepDeps};
use crate::run::start_request::DaemonStopRefusal;
const READ_STATEMENT_CAPACITY: usize = 16;

/// Past the idle limit, from the check that starts the idle clock.
const PAST_IDLE_LIMIT: Duration = Duration::from_mins(31);

// A message and a voice call's hold that reach a session while its process stops are kept, and
// one resume wakes the session once the process exited, answering both. Killed by a trigger or a
// hold dropped in the stopping state, and by a resume per trigger.
#[tokio::test(start_paused = true)]
async fn a_message_during_the_stop_wakes_the_session_after_the_exit() {
    let calls = Arc::new(DriverCalls::default());
    let (stopping, stop_reached) = oneshot::channel::<()>();
    let (exit, exited) = oneshot::channel::<()>();
    let stopping = Mutex::new(Some(stopping));
    let exited = futures::FutureExt::shared(exited);
    let mut driver = MockProviderDriver::new();
    driver
        .expect_idle_sleep_holds()
        .returning(|_| async { Ok(IdleSleepHolds::default()) }.boxed());
    driver.expect_sleep_session().returning(move |_| {
        if let Some(stopping) = stopping.lock().expect("never poisoned").take() {
            stopping.send(()).expect("the test waits for the stop");
        }
        let exited = exited.clone();
        async move {
            exited.await.expect("the test lets the process exit");
            Ok(SessionSleepState::Asleep)
        }
        .boxed()
    });
    let wakes = Arc::clone(&calls);
    driver.expect_wake_session().returning(move |_| {
        wakes.wakes.fetch_add(1, Ordering::SeqCst);
        async { Ok(SessionSleepState::Awake) }.boxed()
    });
    let fixture = fixture(driver).await;
    let session_id = fixture.add_session();
    fixture
        .idle_sleep
        .wake_for_message(session_id)
        .await
        .expect("the session is awake");
    fixture.idle_sleep.check().await;
    tokio::time::advance(PAST_IDLE_LIMIT).await;
    fixture.idle_sleep.check().await;
    stop_reached.await.expect("the stop reaches the driver");

    let mut message = fixture.idle_sleep.wake_for_message(session_id);
    assert!(futures::poll!(&mut message).is_pending());
    let mut voice_call = fixture.idle_sleep.hold(session_id).boxed();
    assert!(futures::poll!(&mut voice_call).is_pending());
    exit.send(()).expect("the stop waits for the exit");
    fixture.idle_sleep.settle_transitions().await;

    message.await.expect("the session woke for the message");
    let _voice_call = voice_call.await.expect("the voice call holds the session");
    assert_eq!(calls.wakes.load(Ordering::SeqCst), 2);
}

// A session whose provider keeps a recurring job is never stopped for idling, and once the
// provider reports the job gone it is stopped as any other. Killed by the recurring job's hold
// deleted.
#[tokio::test(start_paused = true)]
async fn a_recurring_job_holds_its_session_awake_until_it_is_deleted() {
    let calls = Arc::new(DriverCalls::default());
    let holds = Arc::new(Mutex::new(IdleSleepHolds {
        schedules: vec![KeptSchedule::Recurring {
            cron: "7 9 * * *".to_owned(),
            next_fire_at: Some(Timestamp::now() + SignedDuration::from_hours(3)),
            expires_at: Some(Timestamp::now() + SignedDuration::from_hours(24)),
            job_id: Some("daily".to_owned()),
        }],
        ..IdleSleepHolds::default()
    }));
    let fixture = fixture(counting_driver(&holds, &calls)).await;
    let session_id = fixture.add_session();

    fixture.idle_past_the_limit(session_id).await;
    let sleeps_while_kept = calls.sleeps.load(Ordering::SeqCst);
    holds.lock().expect("never poisoned").schedules.clear();
    fixture.idle_past_the_limit(session_id).await;

    assert_eq!(
        sleeps_while_kept, 0,
        "the session stays awake while its provider keeps the job"
    );
    assert_eq!(calls.sleeps.load(Ordering::SeqCst), 1);
}

// A session whose timed fires could not be stored stays awake past the limit, so a restart never
// finds it asleep with its fires lost, and it sleeps once a later check stores them. Killed by a
// failed store that still lets the stop go on.
#[tokio::test(start_paused = true)]
async fn a_session_whose_fires_were_not_stored_stays_awake_until_they_are() {
    let calls = Arc::new(DriverCalls::default());
    // A fire past its two-minute hold, so only the failed store keeps the session awake.
    let holds = Arc::new(Mutex::new(IdleSleepHolds {
        schedules: vec![KeptSchedule::Once {
            fires_at: Timestamp::now() - SignedDuration::from_mins(10),
            job_id: None,
        }],
        ..IdleSleepHolds::default()
    }));
    let fixture = fixture(counting_driver(&holds, &calls)).await;
    let session_id = fixture.add_session();
    let reader = fixture.database.reader();
    reader
        .execute_batch(
            "CREATE TRIGGER refuse_kept_schedules BEFORE INSERT ON session_kept_schedules
             BEGIN SELECT RAISE(ABORT, 'the test refuses the store'); END;",
        )
        .expect("the test refuses the kept schedules' store");

    fixture.idle_past_the_limit(session_id).await;
    let sleeps_unstored = calls.sleeps.load(Ordering::SeqCst);
    reader
        .execute_batch("DROP TRIGGER refuse_kept_schedules")
        .expect("the test lets the store through");
    fixture.idle_sleep.check().await;
    tokio::time::advance(PAST_IDLE_LIMIT).await;
    fixture.idle_sleep.check().await;
    fixture.idle_sleep.settle_transitions().await;

    assert_eq!(
        sleeps_unstored, 0,
        "the session stays awake while its fires are not stored"
    );
    assert_eq!(calls.sleeps.load(Ordering::SeqCst), 1);
}

struct DroppedEndings;

impl CommandEndingAppender for DroppedEndings {
    fn append(
        &self,
        _binding_id: RuntimeBindingId,
        _ending: AgentCommandEndedPayload,
        _summary: Option<String>,
    ) -> BoxFuture<'_, ()> {
        async {}.boxed()
    }
}

/// How many times the stand-in driver was asked to stop and to wake a session.
#[derive(Default)]
struct DriverCalls {
    sleeps: AtomicUsize,
    wakes: AtomicUsize,
}

/// The provider sessions as the idle sleep reaches them, standing in with the driver's own wake of
/// a session this daemon opened.
struct DriverWake {
    driver: Arc<dyn ProviderDriver>,
}

impl SessionProcessWaker for DriverWake {
    fn wake_process<'a>(
        &'a self,
        session_id: SessionId,
        start_turn: Option<&'a dyn SessionStartTurn>,
    ) -> BoxFuture<'a, Result<SessionSleepState, Box<dyn Error + Send + Sync>>> {
        async move {
            // Takes the turn as the place a process opens does, with no account to hold.
            if let Some(turn) = start_turn {
                loop {
                    match turn.try_take() {
                        StartTurnTake::Taken => break,
                        StartTurnTake::NotDue => return Ok(SessionSleepState::Asleep),
                        StartTurnTake::Busy => {
                            if !turn.wait_until_free().await {
                                return Err(Box::new(DaemonStopRefusal));
                            }
                        }
                    }
                }
            }
            Ok(self.driver.wake_session(session_id).await?)
        }
        .boxed()
    }
}

struct Fixture {
    database: TestDatabase,
    idle_sleep: Arc<SessionIdleSleep>,
    _process_waker: Arc<DriverWake>,
}

/// An idle sleep over a test database whose sessions run on the table's first provider, answered
/// by `driver`.
async fn fixture(driver: MockProviderDriver) -> Fixture {
    let driver: Arc<dyn ProviderDriver> = Arc::new(driver);
    let database = TestDatabase::new(crate::run::schema::schema_parts());
    let writer = Arc::new(
        DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens its database"),
    );
    let running_commands = Arc::new(RunningCommandSets::new(
        Arc::new(|_session: &SessionId| None),
        Arc::new(DroppedEndings),
    ));
    let transition_lock = Arc::new(KeyedLock::new());
    let read_damaged_from_sequence: Arc<DamagedFromSequenceReader> =
        Arc::new(|_: &SessionId| None::<i64>);
    let idle_sleep = SessionIdleSleep::new(SessionIdleSleepDeps {
        pool: Arc::new(DatabaseReadPool::new(
            database.path(),
            READ_STATEMENT_CAPACITY,
        )),
        writer,
        providers: Arc::new(registry_of_first_provider(Arc::clone(&driver))),
        read_damaged_from_sequence,
        transition_lock,
        running_commands,
        scheduler: Arc::new(Scheduler::start(
            Arc::new(WallClockTimer::new().expect("the wall-clock timer is made")),
            None,
            watch::channel(0).1,
        )),
    });
    let process_waker = Arc::new(DriverWake { driver });
    idle_sleep
        .set_process_waker(Arc::downgrade(&process_waker) as Weak<dyn SessionProcessWaker>)
        .expect("a new idle sleep holds no process waker");
    Fixture {
        database,
        idle_sleep,
        _process_waker: process_waker,
    }
}

impl Fixture {
    /// A new active session whose lead runs on the first stand-in provider.
    fn add_session(&self) -> SessionId {
        let session_id = test_session_id();
        insert_session_row(
            &self.database.reader(),
            session_id.text().as_str(),
            None,
            None,
        );
        insert_lead(&self.database, session_id, STAND_IN_PROVIDERS[0].id);
        session_id
    }

    /// Follows `session_id` awake as its opening does, then runs a check that starts its idle
    /// clock, lets the limit pass and runs the check that stops it, waiting for the stop.
    async fn idle_past_the_limit(&self, session_id: SessionId) {
        self.idle_sleep.follow_awake(session_id);
        self.idle_sleep.check().await;
        tokio::time::advance(PAST_IDLE_LIMIT).await;
        self.idle_sleep.check().await;
        self.idle_sleep.settle_transitions().await;
    }
}

/// A driver that answers the holds `holds` holds when asked, counts each stop and wake in `calls`,
/// sleeps a session at once and wakes it at once.
fn counting_driver(
    holds: &Arc<Mutex<IdleSleepHolds>>,
    calls: &Arc<DriverCalls>,
) -> MockProviderDriver {
    let mut driver = MockProviderDriver::new();
    let holds = Arc::clone(holds);
    driver.expect_idle_sleep_holds().returning(move |_| {
        let holds = holds.lock().expect("never poisoned").clone();
        async move { Ok(holds) }.boxed()
    });
    let sleeps = Arc::clone(calls);
    driver.expect_sleep_session().returning(move |_| {
        sleeps.sleeps.fetch_add(1, Ordering::SeqCst);
        async { Ok(SessionSleepState::Asleep) }.boxed()
    });
    let wakes = Arc::clone(calls);
    driver.expect_wake_session().returning(move |_| {
        wakes.wakes.fetch_add(1, Ordering::SeqCst);
        async { Ok(SessionSleepState::Awake) }.boxed()
    });
    driver
}
