//! The run queue's tests, over a test database holding a session whose lead is bound to the
//! table's first provider, whose driver is a stand-in that records what it is asked: a send to a
//! session that takes no change here; removals, sends, starts, run ends, a continued helper's
//! failed lead continue, the interrupts' queue and an interrupt's late return to the draft, a plan
//! message's withdrawal, an undo and a compaction held behind a turn in the modules below.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::{self, BoxFuture};
use rusqlite::params;
use serde_json::{Map, Value, json};
use sidekicks_contracts::approval::ApprovalRequestId;
use sidekicks_contracts::daemon::recovery::DaemonRecoveryHaltedRun;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    AgentQueueItemCreateRequest, MessageText, QueueItemDeliveryFailureCause, QueueItemId,
    QueueItemNotDeliveredReason, QueuedSkillPick,
};
use sidekicks_contracts::session::cost::TokensPerRun;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    ObservedBinding, RunOpeningItem, SessionProcessState, StartRunParams,
};
use sidekicks_provider::driver::error_causes::{
    provider_failure_refusal, session_process_unavailable,
};
use sidekicks_provider::driver::message_handing::{
    HandMoment, MessageHanding, NextTurnHandMoment, PlanHandMoment,
};
use sidekicks_provider::driver::registry::test_provider;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionParams, ApplyInterventionResponse, InterventionResultStatus, ResumeRunOutcome,
    SteerRank, SteerTurnEndedError, WithdrawQueuedMessageResult,
};
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, ProviderSessionHandle, ProviderTurnAnswer, ResumeSessionParams,
    ResumedRunAnswer,
};
use sidekicks_provider::driver::session_pack::{SkillGrant, SkillPack};
use sidekicks_provider::driver::test_registry::{
    NothingServed, first_provider, new_run_id, registry_of_first_provider,
};
use sidekicks_provider::driver::test_registry::{register_test_pack, registered_test_accounts};
use sidekicks_provider::process_identity::{ProcessStandIn, ProviderProcessIds};
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::test_store::{
    resumable_binding_input, spawned_build, test_provider_account_id,
};
use sidekicks_session::agent_tree::schema::schema_parts as agent_tree_schema_parts;
use sidekicks_session::agents::schema::{
    insert_test_agent_row, schema_parts as agents_schema_parts,
};
use sidekicks_session::checkpoints::schema::schema_parts as checkpoint_schema_parts;
use sidekicks_session::idle_sleep::IdleSleepError;
use sidekicks_session::questions::schema::schema_parts;
use sidekicks_session::queue_store::test_items::{insert_item, words};
use sidekicks_session::queue_store::{
    QueueItemBody, QueueItemReader, QueueItemRecord, RecordedQueueItemState,
};
use sidekicks_session::run::engine::test_fixture::{insert_run, stored_run_state, test_engine_on};
use sidekicks_session::run::pause::RunPauseControl;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::pause_point::PausePoint;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{TestDatabase, insert_lead, test_session_id};
use sidekicks_store::events::log_service::test_fixture::{TestLog, open_log};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::event_emitter::WorkspaceEventEmitter;
use sidekicks_workspace::git::process::test_git_runner;
use sidekicks_workspace::lost_folder::LostFolderCheck;
use sidekicks_workspace::repo::mount::health::RepoMountHealthReprobe;
use sidekicks_workspace::repo::root_resolver::RepoRootResolver;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::answer_continue::HaltedRunRecord;
use super::compaction::HoldSessionAwake;
use super::{RunQueue, RunQueueDeps};
use crate::changes::QueueChangeSignals;
use crate::error::QueueError;
use crate::memory_gate::{MemoryGate, MemoryGateFigures};
use crate::provider_session::test_opening::{
    OrphanedAnswersStandIn, RecordedResumedRuns, record_first_provider_capabilities,
    register_opening_account, test_provider_sessions,
};
use crate::run_token_limit::RunTokenLimitReader;
use crate::test_items::{Form, insert_form};

mod cancel;
mod helper_continue;
mod interrupt;
mod run_ends;
mod sends;
mod starts;
mod switches;
mod undo;
mod withdrawal;
mod working_folder;

/// The statements the tests' read pool prepares, every reader's together.
const READ_STATEMENT_CAPACITY: usize = 32;

