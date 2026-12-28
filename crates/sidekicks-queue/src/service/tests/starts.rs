//! A run's start waits for its session's process to settle before its binding is opened: within
//! the delivery timeout, and on the leg the process settled on; a send on a provider no driver
//! answers starts nothing and posts the session's `providerMissing` notice, unless the session is
//! closed; a turn the daemon starts on a session not yet opened opens its process for its own run,
//! admitted on the session's bound account; and a turn the provider starts by itself gets its run
//! beside a lead run queued behind the turn that ended, in either order.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt as _;
use futures::future;
use rstest::rstest;
use rusqlite::params;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemDeliveryFailureCause, QueueItemNotDeliveredReason};
use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::run_control::DaemonTurnBindingResolver as _;
use sidekicks_provider::driver::test_registry::first_provider;
use sidekicks_provider::port::run_host::{DaemonTurnHeld, RunHost, RunHostError};
use sidekicks_provider::run::start_request::{DaemonTurnStartRequest, DriverStep};
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::store::{RuntimeBindingRelaunch, RuntimeBindingStore};
use sidekicks_provider::runtime_binding::test_store::{spawned_build, test_provider_account_id};
use sidekicks_session::queue_store::RecordedQueueItemState;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio::time::timeout;

use super::{DriverCalls, Fixture, READ_STATEMENT_CAPACITY, WAIT, fixture, recording_driver};
use crate::admission::QUEUE_DELIVERY_TIMEOUT;
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::provider_session::test_opening::read_provider_missing_notices;

// A process that never settles fails the start once the delivery timeout passed: the driver is
// never handed the run, the run fails as a provider failure carrying none of the daemon's words as
// the provider's, its message reads not delivered and its place at the gate is given back. Killed
// by a settle waited on with no bound, and by the daemon's or the timer's words in the run's end.
// The clock is paused only to step past the bound, as the store's writes run on threads of their
// own.
#[tokio::test]
async fn a_process_that_never_settles_fails_the_start_after_the_delivery_timeout() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    // Held and never released: the session's process stays on its way back.
    let never_settled = calls.settle_pause.arm();

    let item_id = fixture.send().await.expect("the send is saved");
    timeout(WAIT, never_settled.reached)
        .await
        .expect("the start settles the process")
        .expect("the settle reports its arrival");
    tokio::time::pause();
    tokio::time::advance(QUEUE_DELIVERY_TIMEOUT).await;
    tokio::time::resume();
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the start ends at the delivery timeout");

    assert!(calls.starts().is_empty(), "{:?}", calls.starts());
    let item = fixture.stored_item(item_id);
    assert_eq!(
        item.state,
        RecordedQueueItemState::NotDelivered {
            reason: QueueItemNotDeliveredReason::Failed {
                cause: QueueItemDeliveryFailureCause::StartFailed,
                provider_failure_detail: None,
            }
        }
    );
    let run_id = item.target_run_id.expect("the message names its run");
    assert_eq!(fixture.run_state(run_id), "failed");
    assert!(!fixture.queue.admission.is_admitting(run_id));
    let ends: Vec<String> = fixture
        .database
        .reader()
        .prepare("SELECT payload FROM session_events WHERE type = 'agent.run.failed'")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()
        })
        .expect("the test reads the run's end");
    let [end] = ends.as_slice() else {
        panic!("the run ends failed once: {ends:?}");
    };
    assert!(
        end.contains(r#""failureCategory":"providerFailure""#),
        "{end}"
    );
    assert!(
        !end.contains("providerFailureDetail"),
        "the provider said nothing, so the end carries no words as its own: {end}"
    );
}

// A run admitted while its session's process is coming back is bound on the leg the process came
// back on: the relaunch recorded during the settle is the leg the run's binding copies. Killed by
// opening the run's binding before the settle, which copies the leg the process left.
#[tokio::test]
async fn a_run_admitted_during_a_relaunch_is_bound_on_the_relaunched_leg() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    fixture.send().await.expect("the send is saved");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the first run starts");
    let [(first_run_id, _)] = calls.starts()[..] else {
        panic!("one run started: {:?}", calls.starts());
    };
    fixture.set_run_state(first_run_id, "completed");

    let settle = calls.settle_pause.arm();
    let item_id = fixture.send().await.expect("the send is saved");
    timeout(WAIT, settle.reached)
        .await
        .expect("the second start settles the process")
        .expect("the settle reports its arrival");
    let bindings = RuntimeBindingStore::new(
        Arc::new(DatabaseReadPool::new(
            fixture.database.path(),
            READ_STATEMENT_CAPACITY,
        )),
        Arc::clone(&fixture.log.writer),
    );
    bindings
        .record_relaunch(&RuntimeBindingRelaunch {
            returning_payer: None,
            live_route: LiveRoutePatch::default(),
            predecessor_id: fixture.run_binding_id(first_run_id),
            binding_id: RuntimeBindingId::new(mint_uuid_v7().to_string())
                .expect("a UUID is a binding id"),
            resume_handle: "conversation-relaunched".to_owned(),
            spawned_version: spawned_build("1.0.1", "/opt/provider/bin"),
            left_conversations: Vec::new(),
        })
        .await
        .expect("the relaunch is recorded");
    settle.release.send(()).expect("the settle waits");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the second run starts");

    let second_run_id = fixture
        .stored_item(item_id)
        .target_run_id
        .expect("the message names its run");
    assert_eq!(calls.starts().len(), 2, "{:?}", calls.starts());
    assert_eq!(
        fixture.run_resume_handle(second_run_id),
        "conversation-relaunched"
    );
}

