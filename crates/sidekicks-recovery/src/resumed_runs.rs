//! Settles the queue's pending sends against the resumed record, then compares each live run.
//! A halt owns the run until a person answers. Otherwise the provider's answer decides whether
//! to continue, end, or pause the run. An interrupted send that reached the provider is admitted
//! once, and a running turn receives any interrupts still owed from before the restart.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemState;
use sidekicks_contracts::run::state::RunState;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::record_reading::WrittenItems;
use sidekicks_provider::driver::session_control::{ProviderTurnAnswer, ResumedBinding};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_queue::delivery::{DeliveryError, QueueDelivery};
use sidekicks_queue::provider_session::resumed_runs::{ResumedRuns, ResumedRunsIngress};
use sidekicks_session::interventions::service::{InterventionError, InterventionService};
use sidekicks_session::interventions::store::run_at_version_statement;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord};
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_provider};
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_session::run::restart::ResumedRunMove;
use sidekicks_session::run::state_change::{RunStateChange, RunWriteCompanions, RunWriteError};
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};

use self::receipts::WaitingMessages;
use crate::divergence::{RecoveryDecisionError, RecoveryDecisions};

pub(crate) mod receipts;

/// The run, queue and recovery history statements the resumed runs share.
pub const RESUMED_RUNS_STATEMENT_CAPACITY: usize = 10;

/// What the resumed runs' finalize reads, writes and calls through.
pub struct ResumedRunsFinalizeDeps {
    /// Compares each resumed record, sharing the reads and engine with the finalize.
    pub decisions: Arc<RecoveryDecisions>,
    /// Admits confirmed messages and settles unreadable receipts.
    pub delivery: QueueDelivery,
    /// Restores pending user and limit interrupts on resumed runs.
    pub interventions: Arc<InterventionService>,
}

// The provider's answer and any messages to end as undelivered in the same write.
type SentSettle = (
    ProviderTurnAnswer,
    Option<(Vec<QueueItemRecord>, RunWriteCompanions)>,
);

/// Finalizes each run a session's resume named as the provider answered for it.
pub struct ResumedRunsFinalize {
    deps: ResumedRunsFinalizeDeps,
}