/// Bounds every wait a fault could hang.
const WAIT: Duration = Duration::from_secs(5);

/// How long a call held behind other work is watched to show it waits.
const HELD_WATCH: Duration = Duration::from_millis(200);

/// What the stand-in driver was asked, in order, and how it answers.
#[derive(Default)]
struct DriverCalls {
    /// Each turn opening as the provider received it.
    starts: Mutex<Vec<StartRunParams>>,
    /// Each steer, with whether it was marked priority.
    steers: Mutex<Vec<(QueueItemId, bool)>>,
    /// Each resume, with the messages it carried.
    resumes: Mutex<Vec<(RunId, Vec<QueueItemId>)>>,
    /// How many provider processes were created.
    creates: AtomicUsize,
    /// Holds a settle of the session's process before it answers.
    settle_pause: PausePoint,
    /// Holds a start before it answers.
    start_pause: PausePoint,
    /// Holds a steer before it answers.
    steer_pause: PausePoint,
    /// How many starts fail before one succeeds.
    start_failures_left: AtomicUsize,
    /// How many priority steers find their turn ended before one is taken.
    dropped_priority_steers_left: AtomicUsize,
    /// How many steers are refused, nothing sent, before one is taken.
    refused_steers_left: AtomicUsize,
    /// Whether the provider's process keeps a message it took past its run's end.
    is_kept_by_process: AtomicBool,
    /// Whether the provider keeps a message for its next turn out of the running one, rather than
    /// being handed it at the turn's end.
    is_next_turn_handed_during_turn: AtomicBool,
    /// How many compactions were asked.
    compactions: AtomicUsize,
    /// Holds a compaction before it answers.
    compaction_pause: PausePoint,
    /// Whether a start or a compaction is refused, sending nothing, for a turn in flight.
    is_turn_in_flight: AtomicBool,
    /// Signals the session's turn changed, which the driver's turn-change wait answers on.
    turn_changes: Notify,
    /// Whether the session's process is gone: it reads down and a compaction is refused for it.
    is_process_down: AtomicBool,
}

impl DriverCalls {
    fn starts(&self) -> Vec<(RunId, QueueItemId)> {
        lock(&self.starts)
            .iter()
            .map(|start| (start.run_id, start.opening.message_id))
            .collect()
    }

    fn opening_items(&self) -> Vec<RunOpeningItem> {
        lock(&self.starts)
            .iter()
            .map(|start| start.opening.item.clone())
            .collect()
    }

    fn steers(&self) -> Vec<(QueueItemId, bool)> {
        lock(&self.steers).clone()
    }

    fn resumes(&self) -> Vec<(RunId, Vec<QueueItemId>)> {
        lock(&self.resumes).clone()
    }
}

/// The provider's own words for a start the stand-in provider refuses.
const PROVIDER_START_WORDS: &str = "the provider's own words for the refused start";

/// The daemon's own words beneath a refused start, which never reach the item's reason.
const DAEMON_START_WORDS: &str = "the daemon's wrapper around the refused start";

/// How an item whose start the stand-in provider refused reads: failed, with the provider's own
/// words and none of the daemon's.
fn start_failed() -> RecordedQueueItemState {
    RecordedQueueItemState::NotDelivered {
        reason: QueueItemNotDeliveredReason::Failed {
            cause: QueueItemDeliveryFailureCause::StartFailed,
            provider_failure_detail: FreeFormText::new(PROVIDER_START_WORDS.to_owned()).ok(),
        },
    }
}

// Takes one from `left` when any is left.
fn take_one(left: &AtomicUsize) -> bool {
    left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
        left.checked_sub(1)
    })
    .is_ok()
}