// A send to a session whose lead runs on a provider no driver answers is refused
// `provider.notFound` once one `providerMissing` notice naming that provider is posted, and starts
// nothing. Killed by the admission refusing without posting, and by the notice posted twice.
#[tokio::test]
async fn a_send_on_a_provider_with_no_driver_posts_one_notice_and_is_refused() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    fixture
        .database
        .reader()
        .execute(
            "UPDATE session_events
                SET payload = json_set(payload, '$.mainAgent.binding.providerName', 'unregistered')
              WHERE type = 'session.created'",
            [],
        )
        .expect("the lead moves to a provider no driver answers");

    let sent = timeout(WAIT, fixture.send())
        .await
        .expect("the send answers");
    fixture.queue.stop().await;

    assert!(
        matches!(
            &sent,
            Err(QueueError::ProviderSession(ProviderSessionError::Provider(refusal)))
                if refusal.code == RefusalCode::ProviderNotFound
        ),
        "{sent:?}"
    );
    assert_eq!(
        read_provider_missing_notices(&fixture.database.reader()),
        vec![SessionNotice::ProviderMissing {
            session_id: fixture.session_id,
            provider: ProviderId::new("unregistered".to_owned()).expect("a provider id"),
            place: None,
        }]
    );
    assert_eq!(calls.starts(), Vec::new());
}

// A turn the daemon starts on a session with no process is admitted against the account the
// session is bound to, at the posture its process opens at on that account. Killed by admitting it
// against the provider's current account instead.
#[tokio::test]
async fn a_daemon_turn_is_admitted_on_the_sessions_bound_account() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let bound = ProviderAccountId::new("account-bound".to_owned()).expect("a test account id");
    fixture
        .database
        .reader()
        .execute(
            "UPDATE session_events
                SET payload = json_set(payload, '$.mainAgent.binding.providerAccountId', ?1)
              WHERE type = 'session.created'",
            [bound.as_str()],
        )
        .expect("the lead is bound to an account other than the current one");

    let admission = fixture
        .queue
        .admission()
        .admit_daemon_turn(fixture.session_id, first_provider())
        .await
        .expect("the turn is admitted");

    let posture = fixture
        .queue
        .provider_sessions
        .read_execution_posture(fixture.session_id, bound.clone(), None)
        .await
        .expect("the posture reads");
    assert_eq!(admission.admitted_provider_account_id, bound);
    assert_eq!(admission.execution_posture, posture);
}

/// What comes first at the end of a turn with a lead run queued behind it.
#[derive(Clone, Copy, Debug)]
enum FirstAtTurnEnd {
    /// A turn the provider started by itself, before the queued run's start.
    ProviderTurn,
    /// The queued run's start, which reaches the provider first.
    QueueStart,
    /// A turn the provider started while the queued run's start waits on the driver.
    ProviderTurnDuringStart,
}

