use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use super::build_retirement::{PROVIDER_BUILD_RETIREMENT_JOB, PROVIDER_BUILD_RETIREMENT_RETRY_JOB};
use super::{AttentionService, AttentionServiceDependencies, DecisionTask, MERGE_WINDOW};
use crate::attention::banner_launcher::counting_starter::CountingStarter;
use crate::attention::banner_launcher::{BannerLauncher, WindowlessAppStarter};
use crate::attention::read::read_attention_projection;
use crate::attention::test_log::AttentionTestLog;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::{SignedDuration, Timestamp};
use rusqlite::OptionalExtension as _;
use serde_json::json;
use sidekicks_contracts::attention::{AttentionItem, AttentionSubscribeRequest};
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::presence::PresenceRegister;
use sidekicks_platforms::{WallClock, WallClockTimer};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::armed_instant::ARM_RETRY_DELAY;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};
const MACHINE_DEVICE: &str = "device-machine";
const WORKFLOW_RUN: &str = "018f0000-0000-7000-8000-000000000004";
// Long enough for a write and a read on a loaded machine; a missed wake fails at it.
const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The machine's settings as a test sets them, switchable between decisions.
struct TestSettings(Mutex<MachineSettings>);

impl MachineSettingsReader for TestSettings {
    fn read_machine_settings(
        &self,
    ) -> BoxFuture<'_, Result<MachineSettings, Box<dyn Error + Send + Sync>>> {
        let settings = lock(&self.0).clone();
        async move { Ok(settings) }.boxed()
    }
}