/// Why the runs a resume named were not all settled; what was settled before is kept.
#[derive(Debug, thiserror::Error)]
pub enum ResumedRunsFinalizeError {
    /// The session's record could not be compared with its provider's.
    #[error(transparent)]
    Compare(#[from] RecoveryDecisionError),
    /// SQLite refused a read of the session's live runs or its waiting messages.
    #[error("the session's runs or waiting messages could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run a read of the session's live runs or its waiting messages.
    #[error("the session's runs or waiting messages could not be read")]
    Pool(#[from] DatabaseReadError),
    /// A waiting message's admission or end was not recorded.
    #[error("a waiting message's outcome after the resume was not recorded")]
    Delivery(#[from] DeliveryError),
    /// A run could not be finalized.
    #[error("a run the resume named could not be finalized")]
    Run(#[from] RunEngineError),
    /// A pending stop must be restored before the provider can send queued work.
    #[error("reading a resumed run's pending interrupts failed")]
    Pending(#[from] InterventionError),
}

impl ResumedRunsFinalize {
    /// A finalize over `deps`.
    pub fn new(deps: ResumedRunsFinalizeDeps) -> Self {
        Self { deps }
    }

    /// Compares each live run before its new binding is recorded, excluding starts that have no
    /// binding yet. A deferred resume opens no conversation. Fails at the first refused read,
    /// finalize or delivery release.
    pub async fn finalize(
        &self,
        driver: &dyn ProviderDriver,
        resumed: ResumedRuns,
    ) -> Result<(), ResumedRunsFinalizeError> {
        let session_id = resumed.session_id;
        let live_runs = self
            .deps
            .decisions
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ResumedRunsFinalizeError>(
                    RunStateReader::new(reader).list_live_runs(Some(&session_id))?,
                )
            })
            .await?;
        let being_opened = self.read_unbound_runs_being_opened(&resumed).await?;
        let mut written = WrittenItems::default();
        let binding = resumed.binding_id.map(|binding_id| ResumedBinding {
            session_id,
            binding_id,
        });
        for answer in resumed.runs {
            let Some(live_run) = live_runs.iter().find(|live| live.run_id == answer.run_id) else {
                continue;
            };
            // The lead's process cannot settle a bridge, a workflow step, or their helpers.
            if live_run.independent_owner.is_some() || being_opened.contains(&answer.run_id) {
                continue;
            }
            if binding.is_none() && self.deps.decisions.refresh_halt(live_run).await? {
                continue;
            }
            // A run still queued never ran a conversation, so no message went into it.
            let (turn, unread) = if live_run.is_lead() && live_run.run.state != RunState::Queued {
                self.settle_sent(driver, live_run, answer.turn).await?
            } else {
                (answer.turn, None)
            };
            if let Some(binding) = &binding
                && unread.is_none()
                && live_run.run.state != RunState::Queued
                && self
                    .deps
                    .decisions
                    .reconcile(driver, binding, live_run, &turn, &mut written)
                    .await?
            {
                continue;
            }
            let (unread_items, companions) = unread.unwrap_or_default();
            let finalized = self
                .deps
                .decisions
                .engine
                .finalize_resumed_run(live_run, live_run.run.state, turn, companions, None)
                .await?;
            if !unread_items.is_empty() {
                if finalized.is_written {
                    // The finalize's write carried their ends.
                    self.deps.delivery.settle_ended(&unread_items);
                } else {
                    self.deps
                        .delivery
                        .fail_unread_after_restart(&unread_items)
                        .await?;
                }
            }
            if finalized.resumed_move == ResumedRunMove::Running {
                self.deps
                    .interventions
                    .hand_pending_interrupts_again(session_id, live_run.run_id)
                    .await?;
            }
        }
        if let Some(binding) = binding {
            driver
                .release_resumed_deliveries(binding, written)
                .await
                .map_err(RecoveryDecisionError::from)?;
        }
        Ok(())
    }

    // Read after the live runs. A start marks its run before writing `starting`.
    // Only those starts still awaiting a binding need to skip settlement.
    async fn read_unbound_runs_being_opened(
        &self,
        resumed: &ResumedRuns,
    ) -> Result<Vec<RunId>, ResumedRunsFinalizeError> {
        let being_opened: Vec<RunId> = resumed
            .runs
            .iter()
            .map(|answer| answer.run_id)
            .filter(|run_id| self.deps.decisions.engine.is_start_in_flight(*run_id))
            .collect();
        if being_opened.is_empty() {
            return Ok(Vec::new());
        }
        self.deps
            .decisions
            .reads
            .read(ReadLength::Short, move |reader| {
                let mut unbound = Vec::new();
                for run_id in being_opened {
                    if read_run_provider(reader, &run_id)?.is_none() {
                        unbound.push(run_id);
                    }
                }
                Ok::<_, ResumedRunsFinalizeError>(unbound)
            })
            .await
    }

    // Admit confirmed writes and fail only unreadable messages before completing the run.
    async fn settle_sent(
        &self,
        driver: &dyn ProviderDriver,
        live: &LiveRun,
        answered: ProviderTurnAnswer,
    ) -> Result<SentSettle, ResumedRunsFinalizeError> {
        let (session_id, run_id) = (live.run.session_id, live.run_id);
        let delivery = &self.deps.delivery;
        let reads = &self.deps.decisions.reads;
        let waiting = reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let queue = QueueItemReader::new(&snapshot);
                let mut waiting = queue.list(&session_id, None, Some(QueueItemState::Queued))?;
                // Live reattachment can bypass startup's check of dispatched relays.
                for item in queue.public_waiting_for_run(&run_id)? {
                    if item.session_id == session_id
                        && item.goes_to_lead()
                        && queue.relay_needs_receipt(&item)?
                    {
                        waiting.push(item);
                    }
                }
                Ok::<_, ResumedRunsFinalizeError>(waiting)
            })
            .await?;
        let held = delivery.held_continue_messages(session_id);
        let Some(messages) = WaitingMessages::of(&held, live, &waiting) else {
            return Ok((answered, None));
        };
        let receipts = messages.read(reads, driver, Some(delivery)).await;
        delivery
            .admit_taken_after_restart(run_id, &receipts.taken)
            .await?;
        if receipts.unreadable.is_empty() {
            return Ok((answered, None));
        }
        let (items, companions) = delivery
            .read_unread_ends(run_id, &receipts.unreadable)
            .await?;
        if items.iter().any(|item| item.body.as_message().is_some()) {
            return Ok((ProviderTurnAnswer::Gone, Some((items, companions))));
        }
        // A failed lookup of a plan message says nothing about the live turn. End only those
        // items before the turn can finish and hand its leftovers to another run.
        if !items.is_empty() {
            delivery.fail_unread_after_restart(&items).await?;
        }
        Ok((answered, None))
    }
}

impl ResumedRunsIngress for ResumedRunsFinalize {
    fn return_history<'read>(
        &'read self,
        session_id: sidekicks_contracts::session::id::SessionId,
        leg: &'read sidekicks_provider::runtime_binding::store::RuntimeBinding,
        driver: Arc<dyn ProviderDriver>,
    ) -> BoxFuture<'read, sidekicks_contracts::session::ownership::ConversationWriter> {
        Box::pin(async move {
            self.deps
                .decisions
                .return_history(session_id, leg, driver)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        %session_id,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not return to the saved conversation"
                    );
                    sidekicks_contracts::session::ownership::ConversationWriter::HistoryUnavailable
                })
        })
    }

    fn take_resumed_runs(
        &self,
        driver: Arc<dyn ProviderDriver>,
        resumed: ResumedRuns,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.finalize(driver.as_ref(), resumed)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }

    fn continue_answered_runs(
        &self,
        runs: Vec<(RunId, RunState, i64)>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let engine = &self.deps.decisions.engine;
            for (run_id, waiting, version) in runs {
                let change = RunStateChange {
                    expected_state: Some(waiting),
                    ..RunStateChange::new(
                        run_id,
                        RunStateEntry::Running {
                            execution_posture: None,
                        },
                    )
                };
                // The swap advances the version before this guard runs in the same write.
                let mut companions = RunWriteCompanions::default();
                companions
                    .statements
                    .push(run_at_version_statement(&run_id, version + 1));
                match engine.transition(change, companions).await {
                    Ok(_)
                    | Err(
                        RunEngineError::Refused(RunRefusal::InvalidTransition { .. })
                        | RunEngineError::Change(RunWriteError::CompanionRefused {
                            companion_index: 0,
                            ..
                        }),
                    ) => {}
                    Err(failure) => return Err(failure.into()),
                }
            }
            Ok(())
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures::FutureExt as _;
    use rstest::rstest;
    use serde_json::json;
    use sidekicks_contracts::approval::ApprovalRequestId;
    use sidekicks_contracts::event::session::SessionEvent;
    use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::run::queue::{
        QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason,
    };
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
    use sidekicks_provider::driver::error_causes::session_process_unavailable;
    use sidekicks_provider::driver::message_handing::{
        HandMoment, MessageHanding, NextTurnHandMoment, PlanHandMoment,
    };
    use sidekicks_provider::driver::registry::test_provider;
    use sidekicks_provider::driver::run_control::{
        ApplyInterventionParams, ApplyInterventionResponse, InterventionResultStatus, TakenMessages,
    };
    use sidekicks_provider::driver::session_control::{ProviderTurnAnswer, ResumedRunAnswer};
    use sidekicks_provider::driver::test_registry::{
        bind_run_to_first_provider, first_provider, registry_of_first_provider,
    };
    use sidekicks_queue::delivery::QueueDelivery;
    use sidekicks_queue::delivery::test_fixture::{hand_waiting_messages, test_delivery};
    use sidekicks_queue::provider_session::ProviderSessions;
    use sidekicks_queue::provider_session::resumed_runs::ResumedRuns;
    use sidekicks_queue::provider_session::test_opening::{
        OrphanedAnswersStandIn, test_provider_sessions,
    };
    use sidekicks_session::agents::schema::{
        insert_test_agent_row, schema_parts as agents_schema_parts,
    };
    use sidekicks_session::checkpoints::schema::schema_parts as checkpoint_schema_parts;
    use sidekicks_session::interventions::service::INTERVENTION_SERVICE_STATEMENT_CAPACITY;
    use sidekicks_session::interventions::service::test_fixture::test_intervention_service;
    use sidekicks_session::questions::schema::schema_parts;
    use sidekicks_session::queue_store::{QueueItemReader, RecordedQueueItemState};
    use sidekicks_session::run::engine::test_fixture::{
        append, held_driver, insert_run, stored_run_state, test_engine, turn_start,
    };
    use sidekicks_session::run::start_request::RunStartRequest;
    use sidekicks_std::port_registration::PortRegistration;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, insert_lead, test_run_id, test_session_id,
    };
    use sidekicks_store::events::log_service::test_fixture::{TestLog, open_log};

    use super::{RESUMED_RUNS_STATEMENT_CAPACITY, ResumedRunsFinalize, ResumedRunsFinalizeDeps};
    use crate::test_pass::queue_message;

    /// The statements the delivery's read pool prepares: its reads, its recorder's and its provider
    /// sessions'.
    const DELIVERY_STATEMENT_CAPACITY: usize = 8;

    /// A provider that takes a message at once.
    const HANDS_AT_ONCE: MessageHanding = MessageHanding {
        hands_at: HandMoment::AtOnce,
        hands_plan_at: PlanHandMoment::AtTurnEnd,
        can_withdraw: true,
        kept_by_process: false,
        reads_priority_message: false,
        hands_next_turn_at: NextTurnHandMoment::AtTurnEnd,
    };

    /// What the provider's record of the run's conversation answers a lookup of the session's
    /// waiting messages.
    #[derive(Clone, Copy, Debug)]
    enum Record {
        /// It holds every message asked about.
        Holds,
        /// It holds none of them.
        Lacks,
        /// It could not be read.
        Unreadable,
    }

    /// A test session over its own database and log, the resumed runs' finalize and the queue's
    /// delivery built over it, each run's driver `driver` on the table's first provider, which
    /// also resumed the session.
    struct Fixture {
        database: TestDatabase,
        log: TestLog,
        session_id: SessionId,
        driver: Arc<dyn ProviderDriver>,
        finalize: ResumedRunsFinalize,
        delivery: QueueDelivery,
        // Held so the delivery opens a paused run's session through them.
        _provider_sessions: Arc<ProviderSessions>,
        _home: tempfile::TempDir,
    }

    async fn fixture(mut driver: MockProviderDriver) -> Fixture {
        crate::test_pass::expect_agreement(&mut driver);
        let database = TestDatabase::new(
            schema_parts()
                .with_parts(checkpoint_schema_parts())
                .with_parts(agents_schema_parts())
                .with_parts(sidekicks_session::agent_tree::schema::schema_parts()),
        );
        let log = open_log(&database, None).await;
        let home = tempfile::tempdir().expect("the test makes a home folder");
        let engine = test_engine(&database, Arc::clone(&log.service), home.path());
        let session_id = test_session_id();
        insert_session_row(&database.reader(), session_id.text().as_str(), None, None);
        // The lead and its row, which an opening reads the provider it opens on from.
        let lead_id = insert_lead(&database, session_id, first_provider().as_str());
        insert_test_agent_row(
            &database.reader(),
            &session_id,
            &lead_id,
            first_provider().as_str(),
        );
        let driver: Arc<dyn ProviderDriver> = Arc::new(driver);
        let providers = Arc::new(registry_of_first_provider(Arc::clone(&driver)));
        let delivery_reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            DELIVERY_STATEMENT_CAPACITY,
        ));
        // The tests hand each resume's runs to the finalize themselves.
        let provider_sessions = test_provider_sessions(
            home.path(),
            Arc::clone(&delivery_reads),
            (&log.service, &log.writer),
            Arc::clone(&providers),
            engine.test_execution_postures(),
            Arc::new(PortRegistration::new("resumed runs")),
            Arc::new(OrphanedAnswersStandIn::<ApprovalRequestId>::default()),
        );
        let delivery = test_delivery(
            delivery_reads,
            Arc::clone(&log.service),
            Arc::clone(&log.writer),
            Arc::clone(&providers),
            &provider_sessions,
        );
        let interventions = test_intervention_service(
            Arc::new(DatabaseReadPool::new(
                database.path(),
                INTERVENTION_SERVICE_STATEMENT_CAPACITY,
            )),
            &engine,
            Arc::clone(&providers),
        );
        let finalize = ResumedRunsFinalize::new(ResumedRunsFinalizeDeps {
            decisions: Arc::new(crate::divergence::RecoveryDecisions::new(
                Arc::new(DatabaseReadPool::new(
                    database.path(),
                    RESUMED_RUNS_STATEMENT_CAPACITY,
                )),
                engine,
                Arc::new(
                    sidekicks_store::events::session::appender::SessionEventAppender::new(
                        Arc::clone(&log.service),
                        sidekicks_store::events::session::version::SESSION_EVENT_VERSION.clone(),
                    ),
                ),
                Arc::new(crate::status::RecoveryStatusTracker::new()),
                std::sync::Weak::new(),
                std::sync::Weak::new(),
            )),
            delivery: delivery.clone(),
            interventions,
        });
        Fixture {
            database,
            log,
            session_id,
            driver,
            finalize,
            delivery,
            _provider_sessions: provider_sessions,
            _home: home,
        }
    }

    impl Fixture {
        /// Stores `run_id` running in the session with its first turn open.
        async fn insert_running_turn(&self, run_id: RunId) {
            insert_run(&self.database, self.session_id, run_id, "running");
            let started: SessionEvent = serde_json::from_value(json!({
                "type": "agent.turn.started",
                "payload": {
                    "sessionId": self.session_id,
                    "runId": run_id,
                    "runVersion": 1,
                    "turnNumber": 1,
                },
            }))
            .expect("the test's turn start reads as an event");
            append(
                self.finalize.deps.decisions.engine.as_ref(),
                self.session_id,
                &started,
            )
            .await;
        }

        fn item_state(&self, item_id: QueueItemId) -> RecordedQueueItemState {
            QueueItemReader::new(&self.database.reader())
                .get(&item_id)
                .expect("the test reads its message")
                .expect("the test's message is stored")
                .state
        }

        /// The trigger of `run_id`'s interrupted end.
        fn interrupted_trigger(&self, run_id: RunId) -> String {
            self.database
                .reader()
                .query_row(
                    "SELECT json_extract(payload, '$.trigger') FROM session_events
                      WHERE run_id = ?1 AND type = 'agent.run.interrupted'",
                    [run_id.text().as_str()],
                    |row| row.get(0),
                )
                .expect("the run's interrupted end reads")
        }
    }

    // The events of `run_id` in the log, by type, in log order.
    fn event_types(database: &TestDatabase, run_id: RunId) -> Vec<String> {
        database
            .reader()
            .prepare("SELECT type FROM session_events WHERE run_id = ?1 ORDER BY sequence")
            .expect("the test reads the log")
            .query_map([run_id.text().as_str()], |row| row.get(0))
            .expect("the log reads")
            .collect::<Result<_, _>>()
            .expect("each event reads")
    }

    // Each run the answer names is finalized from its own answer: a running run whose turn is gone
    // ends `interrupted` by `daemonRestart`, one whose turn still runs stays `running`, a named run
    // the session no longer holds live is skipped, and a live run the answer leaves out is
    // untouched. A lead the daemon's stop or crash left `starting` before its binding was written,
    // with its message still waiting, is settled through the driver that resumed the session, never
    // its own binding: that driver's record is read once, holds nothing of it, and the lead ends
    // as gone, its message left waiting. A lead a start in this daemon is opening, its driver held
    // with no binding yet, is left to that start: its record is not read and it stays `starting`.
    // Killed by the finalize handed a fixed `Gone` (the still-running run ends), by a named run
    // that has ended failing the whole ingress, by an unnamed run finalized, by the finalize
    // reading the unbound lead's binding (no binding fails the whole resume), by its record left
    // unread, by its message ended or admitted, and by the run being opened settled as gone (it
    // ends `interrupted` and its start's `running` write is refused).
    #[tokio::test]
    async fn each_named_run_is_finalized_from_its_own_answer() {
        let mut driver = MockProviderDriver::new();
        let records_read = Arc::new(Mutex::new(Vec::new()));
        {
            let records_read = Arc::clone(&records_read);
            driver
                .expect_find_taken_messages()
                .returning(move |params| {
                    records_read
                        .lock()
                        .expect("the reads are writable")
                        .push(params.run_id.expect("recovery names the resumed run"));
                    async { Ok(TakenMessages::default()) }.boxed()
                });
        }
        let fixture = fixture(driver).await;
        let (gone, still_running, unnamed, ended, unbound, opening) = (
            test_run_id(),
            test_run_id(),
            test_run_id(),
            test_run_id(),
            test_run_id(),
            test_run_id(),
        );
        for run_id in [gone, still_running, unnamed] {
            fixture.insert_running_turn(run_id).await;
        }
        insert_run(&fixture.database, fixture.session_id, unbound, "starting");
        let unbound_item = queue_message(&fixture.log.writer, fixture.session_id, unbound).await;
        insert_run(&fixture.database, fixture.session_id, opening, "queued");
        let (start_driver, opening_has_begun, release_opening) = held_driver();
        let start = fixture
            .finalize
            .deps
            .decisions
            .engine
            .start_run(RunStartRequest {
                turn: turn_start(opening, start_driver),
                opening_words: None,
                provider: test_provider(),
                output_speed: None,
                running_companions: None,
            });
        let answer = |run_id, turn| ResumedRunAnswer { run_id, turn };

        // The finalize runs while the start's driver is opening the run, as a wake's resume does.
        let finalize_while_opening = async {
            opening_has_begun
                .await
                .expect("the start reaches its driver");
            fixture
                .finalize
                .finalize(
                    fixture.driver.as_ref(),
                    ResumedRuns {
                        binding_id: Some(
                            RuntimeBindingId::new("resumed".to_owned()).expect("a binding"),
                        ),
                        session_id: fixture.session_id,
                        runs: vec![
                            answer(ended, ProviderTurnAnswer::Gone),
                            answer(unbound, ProviderTurnAnswer::Gone),
                            answer(opening, ProviderTurnAnswer::Gone),
                            answer(gone, ProviderTurnAnswer::Gone),
                            answer(still_running, ProviderTurnAnswer::StillRunning),
                        ],
                    },
                )
                .await
                .expect("the named runs are finalized with no binding read");
            let opening_state = stored_run_state(&fixture.database, &opening).0;
            release_opening
                .send(())
                .expect("the start still waits in its driver");
            opening_state
        };
        let (opened, opening_state) = tokio::join!(Box::pin(start), finalize_while_opening);

        assert_eq!(opening_state, "starting", "left to its start");
        opened.expect("the start writes the run it opened running");
        let reads = records_read.lock().expect("the reads are readable");
        assert!(!reads.contains(&opening), "its record is not read");
        let unbound_reads = reads.iter().filter(|run_id| **run_id == unbound).count();
        assert_eq!(unbound_reads, 1, "the unbound lead's record is read once");
        for ended_by_restart in [gone, unbound] {
            assert_eq!(
                stored_run_state(&fixture.database, &ended_by_restart).0,
                "interrupted"
            );
            assert_eq!(
                fixture.interrupted_trigger(ended_by_restart),
                "daemonRestart"
            );
        }
        assert_eq!(
            fixture.item_state(unbound_item),
            RecordedQueueItemState::Queued,
            "a message never handed waits"
        );
        for left in [still_running, unnamed] {
            assert_eq!(
                stored_run_state(&fixture.database, &left),
                ("running".to_owned(), 1)
            );
            assert_eq!(event_types(&fixture.database, left), ["agent.turn.started"]);
        }
    }

    // A message handed before the restart is settled by the resumed run's own record, whatever
    // the provider answered for the turn: one the record holds is admitted into the run and the
    // queue's next hand sends it no second time, even where the turn is gone; one it lacks still
    // waits and goes once more under its own id; an unreadable record ends it not delivered and
    // the run `interrupted` by `daemonRestart` though the provider answered the turn running.
    // Killed by the lookup skipped (a held message waits and is sent again), by the lookup skipped
    // for a gone turn, by a missing message marked taken (no second send), and by an unreadable
    // record ignored (the message waits, the run runs).
    #[rstest]
    #[case::held(
        ProviderTurnAnswer::StillRunning,
        Record::Holds,
        RecordedQueueItemState::Admitted,
        "running",
        false
    )]
    #[case::lacked(
        ProviderTurnAnswer::StillRunning,
        Record::Lacks,
        RecordedQueueItemState::Queued,
        "running",
        true
    )]
    #[case::unreadable(
        ProviderTurnAnswer::StillRunning,
        Record::Unreadable,
        RecordedQueueItemState::NotDelivered {
            reason: QueueItemNotDeliveredReason::Failed {
                cause: QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
                provider_failure_detail: None,
            },
        },
        "interrupted",
        false
    )]
    #[case::held_with_the_turn_gone(
        ProviderTurnAnswer::Gone,
        Record::Holds,
        RecordedQueueItemState::Admitted,
        "interrupted",
        false
    )]
    #[tokio::test]
    async fn a_waiting_message_is_settled_by_the_resumed_runs_record(
        #[case] turn: ProviderTurnAnswer,
        #[case] record: Record,
        #[case] settled_as: RecordedQueueItemState,
        #[case] run_state: &str,
        #[case] is_sent_again: bool,
    ) {
        let mut driver = MockProviderDriver::new();
        driver.expect_message_handing().return_const(HANDS_AT_ONCE);
        driver
            .expect_find_taken_messages()
            .times(1)
            .returning(move |params| {
                let found = match record {
                    Record::Holds => Ok(TakenMessages {
                        taken: params.message_ids,
                        ..TakenMessages::default()
                    }),
                    Record::Lacks => Ok(TakenMessages::default()),
                    Record::Unreadable => Err(DriverError::from(session_process_unavailable(
                        params.session_id,
                    ))),
                };
                async move { found }.boxed()
            });
        let steered = Arc::new(Mutex::new(Vec::new()));
        {
            let steered = Arc::clone(&steered);
            driver.expect_apply_intervention().returning(move |params| {
                if let ApplyInterventionParams::Steer {
                    client_idempotency_key,
                    ..
                } = params
                {
                    steered
                        .lock()
                        .expect("the steers are writable")
                        .push(client_idempotency_key);
                }
                async {
                    Ok(ApplyInterventionResponse {
                        status: InterventionResultStatus::Applied,
                        fallback_action: None,
                        canceled: Vec::new(),
                    })
                }
                .boxed()
            });
        }
        let fixture = fixture(driver).await;
        let run_id = test_run_id();
        fixture.insert_running_turn(run_id).await;
        let binding = bind_run_to_first_provider(&fixture.database, run_id);
        let item_id = queue_message(&fixture.log.writer, fixture.session_id, run_id).await;

        fixture
            .finalize
            .finalize(
                fixture.driver.as_ref(),
                ResumedRuns {
                    binding_id: Some(binding),
                    session_id: fixture.session_id,
                    runs: vec![ResumedRunAnswer { run_id, turn }],
                },
            )
            .await
            .expect("the resumed run is settled");
        hand_waiting_messages(&fixture.delivery, fixture.session_id, run_id)
            .await
            .expect("the waiting messages are handed");

        assert_eq!(fixture.item_state(item_id), settled_as);
        assert_eq!(stored_run_state(&fixture.database, &run_id).0, run_state);
        if run_state == "interrupted" {
            assert_eq!(fixture.interrupted_trigger(run_id), "daemonRestart");
        }
        let sent_again: &[QueueItemId] = if is_sent_again { &[item_id] } else { &[] };
        assert_eq!(
            *steered.lock().expect("the steers are readable"),
            sent_again
        );
    }

    // An unreadable record ends the messages waiting for the run not delivered once, in the run's
    // own write where the finalize writes one: a running lead's gone turn ends it, a pausing lead
    // reaches `paused`, and a paused lead, which the finalize leaves as it is, has them written
    // alone. Killed by the companions dropped (the message left waiting) and by them written twice
    // (the second write refused, or a second end recorded).
    #[rstest]
    #[case::a_gone_run("running", "interrupted")]
    #[case::a_pausing_lead("pausing", "paused")]
    #[case::a_left_run("paused", "paused")]
    #[tokio::test]
    async fn an_unreadable_record_ends_its_waiting_messages_in_the_runs_write(
        #[case] stored_as: &str,
        #[case] settled_as: &str,
    ) {
        let mut driver = MockProviderDriver::new();
        driver.expect_message_handing().return_const(HANDS_AT_ONCE);
        driver
            .expect_find_taken_messages()
            .times(1)
            .returning(|params| {
                let unreadable = Err(DriverError::from(session_process_unavailable(
                    params.session_id,
                )));
                async move { unreadable }.boxed()
            });
        let fixture = fixture(driver).await;
        let run_id = test_run_id();
        fixture.insert_running_turn(run_id).await;
        fixture
            .database
            .reader()
            .execute(
                "UPDATE runs SET state = ?2 WHERE run_id = ?1",
                [run_id.text().as_str(), stored_as],
            )
            .expect("the test stores the run's state");
        let binding = bind_run_to_first_provider(&fixture.database, run_id);
        let item_id = queue_message(&fixture.log.writer, fixture.session_id, run_id).await;

        fixture
            .finalize
            .finalize(
                fixture.driver.as_ref(),
                ResumedRuns {
                    binding_id: Some(binding),
                    session_id: fixture.session_id,
                    runs: vec![ResumedRunAnswer {
                        run_id,
                        turn: ProviderTurnAnswer::StillRunning,
                    }],
                },
            )
            .await
            .expect("the resumed run is settled");

        assert_eq!(
            fixture.item_state(item_id),
            RecordedQueueItemState::NotDelivered {
                reason: QueueItemNotDeliveredReason::Failed {
                    cause: QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
                    provider_failure_detail: None,
                },
            }
        );
        let not_delivered_ends: i64 = fixture
            .database
            .reader()
            .query_row(
                "SELECT count(*) FROM session_events
                  WHERE type = 'agent.queueItem.notDelivered'
                    AND json_extract(payload, '$.queueItemId') = ?1",
                [item_id.text().as_str()],
                |row| row.get(0),
            )
            .expect("the test reads the message's ends");
        assert_eq!(not_delivered_ends, 1);
        assert_eq!(stored_run_state(&fixture.database, &run_id).0, settled_as);
    }
}