// A turn the provider starts by itself at the end of a turn, with a message waiting for the lead
// run queued behind that turn, gets its run and its rows: the queued run gives it the turn, ends
// stopped `turnTaken` with nothing marked not delivered, and its message goes into the provider's
// turn, as the provider alone would take it. The queue's start that reaches the provider first
// runs, the provider's turn refused only while that run holds the turn and opened once it ends.
// Killed by the provider run's insert counting a queued run, which refuses it, by a queued run
// that starts anyway, and by a start the driver refused for the provider's turn ending failed with
// its message not delivered.
#[rstest]
#[case::provider_turn(FirstAtTurnEnd::ProviderTurn)]
#[case::queue_start(FirstAtTurnEnd::QueueStart)]
#[case::provider_turn_during_start(FirstAtTurnEnd::ProviderTurnDuringStart)]
#[tokio::test]
async fn a_turn_the_provider_starts_beside_a_queued_run_gets_its_run(
    #[case] first: FirstAtTurnEnd,
) {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    // The turn that ended left the session's process open and a message waiting for the lead run
    // queued behind it.
    let ended_run_id = fixture.insert_run("running").await;
    fixture.set_run_state(ended_run_id, "completed");
    let queued_run_id = fixture.insert_run("queued").await;
    let item_id = fixture.queue_message(queued_run_id).await;

    let (provider_run_id, queued_run_moves) = match first {
        FirstAtTurnEnd::ProviderTurn => {
            let provider_run_id = fixture
                .open_provider_turn()
                .await
                .expect("the provider's turn opens beside the queued run");
            fixture.reconcile().await;
            (
                provider_run_id,
                vec!["agent.run.queued", "agent.run.stopped:turnTaken"],
            )
        }
        FirstAtTurnEnd::QueueStart => {
            fixture.reconcile().await;
            timeout(WAIT, fixture.queue.stop())
                .await
                .expect("the queued run's start settles");
            let held = fixture
                .open_provider_turn()
                .await
                .expect_err("the provider's turn waits while the queued run holds the turn");
            assert!(held.downcast_ref::<DaemonTurnHeld>().is_some(), "{held:?}");
            fixture.set_run_state(queued_run_id, "completed");
            let provider_run_id = fixture
                .open_provider_turn()
                .await
                .expect("the provider's turn opens once the run before it ended");
            (
                provider_run_id,
                vec![
                    "agent.run.queued",
                    "agent.run.starting",
                    "agent.run.running",
                ],
            )
        }
        FirstAtTurnEnd::ProviderTurnDuringStart => {
            let start = calls.start_pause.arm();
            fixture.reconcile().await;
            timeout(WAIT, start.reached)
                .await
                .expect("the queued run's start reaches the driver")
                .expect("the start waits");
            calls.is_turn_in_flight.store(true, Ordering::SeqCst);
            let provider_run_id = fixture
                .open_provider_turn()
                .await
                .expect("the provider's turn opens beside the starting run");
            start.release.send(()).expect("the start waits");
            (
                provider_run_id,
                vec![
                    "agent.run.queued",
                    "agent.run.starting",
                    "agent.run.stopped:turnTaken",
                ],
            )
        }
    };
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the queue settles");

    assert_eq!(fixture.run_state(provider_run_id), "running");
    assert_eq!(fixture.run_moves(queued_run_id), queued_run_moves);
    let item = fixture.stored_item(item_id);
    if let FirstAtTurnEnd::QueueStart = first {
        assert_eq!(calls.starts(), [(queued_run_id, item_id)]);
        assert_eq!(item.state, RecordedQueueItemState::Admitted);
        return;
    }
    assert!(calls.starts().is_empty(), "{:?}", calls.starts());
    assert_eq!(item.target_run_id, Some(provider_run_id));
    assert!(
        !matches!(item.state, RecordedQueueItemState::NotDelivered { .. }),
        "{:?}",
        item.state
    );
    assert_eq!(calls.steers(), [(item_id, false)]);
}

impl Fixture {
    /// Opens a turn the provider started by itself as the session's lead run, its leg bound as a
    /// driver binds it. Fails as the engine refuses or fails it.
    async fn open_provider_turn(&self) -> Result<RunId, RunHostError> {
        let execution_posture = self
            .queue
            .provider_sessions
            .read_execution_posture(self.session_id, test_provider_account_id(), None)
            .await
            .expect("the posture reads");
        let request = DaemonTurnStartRequest {
            session_id: self.session_id,
            provider: first_provider(),
            admitted_provider_account_id: test_provider_account_id(),
            execution_posture: execution_posture.clone(),
            is_provider_started: true,
            start_turn: Box::new(move |_run_id, _provider| {
                future::ready(Ok(execution_posture.clone())).boxed()
            }),
            interrupt_turn: Box::new(|_run_id: RunId| -> DriverStep {
                future::ready(Ok(())).boxed()
            }),
        };
        let run_id = RunHost::start_daemon_turn(self.queue.engine.as_ref(), request).await?;
        self.open_session(run_id).await;
        Ok(run_id)
    }

    /// The type of each state event of `run_id` in the log's order, from its queuing on, a stop's
    /// trigger after a colon.
    fn run_moves(&self, run_id: RunId) -> Vec<String> {
        self.database
            .reader()
            .prepare(
                "SELECT type || COALESCE(':' || json_extract(payload, '$.trigger'), '')
                   FROM session_events
                  WHERE run_id = ?1
                    AND type IN ('agent.run.queued', 'agent.run.starting', 'agent.run.running',
                      'agent.run.completed', 'agent.run.interrupted', 'agent.run.stopped',
                      'agent.run.failed')
                  ORDER BY sequence",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([run_id.text().as_str()], |row| row.get(0))?
                    .collect::<Result<_, _>>()
            })
            .expect("the test reads the run's events")
    }

    /// The resume handle of the binding `run_id` was given.
    fn run_resume_handle(&self, run_id: RunId) -> String {
        self.database
            .reader()
            .query_row(
                "SELECT resume_handle FROM runtime_bindings WHERE run_id = ?1
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![run_id.text().as_str()],
                |row| row.get(0),
            )
            .expect("the test reads the run's binding")
    }

    /// The id of the binding `run_id` was given.
    fn run_binding_id(&self, run_id: RunId) -> RuntimeBindingId {
        let id: String = self
            .database
            .reader()
            .query_row(
                "SELECT id FROM runtime_bindings WHERE run_id = ?1",
                params![run_id.text().as_str()],
                |row| row.get(0),
            )
            .expect("the test reads the run's binding");
        RuntimeBindingId::new(id).expect("a stored binding id reads")
    }
}