/// A driver whose provider takes messages at once, reads a priority message and gives back what
/// it was handed, its process keeping one past the run's end and its next turn's messages handed
/// during a turn or at its end as `calls` says, recording each
/// start, steer, resume and compaction in `calls`; a start, unrecorded, and a compaction are
/// refused while `calls` says a turn is in flight.
fn recording_driver(calls: &Arc<DriverCalls>) -> MockProviderDriver {
    let mut driver = MockProviderDriver::new();
    let handing = Arc::clone(calls);
    driver
        .expect_message_handing()
        .returning(move || MessageHanding {
            hands_at: HandMoment::AtOnce,
            hands_plan_at: PlanHandMoment::AtTurnEnd,
            can_withdraw: true,
            kept_by_process: handing.is_kept_by_process.load(Ordering::SeqCst),
            reads_priority_message: true,
            hands_next_turn_at: if handing
                .is_next_turn_handed_during_turn
                .load(Ordering::SeqCst)
            {
                NextTurnHandMoment::DuringTurn
            } else {
                NextTurnHandMoment::AtTurnEnd
            },
        });
    driver
        .expect_starts_process()
        .returning(|_| async { false }.boxed());
    let creating = Arc::clone(calls);
    driver.expect_create_session().returning(move |_| {
        creating.creates.fetch_add(1, Ordering::SeqCst);
        async {
            Ok(ProviderSessionHandle {
                resolved_model: None,
                provider_session_id: "provider-session".to_owned(),
                resume_handle: "conversation-1".to_owned(),
                spawned_version: spawned_build("1.0.0", "/opt/provider/bin"),
                runtime_metadata: Map::new(),
            })
        }
        .boxed()
    });
    driver
        .expect_observed_binding_for()
        .withf(|_, model| model == "test-model")
        .returning(|_, _| ObservedBinding::default());
    let settling = Arc::clone(calls);
    driver
        .expect_settle_session()
        .returning(move |_session_id| {
            let calls = Arc::clone(&settling);
            async move {
                calls.settle_pause.pass().await;
                Ok(())
            }
            .boxed()
        });
    let starting = Arc::clone(calls);
    driver.expect_start_run().returning(move |params| {
        let calls = Arc::clone(&starting);
        async move {
            calls.start_pause.pass().await;
            if calls.is_turn_in_flight.load(Ordering::SeqCst) {
                return Err(DriverError::SessionTurnInFlight {
                    session_id: params.opening.session_id,
                });
            }
            let delivery = params.delivery.as_ref().expect("the run passed its gate");
            let posture = delivery.current(params.run_id).expect("the run is live");
            assert!(delivery.confirm(params.run_id, &posture));
            lock(&calls.starts).push(params);
            if take_one(&calls.start_failures_left) {
                return Err(DriverError::from(provider_failure_refusal(
                    &test_provider(),
                    "The provider refused the start",
                    RefusalCode::ProviderUnavailable,
                    Some(PROVIDER_START_WORDS),
                    io::Error::other(DAEMON_START_WORDS),
                )));
            }
            Ok(())
        }
        .boxed()
    });
    driver
        .expect_interrupt_run()
        .returning(|_| async { Ok(()) }.boxed());
    let steering = Arc::clone(calls);
    driver.expect_apply_intervention().returning(move |params| {
        let ApplyInterventionParams::Steer {
            target_run_id,
            client_idempotency_key,
            payload,
            ..
        } = params
        else {
            panic!("the queue only steers");
        };
        let is_priority = payload.rank == SteerRank::Priority;
        lock(&steering.steers).push((client_idempotency_key, is_priority));
        let is_dropped = is_priority && take_one(&steering.dropped_priority_steers_left);
        let is_refused = take_one(&steering.refused_steers_left);
        let steering = Arc::clone(&steering);
        async move {
            steering.steer_pause.pass().await;
            if is_refused {
                return Err(DriverError::Refused(Box::new(DomainError::new(
                    "the test's run is not live",
                    RefusalCode::AgentRunNotFound,
                ))));
            }
            if is_dropped {
                return Err(DriverError::SteerTurnEnded(SteerTurnEndedError {
                    run_id: target_run_id,
                }));
            }
            Ok(applied())
        }
        .boxed()
    });
    driver
        .expect_withdraw_queued_message()
        .returning(|_| async { Ok(WithdrawQueuedMessageResult::Withdrawn {}) }.boxed());
    let resuming = Arc::clone(calls);
    driver.expect_resume_run().returning(move |params| {
        let messages = params.messages.iter().map(|message| message.id).collect();
        lock(&resuming.resumes).push((params.run_id, messages));
        async { Ok(ResumeRunOutcome::default()) }.boxed()
    });
    let compacting = Arc::clone(calls);
    driver.expect_compact_context().returning(move |params| {
        let calls = Arc::clone(&compacting);
        async move {
            calls.compactions.fetch_add(1, Ordering::SeqCst);
            if calls.is_process_down.load(Ordering::SeqCst) {
                return Err(DriverError::from(session_process_unavailable(
                    params.session_id,
                )));
            }
            if calls.is_turn_in_flight.load(Ordering::SeqCst) {
                return Err(DriverError::SessionTurnInFlight {
                    session_id: params.session_id,
                });
            }
            calls.compaction_pause.pass().await;
            Ok(CompactionAnswer::Applied {})
        }
        .boxed()
    });
    driver
        .expect_check_session_start()
        .returning(|_| async { Ok(None) }.boxed());
    let process = Arc::clone(calls);
    driver.expect_session_process_state().returning(move |_| {
        if process.is_process_down.load(Ordering::SeqCst) {
            SessionProcessState::Down
        } else {
            SessionProcessState::Live
        }
    });
    let turn_watch = Arc::clone(calls);
    driver.expect_when_turn_changes().returning(move |_| {
        let calls = Arc::clone(&turn_watch);
        async move { calls.turn_changes.notified().await }.boxed()
    });
    driver
}

