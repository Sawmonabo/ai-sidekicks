use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::account::credential_home::ACCOUNT_SIGN_OUT_BOUND;
use sidekicks_provider::account::credential_home::test_legs::RecordedSignOuts;
use sidekicks_provider::account::observer::AccountTurnObserver;
use sidekicks_provider::account::registry::{
    PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY, open_test_registry,
};
use sidekicks_provider::account::sign_in::ProviderAccountNotificationPublisher;
use sidekicks_provider::driver::contract::account::ProviderAccountLegs;
use sidekicks_provider::driver::stand_in_providers::stand_in_descriptor_of;
use sidekicks_provider::driver::test_registry::first_provider;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::connection::writer_open::DAEMON_DATABASE_FILE_NAME;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_envelope};
use sidekicks_store::events::session::followers::CommittedEvent;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use crate::daemon::process::provider_accounts::{follow_usage_event, start_minted_home_sweep};
use crate::daemon::process::stop::{DaemonStopFailure, end_start_tasks};
use crate::daemon::schema::schema_parts;
use crate::ipc::handlers::provider_account::notifications::ProviderAccountNotifications;

// The longest a test waits on the start's sweep of new accounts' homes, well within one sign-out's
// bound.
const SWEEP_WAIT: Duration = Duration::from_secs(10);

// A start with two homes a stop left minted for new accounts goes on while their sign-outs hang,
// the two sign-outs run at once, and the stop ends the sweep still running at its bound. Killed by
// the sweep awaited on the start's path (the start outlasts its wait), by the sign-outs run one
// after another (the second has not begun within the wait) and by a stop that waits for the sweep
// past its bound (it answers no failure once the sign-outs overrun theirs).
#[tokio::test]
async fn a_start_goes_on_while_the_sign_outs_of_new_accounts_homes_hang() {
    let database = TestDatabase::new(schema_parts());
    let data_folder = tempfile::tempdir().expect("a data folder");
    let (registry, _writer) = open_test_registry(
        &database,
        data_folder.path(),
        Arc::new(stand_in_descriptor_of),
    )
    .await;
    let provider = first_provider();
    for _ in 0..2 {
        registry
            .mint(provider.clone())
            .await
            .expect("a new account is minted");
    }
    let legs = Arc::new(RecordedSignOuts::hanging());

    let sweep = tokio::time::timeout(
        SWEEP_WAIT,
        start_minted_home_sweep(
            &registry,
            &HashMap::from([(provider, Arc::clone(&legs) as Arc<dyn ProviderAccountLegs>)]),
            data_folder.path().to_path_buf(),
            ACCOUNT_SIGN_OUT_BOUND,
            TaskTracker::new().token(),
        ),
    )
    .await
    .expect("the start goes on while the sign-outs hang");
    tokio::time::timeout(SWEEP_WAIT, async {
        while legs.signed_out().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both sign-outs run at once");
    let failures = end_start_tasks([("sweep", sweep)], Duration::ZERO).await;

    assert!(matches!(
        failures.as_slice(),
        [DaemonStopFailure::StartTaskRunning("sweep")]
    ));
}

// Each turn-end hand the observer was given: an account's turn ended, or a run closed.
#[derive(Default)]
struct RecordedTurnEnds {
    ended: Mutex<Vec<ProviderAccountId>>,
    closed: Mutex<usize>,
}

impl AccountTurnObserver for RecordedTurnEnds {
    fn turn_ended(&self, provider_account_id: ProviderAccountId) {
        lock(&self.ended).push(provider_account_id);
    }

    fn turn_closed(&self) {
        *lock(&self.closed) += 1;
    }
}

// A run's terminal state, followed as the observation follows every committed event, reaches the
// observer as a run closed, which asks again each turn-end read a live turn turned away. Killed by
// the follow's turn-end hand removed, where those reads stay owed until another turn on the
// account ends.
#[tokio::test]
async fn a_run_end_hands_the_observer_a_closed_run() {
    let session_id = SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
    let event: SessionEvent = serde_json::from_value(json!({
        "type": SessionEventType::AgentRunCompleted.as_str(),
        "payload": {
            "sessionId": session_id,
            "runId": mint_uuid_v7().to_string(),
            "runVersion": 2,
            "previousState": "running",
            "newState": "completed",
        },
    }))
    .expect("the test writes a session event");
    let observer = RecordedTurnEnds::default();
    let data_folder = tempfile::tempdir().expect("a data folder");
    // Never opened: a run's end reads nothing.
    let reads = Arc::new(DatabaseReadPool::new(
        data_folder.path().join(DAEMON_DATABASE_FILE_NAME),
        PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY,
    ));
    let publisher: Arc<dyn ProviderAccountNotificationPublisher> =
        Arc::new(ProviderAccountNotifications::new());

    follow_usage_event(
        &observer,
        &reads,
        &publisher,
        &CommittedEvent {
            envelope: Arc::new(test_envelope(session_id, &event)),
            sequence: SafeInt::new(1).expect("a sequence"),
        },
        &Handle::current(),
    )
    .expect("the run's end reads");

    assert_eq!(*lock(&observer.closed), 1);
    assert_eq!(*lock(&observer.ended), []);
}