struct Fixture {
    log: AttentionTestLog,
    service: Arc<AttentionService>,
    settings: Arc<TestSettings>,
    starter: Arc<CountingStarter>,
    scheduler: Arc<Scheduler>,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_wall_clock(Arc::new(
            WallClockTimer::new().expect("the wall-clock timer is made"),
        ))
        .await
    }

    /// A fixture whose scheduler arms `wall_clock`'s timer.
    async fn with_wall_clock(wall_clock: Arc<dyn WallClock>) -> Self {
        let log = AttentionTestLog::new().await;
        let mut settings = MachineSettings::default();
        settings.notifications.web_address.enabled = true;
        let settings = Arc::new(TestSettings(Mutex::new(settings)));
        // A started app never exits, so no timer runs behind a start.
        let starter = Arc::new(CountingStarter::never_exiting());
        let scheduler = Arc::new(Scheduler::start(wall_clock, None, watch::channel(0).1));
        let service = Arc::new(AttentionService::new(AttentionServiceDependencies {
            writer: Arc::clone(&log.writer),
            pool: Arc::clone(&log.pool),
            changes: log.changes.clone(),
            settings: Arc::clone(&settings) as Arc<dyn MachineSettingsReader>,
            presence: Arc::new(PresenceRegister::default()),
            launcher: Arc::new(BannerLauncher::new(
                Arc::clone(&starter) as Arc<dyn WindowlessAppStarter>
            )),
            machine_device_id: device(MACHINE_DEVICE),
            scheduler: Arc::clone(&scheduler),
        }));
        Self {
            log,
            service,
            settings,
            starter,
            scheduler,
        }
    }

    fn task(&self) -> DecisionTask {
        DecisionTask::new(Arc::clone(&self.service))
    }

    /// The decision task's pass, which must not fail.
    async fn pass(task: &mut DecisionTask) {
        task.pass()
            .await
            .expect("the decision pass reads and writes");
    }

    /// `entry_id`'s banner state, the entry it merged into and its web-address state, `None`
    /// while it has no delivery row.
    fn delivery(&self, entry_id: &str) -> Option<(Option<String>, Option<String>, Option<String>)> {
        self.log
            .database
            .reader()
            .query_row(
                "SELECT banner_state, merged_into, web_address_state FROM attention_deliveries
                  WHERE entry_id = ?1",
                [entry_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .expect("the delivery read runs")
    }

    fn banner(&self, entry_id: &str) -> (Option<String>, Option<String>) {
        let (banner_state, merged_into, _) = self.delivery(entry_id).expect("the entry is decided");
        (banner_state, merged_into)
    }

    fn launches(&self) -> usize {
        self.starter.starts()
    }
}

fn device(id: &str) -> DeviceId {
    DeviceId::new(id.to_owned()).expect("a test device id")
}

/// Steps the decision task's clock past one merge window; the store's writes run on threads of
/// their own, so the clock is paused only for the step.
async fn pass_the_window() {
    tokio::time::pause();
    tokio::time::advance(MERGE_WINDOW).await;
    tokio::time::resume();
}

// A wait outranks a newer end in its session; when the wait resolves, the wait merged into it is
// decided afresh, and the waits' switch turned off in between withholds it, while the end merged
// into it stays withheld. Killed by newest-wins ranking, by a re-decision that reuses the first
// decision, and by the hand-back taking informational entries.
#[tokio::test]
async fn a_wait_wins_its_window_and_a_merged_wait_is_decided_again_when_it_resolves() {
    let fixture = Fixture::new().await;
    let log = &fixture.log;
    let [older_wait, picked_wait, finished] = [(); 3].map(|()| log.run(None));
    let mut task = fixture.task();

    log.append(log.run_state(older_wait, "waitingForApproval", 2, json!({})))
        .await;
    Fixture::pass(&mut task).await;
    log.append(log.run_state(picked_wait, "waitingForInput", 2, json!({})))
        .await;
    log.append(log.run_state(finished, "completed", 2, json!({})))
        .await;
    pass_the_window().await;
    Fixture::pass(&mut task).await;
    let [older_entry, picked_entry, finished_entry] =
        [older_wait, picked_wait, finished].map(|run_id| log.entry_of(run_id));
    assert_eq!(
        fixture.banner(&picked_entry),
        (Some("pending".to_owned()), None)
    );
    for merged in [&older_entry, &finished_entry] {
        assert_eq!(
            fixture.banner(merged),
            (Some("withheld".to_owned()), Some(picked_entry.clone()))
        );
    }

    lock(&fixture.settings.0).notifications.kinds.waiting_on_you = false;
    log.append(log.run_state(picked_wait, "running", 3, json!({})))
        .await;
    assert_eq!(fixture.banner(&older_entry), (None, None), "handed back");
    Fixture::pass(&mut task).await;
    pass_the_window().await;
    Fixture::pass(&mut task).await;

    assert_eq!(
        fixture.banner(&older_entry),
        (Some("withheld".to_owned()), None)
    );
    assert_eq!(
        fixture.banner(&finished_entry),
        (Some("withheld".to_owned()), Some(picked_entry))
    );
}

// A read that fails on the task's first pass opens no window, yet the pass is tried again a window
// later with no attention change, and the entry it then reads is decided. Killed by the retry
// instant removed, which leaves nothing to wake for.
#[tokio::test]
async fn a_read_that_fails_with_no_window_open_is_tried_again_a_window_later() {
    let fixture = Fixture::new().await;
    let log = &fixture.log;
    let run_id = log.run(None);
    let mut task = fixture.task();
    log.append(log.run_state(run_id, "completed", 2, json!({})))
        .await;
    let entry = log.entry_of(run_id);
    let rename_deliveries = |from: &str, to: &str| {
        log.database
            .reader()
            .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .expect("the deliveries table is renamed");
    };
    rename_deliveries("attention_deliveries", "attention_deliveries_away");

    tokio::time::pause();
    let failed_at = Instant::now();
    assert!(task.pass().await.is_err(), "the read fails");
    assert_eq!(
        task.next_close(),
        Some(failed_at + MERGE_WINDOW),
        "the failed read is tried again a window later"
    );
    tokio::time::advance(MERGE_WINDOW).await;
    tokio::time::resume();
    rename_deliveries("attention_deliveries_away", "attention_deliveries");
    Fixture::pass(&mut task).await;
    pass_the_window().await;
    Fixture::pass(&mut task).await;

    assert_eq!(fixture.banner(&entry), (Some("pending".to_owned()), None));
}

// What a stop left behind: a resolved entry's posted banner is withdrawn, an undecided end keeps
// its banner back but still has its web address decided, and an undecided open wait goes through
// the gate, which starts the app. Killed by withholding everything, by gating the end, and by
// withholding the end's web address.
#[tokio::test]
async fn the_start_sweep_gates_an_open_wait_and_withholds_only_an_ends_banner() {
    let fixture = Fixture::new().await;
    let log = &fixture.log;
    let [waiting, finished, resolved] = [(); 3].map(|()| log.run(None));
    log.append(log.run_state(waiting, "waitingForApproval", 2, json!({})))
        .await;
    log.append(log.run_state(finished, "completed", 2, json!({})))
        .await;
    log.append(log.run_state(resolved, "waitingForInput", 2, json!({})))
        .await;
    log.append(log.run_state(resolved, "running", 3, json!({})))
        .await;
    let [waiting, finished, resolved] =
        [waiting, finished, resolved].map(|run_id| log.entry_of(run_id));
    // The stop came between the resolve's write and its withdrawal.
    log.decide(&resolved, Some("posted"), None);

    let sessions = fixture
        .service
        .read_sessions_with_entries()
        .await
        .expect("the sessions read");
    fixture
        .service
        .sweep_after_stop(&sessions)
        .await
        .expect("the sweep runs");

    assert_eq!(
        fixture.banner(&resolved),
        (Some("withdrawn".to_owned()), None)
    );
    assert_eq!(
        fixture.delivery(&finished),
        Some((
            Some("withheld".to_owned()),
            None,
            Some("pending".to_owned())
        ))
    );
    assert_eq!(
        fixture.delivery(&waiting),
        None,
        "an open wait waits for the gate"
    );

    let mut task = fixture.task();
    Fixture::pass(&mut task).await;
    pass_the_window().await;
    Fixture::pass(&mut task).await;
    assert_eq!(fixture.banner(&waiting), (Some("pending".to_owned()), None));
    assert_eq!(fixture.launches(), 1);
}

/// The machine's change count, `None` before its first bump.
fn machine_version(log: &AttentionTestLog) -> Option<i64> {
    log.database
        .reader()
        .query_row(
            "SELECT version FROM attention_versions WHERE scope_key = ''",
            [],
            |row| row.get(0),
        )
        .optional()
        .expect("the count read runs")
}

/// The provider builds the whole projection lists, as their state words.
fn listed_builds(log: &AttentionTestLog) -> Vec<String> {
    read_attention_projection(
        &log.database.reader(),
        &AttentionSubscribeRequest {
            session_id: None,
            scope: None,
            run_id: None,
        },
    )
    .expect("the whole projection reads")
    .items
    .into_iter()
    .filter_map(|item| match item {
        AttentionItem::ProviderBuild(build) => Some(build.state_word.as_str().to_owned()),
        AttentionItem::Moment(_) | AttentionItem::Notify(_) => None,
    })
    .collect()
}

/// Records `provider`'s build `version` at `recorded_at`, moved to from `from_version` when given,
/// with no write that wakes anyone.
fn insert_build(
    log: &AttentionTestLog,
    provider: &str,
    version: &str,
    from_version: Option<&str>,
    recorded_at: Timestamp,
) {
    let recorded_at = WireInstant::from_timestamp(recorded_at).expect("a test instant");
    log.database
        .reader()
        .execute(
            "INSERT INTO provider_builds (provider_name, version, from_version, recorded_at)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![provider, version, from_version, recorded_at.as_str()],
        )
        .expect("the test records a build");
}

/// Waits until the service holds the provider build retirement armed for `instant`.
async fn wait_until_armed_at(service: &AttentionService, instant: SystemTime) {
    timeout(WAIT, async {
        while service.retirement.instant() != Some(instant) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the retirement is armed for its instant");
}

// A retirement whose wall-clock timer the system refuses leaves the slot empty for a minute on the
// monotonic clock, then the retry arms it. Killed by the retry dropped.
#[tokio::test]
async fn a_refused_retirement_is_armed_again_by_its_retry_a_minute_later() {
    let clock = Arc::new(TestWallClock::default());
    let fixture = Fixture::with_wall_clock(Arc::clone(&clock) as Arc<dyn WallClock>).await;
    let within_day = Timestamp::try_from(clock.now()).expect("the clock's instant is a timestamp")
        - SignedDuration::from_hours(23);
    insert_build(
        &fixture.log,
        "codex",
        "0.164.0",
        Some("0.163.0"),
        within_day,
    );
    tokio::time::pause();

    clock.refuse_arms(true);
    fixture.service.arm_provider_build_retirement().await;
    tokio::time::advance(ARM_RETRY_DELAY.saturating_sub(std::time::Duration::from_secs(1))).await;
    assert_eq!(
        fixture.scheduler.waiting_job_names(),
        [PROVIDER_BUILD_RETIREMENT_RETRY_JOB],
        "the refused retirement waits for its retry"
    );
    clock.refuse_arms(false);

    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    wait_until_armed_at(
        &fixture.service,
        SystemTime::from(
            within_day + SignedDuration::from_hours(24) + SignedDuration::from_millis(1),
        ),
    )
    .await;
    assert_eq!(
        fixture.scheduler.waiting_job_names(),
        [PROVIDER_BUILD_RETIREMENT_JOB]
    );
}