/// A resume that brings the session's process back on its conversation, each of its runs waiting.
fn resumed_with_runs_waiting(
    params: ResumeSessionParams,
) -> BoxFuture<'static, Result<DriverResumeResult, DriverError>> {
    let runs = params
        .live_runs
        .iter()
        .map(|run| ResumedRunAnswer {
            run_id: run.run_id,
            turn: ProviderTurnAnswer::Waiting,
        })
        .collect();
    async move {
        Ok(DriverResumeResult::Resumed {
            runs_settled: false,
            carried_continue: None,
            live_route: LiveRoutePatch::default(),
            binding_id: params.binding_id,
            resume_handle: NonEmptyText::new("conversation-1".to_owned()).expect("a resume handle"),
            spawned_version: spawned_build("1.0.0", "/opt/provider/bin"),
            runs,
        })
    }
    .boxed()
}

/// The steer's answer that delivered the message into its own target.
fn applied() -> ApplyInterventionResponse {
    ApplyInterventionResponse {
        status: InterventionResultStatus::Applied,
        fallback_action: None,
        canceled: Vec::new(),
    }
}

/// A run queue over a session whose lead is bound to the stand-in driver.
struct Fixture {
    database: TestDatabase,
    log: TestLog,
    queue: Arc<RunQueue>,
    session_id: SessionId,
    // The engine's posture files.
    home: TempDir,
    process: Arc<ProcessStandIn>,
    halted_runs: Arc<HaltedRunsStandIn>,
    // The cards' orphaned answers and open asks the queue reads.
    orphaned_approvals: Arc<OrphanedAnswersStandIn<ApprovalRequestId>>,
    // Where a resume's runs are settled.
    resumed_runs: Arc<RecordedResumedRuns>,
}

/// The runs the queue halted in the recovery status, each beside its session, in order.
#[derive(Default)]
struct HaltedRunsStandIn(Mutex<Vec<(SessionId, DaemonRecoveryHaltedRun)>>);

impl HaltedRunRecord for HaltedRunsStandIn {
    fn halt_run(&self, session_id: &SessionId, run: DaemonRecoveryHaltedRun) {
        lock(&self.0).push((*session_id, run));
    }
}

async fn fixture(driver: MockProviderDriver) -> Fixture {
    let database = TestDatabase::new(
        schema_parts()
            .with_parts(checkpoint_schema_parts())
            .with_parts(agent_tree_schema_parts())
            .with_parts(agents_schema_parts()),
    );
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    insert_session_row(&database.reader(), session_id.text().as_str(), None, None);
    let lead_id = insert_lead(&database, session_id, first_provider().as_str());
    register_opening_account(&database.reader());
    insert_test_agent_row(
        &database.reader(),
        &session_id,
        &lead_id,
        first_provider().as_str(),
    );
    let process = Arc::new(ProcessStandIn::default());
    let halted_runs = Arc::new(HaltedRunsStandIn::default());
    let orphaned_approvals = Arc::new(OrphanedAnswersStandIn::default());
    let resumed_runs = Arc::new(RecordedResumedRuns::default());
    let queue = queue_over(
        &database,
        &log,
        &home,
        driver,
        Arc::clone(&process) as _,
        CurrentProviderAccount::Current(test_provider_account_id()),
        Arc::clone(&halted_runs) as _,
        &orphaned_approvals,
        &resumed_runs,
    );
    Fixture {
        database,
        log,
        queue,
        session_id,
        home,
        process,
        halted_runs,
        orphaned_approvals,
        resumed_runs,
    }
}

/// A run queue over `database` and its `log`, built as the daemon's start builds it, its lead's
/// provider answered by `driver`, its process read from `processes`, its account by `account`,
/// the runs it halts recorded in `halted_runs`, its cards' orphaned answers and open asks read
/// from `orphaned_approvals`, and its resumes' runs settled by `resumed_runs`.
#[expect(
    clippy::too_many_arguments,
    reason = "the record, the home, the driver and each stand-in a test swaps in"
)]
fn queue_over(
    database: &TestDatabase,
    log: &TestLog,
    home: &TempDir,
    driver: MockProviderDriver,
    processes: Arc<dyn ProviderProcessIds>,
    account: CurrentProviderAccount,
    halted_runs: Arc<dyn HaltedRunRecord>,
    orphaned_approvals: &Arc<OrphanedAnswersStandIn<ApprovalRequestId>>,
    resumed_runs: &Arc<RecordedResumedRuns>,
) -> Arc<RunQueue> {
    let pool = Arc::new(DatabaseReadPool::new(
        database.path(),
        READ_STATEMENT_CAPACITY,
    ));
    let providers = Arc::new(registry_of_first_provider(Arc::new(driver)));
    register_test_pack(
        &providers.session_packs,
        SkillPack {
            grants: vec![SkillGrant {
                installed_plugin_id: None,
                source: serde_json::from_value(
                    json!({"name":"review","folderPath":"/skills/review"}),
                )
                .expect("the test skill"),
                command: "/review".to_owned(),
                alternatives: vec!["/review".to_owned()],
                plugin: None,
            }],
            ..SkillPack::default()
        },
    );
    record_first_provider_capabilities(&providers, &[DriverCapabilityFlag::Resume]);
    let engine = test_engine_on(
        database,
        Arc::clone(&log.service),
        home.path(),
        Arc::clone(&providers),
        Vec::new(),
    );
    let provider_sessions = test_provider_sessions(
        home.path(),
        Arc::clone(&pool),
        (&log.service, &log.writer),
        Arc::clone(&providers),
        engine.test_execution_postures(),
        resumed_runs.registered(),
        Arc::clone(orphaned_approvals) as Arc<_>,
    );
    let memory_gate = Arc::new(MemoryGate::new(
        MemoryGateFigures {
            physical_memory_bytes: 16 << 30,
            quick_thread_bytes: 0,
            ingest_worker_bytes: 0,
        },
        Arc::new(|| Ok(16 << 30)),
        Arc::new(|_process_id| Ok(None)),
    ));
    let read_damaged_from_sequence: Arc<DamagedFromSequenceReader> =
        Arc::new(|_: &SessionId| None::<i64>);
    let git = test_git_runner();
    let mount_health = Arc::new(RepoMountHealthReprobe::new(
        Arc::clone(&pool),
        Arc::clone(&log.writer),
        Arc::new(WorkspaceEventEmitter::new(Arc::clone(&log.service))),
        RepoRootResolver::new(git.clone()),
        CancellationToken::new(),
    ));
    let lost_folders = Arc::new(LostFolderCheck::new(
        Arc::clone(&pool),
        git,
        mount_health,
        Arc::new(sidekicks_std::keyed_lock::KeyedLock::new()),
        std::sync::Weak::new(),
    ));
    RunQueue::new(RunQueueDeps {
        pool: Arc::clone(&pool),
        event_log: Arc::clone(&log.service),
        writer: Arc::clone(&log.writer),
        signals: Arc::new(QueueChangeSignals::new()),
        engine: Arc::clone(&engine),
        providers: Arc::clone(&providers),
        provider_sessions,
        memory_gate,
        processes,
        pauses: Arc::new(RunPauseControl::new(pool, engine, providers)),
        followers: Arc::clone(&log.followers),
        read_damaged_from_sequence,
        provider_accounts: registered_test_accounts(account),
        token_limits: {
            let token_limits = PortRegistration::new("run token limits");
            token_limits
                .register(Arc::new(ConfiguredTokenLimit) as Arc<dyn RunTokenLimitReader>)
                .expect("a new registration takes its port");
            Arc::new(token_limits)
        },
        halted_runs,
        attachments: Arc::new(NothingServed),
        awake: Arc::new(AlwaysAwake),
        lost_folders,
    })
}

// The idle sleep as the tests have it: every session's process is up, so a hold wakes nothing.
struct AlwaysAwake;

impl HoldSessionAwake for AlwaysAwake {
    fn hold_awake(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<Box<dyn Send>, Arc<IdleSleepError>>> {
        future::ready(Ok(Box::new(()) as Box<dyn Send>)).boxed()
    }
}

/// The `Tokens per run` every test's daemon configuration sets.
fn configured_tokens_per_run() -> TokensPerRun {
    TokensPerRun(SafeInt::new(500_000).expect("the test's limit is a safe integer"))
}

// The daemon's configuration as the tests set it: every new lead run limited alike.
struct ConfiguredTokenLimit;

impl RunTokenLimitReader for ConfiguredTokenLimit {
    fn tokens_per_run(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<TokensPerRun>, QueueError>> {
        future::ready(Ok(Some(configured_tokens_per_run()))).boxed()
    }
}

fn client_key() -> ClientUuid {
    ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a client key")
}

impl Fixture {
    /// Writes a lead run of the session in `state`, at version 1, queued on the test's account,
    /// and answers its id; a running one has its session's process opened, as
    /// [`Fixture::open_session`] opens it.
    async fn insert_run(&self, state: &str) -> RunId {
        let run_id = new_run_id();
        insert_run(&self.database, self.session_id, run_id, "running");
        self.insert_event(
            run_id,
            SessionEventType::AgentRunQueued,
            &json!({
                "runId": run_id.text().as_str(),
                "admittedProviderAccountId": test_provider_account_id().as_str(),
            }),
        );
        self.set_run_state(run_id, state);
        if state == "running" {
            self.open_session(run_id).await;
        }
        run_id
    }

    /// Opens the session's process in this daemon on `run_id`, as a live lead's is: the opening's
    /// leg bound on the session's conversation with its cursor open.
    async fn open_session(&self, run_id: RunId) {
        let provider_sessions = &self.queue.provider_sessions;
        provider_sessions
            .binding_cursors()
            .create(
                self.session_id,
                resumable_binding_input(run_id, first_provider()),
                None,
            )
            .await
            .expect("the opening's leg is recorded");
        provider_sessions.record_test_opening(self.session_id);
    }

    /// Moves `run_id` to `state` as a writer outside the engine would.
    fn set_run_state(&self, run_id: RunId, state: &str) {
        self.database
            .reader()
            .execute(
                "UPDATE runs SET state = ?2 WHERE run_id = ?1",
                params![run_id.text().as_str(), state],
            )
            .expect("the test moves the run");
    }

    /// Writes the interrupted end of `run_id`, `trigger` naming the limit that ended it; a
    /// person's interrupt names none.
    fn insert_interrupted_end(&self, run_id: RunId, trigger: Option<&str>) {
        self.insert_event(
            run_id,
            SessionEventType::AgentRunInterrupted,
            &json!({ "runId": run_id.text().as_str(), "trigger": trigger }),
        );
    }

    /// Writes an event of `event_type` on `run_id` carrying `payload`, next in the session's log.
    fn insert_event(&self, run_id: RunId, event_type: SessionEventType, payload: &Value) {
        let connection = self.database.reader();
        let sequence: i64 = connection
            .query_row(
                "SELECT COALESCE(MAX(sequence), -1) + 1 FROM session_events WHERE session_id = ?1",
                [self.session_id.text().as_str()],
                |row| row.get(0),
            )
            .expect("the test reads the log's next sequence");
        connection
            .execute(
                "INSERT INTO session_events (id, session_id, sequence, occurred_at, monotonic_ns,
                   category, type, payload, run_id, run_version)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, 1)",
                params![
                    mint_uuid_v7().to_string(),
                    self.session_id.text().as_str(),
                    sequence,
                    WireInstant::now().as_str(),
                    event_type.category().as_str(),
                    event_type.as_str(),
                    payload.to_string(),
                    run_id.text().as_str(),
                ],
            )
            .expect("the test writes the run's event");
    }

    /// Queues a message for `run_id`, after every one before it, and answers its id.
    async fn queue_message(&self, run_id: RunId) -> QueueItemId {
        self.queue_body(run_id, QueueItemBody::Message(words("Look again")))
            .await
    }

    /// Queues an item carrying `body` for `run_id`, after every one before it, and answers its id.
    async fn queue_body(&self, run_id: RunId, body: QueueItemBody) -> QueueItemId {
        insert_item(&self.log.writer, self.session_id, run_id, body).await
    }

    /// Queues an item of `form` for `run_id`, after every one before it, and answers its id.
    async fn queue_form(&self, run_id: RunId, form: Form) -> QueueItemId {
        insert_form(&self.database, &self.log, self.session_id, run_id, form).await
    }

    /// Sends a message to the session's lead as a person does and answers its id. Fails as the
    /// queue refuses the send.
    async fn send(&self) -> Result<QueueItemId, QueueError> {
        self.send_picking(None).await
    }

    /// [`Fixture::send`] with the skills `skills` picks.
    async fn send_picking(
        &self,
        skills: Option<Vec<QueuedSkillPick>>,
    ) -> Result<QueueItemId, QueueError> {
        let key = client_key();
        self.queue
            .create(
                AgentQueueItemCreateRequest {
                    session_id: self.session_id,
                    retry_turn: None,
                    first_send: None,
                    to: None,
                    mentions: Vec::new(),
                    file_mentions: Vec::new(),
                    agents: Vec::new(),
                    workspace_id: None,
                    client_idempotency_key: key.clone(),
                    content: MessageText::new("Look again".to_owned()).expect("a test message"),
                    attachments: None,
                    skills,
                    replaces_queue_item_id: None,
                    answers_question_id: None,
                    picked_labels: None,
                    output_speed_for_turn: None,
                },
                DeviceId::new("device-1".to_owned()).expect("a test device id"),
            )
            .await?;
        Ok(QueueItemReader::new(&self.database.reader())
            .get_by_idempotency_key(&self.session_id, &key)
            .expect("the test reads its send")
            .expect("the send is stored")
            .id)
    }

    fn stored_item(&self, item_id: QueueItemId) -> QueueItemRecord {
        QueueItemReader::new(&self.database.reader())
            .get(&item_id)
            .expect("the test reads its message")
            .expect("the test's message is stored")
    }

    fn stored_state(&self, item_id: QueueItemId) -> RecordedQueueItemState {
        self.stored_item(item_id).state
    }

    fn run_state(&self, run_id: RunId) -> String {
        stored_run_state(&self.database, &run_id).0
    }

    /// Reconciles the session, which starts a queued run its waiting messages name as a run's end
    /// does, and waits for its answer.
    async fn reconcile(&self) {
        timeout(WAIT, self.queue.lifecycle.reconcile(self.session_id))
            .await
            .expect("the reconcile answers")
            .expect("the reconcile is heard")
            .expect("the reconcile reads the session");
    }

    /// The events the session's log holds, only those of `event_type` and about the queue item
    /// `item_id` where either is given.
    fn count_events(&self, event_type: Option<&str>, item_id: Option<QueueItemId>) -> i64 {
        self.database
            .reader()
            .query_row(
                "SELECT COUNT(*) FROM session_events
                 WHERE (?1 IS NULL OR type = ?1)
                   AND (?2 IS NULL OR json_extract(payload, '$.queueItemId') = ?2)",
                params![event_type, item_id.map(|item_id| item_id.to_string())],
                |row| row.get(0),
            )
            .expect("the test counts the log's events")
    }

    /// The runs the log holds ended `stopped` once every message they waited for was removed.
    fn count_stopped_by_removal(&self) -> i64 {
        self.database
            .reader()
            .query_row(
                "SELECT COUNT(*) FROM session_events
                 WHERE type = 'agent.run.stopped'
                   AND json_extract(payload, '$.trigger') = 'messagesRemoved'",
                [],
                |row| row.get(0),
            )
            .expect("the test reads the runs' ends")
    }

    fn count_items(&self) -> i64 {
        self.database
            .reader()
            .query_row("SELECT COUNT(*) FROM queue_items", [], |row| row.get(0))
            .expect("the test counts the queue's rows")
    }
}
