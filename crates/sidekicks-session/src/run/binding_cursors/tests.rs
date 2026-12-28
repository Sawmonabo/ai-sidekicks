use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use super::{RUN_BINDING_CURSORS_STATEMENT_CAPACITY, RunBindingCursorError, RunBindingCursors};
use crate::agent_tree::store::{NewAgentTreeNode, insert_node};
use crate::agents::projection::test_fixture::write_log_row;
use crate::questions::schema::schema_parts;
use crate::run::engine::test_fixture::insert_run;
use crate::run::epochs::{ConfirmedCut, DeliveryAttribution, ExecutionEpochs};
use rusqlite::params;
use serde_json::json;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::envelope::SourcePosition;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::turn_attribution::{EpochPosition, RUN_START_POSITION};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::test_registry::first_provider;
use sidekicks_provider::run::delivery::DeliveryOperation;
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBindingRelaunch, RuntimeBindingSpawnConfig,
    RuntimeBindingStoreError, read_binding,
};
use sidekicks_provider::runtime_binding::test_store::{
    binding_input, open_store, spawn_config_on, spawned_build, test_provider_account_id,
};
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter as _;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::statement::run_statement;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_envelope, test_session_id};
use sidekicks_store::events::session::followers::CommittedEvent;

// Killed by an open that does not check for the session's close: a close heard while an open
// awaits its read would leave a cursor and an entry for the closed session that nothing drops.
#[tokio::test]
async fn a_session_closed_while_its_opens_read_opens_no_cursor() {
    let harness = Harness::new().await;
    let run_id = harness.run();
    let leg = harness
        .cursors
        .create(harness.session_id, binding_of(run_id), None)
        .await
        .expect("the binding is recorded");
    let (minted, relaunched, opened) = (
        binding_of(run_id).id,
        binding_of(run_id).id,
        binding_of(run_id),
    );
    let session_id = harness.session_id;

    // An open's read can finish on its first poll. Arm every hold before polling any open.
    let mut holds: [_; 3] = std::array::from_fn(|_| harness.cursors.held_run_read_pause.arm());
    let close_while_held = async {
        for hold in &mut holds {
            (&mut hold.reached)
                .await
                .expect("the open reaches its hold");
        }
        harness.hear_close();
        for hold in holds {
            hold.release.send(()).expect("the open waits at its hold");
        }
    };
    let (opened_answer, relaunch_answer, driver_relaunch_answer, ()) = tokio::join!(
        harness.cursors.open_binding(
            session_id,
            opened.id.clone(),
            run_id,
            opened.provider_name,
            test_provider_account_id(),
        ),
        harness
            .cursors
            .open_relaunch(session_id, &leg, minted.clone()),
        harness
            .cursors
            .open_driver_relaunch(session_id, &leg, relaunched.clone()),
        close_while_held,
    );

    for answer in [
        opened_answer,
        relaunch_answer.map(drop),
        driver_relaunch_answer,
    ] {
        assert!(
            matches!(
                answer,
                Err(RunBindingCursorError::SessionClosed { session_id: closed })
                    if closed == session_id
            ),
            "{answer:?}"
        );
    }
    for binding_id in [&leg.id, &opened.id, &minted, &relaunched] {
        assert!(!harness.is_open(binding_id), "no cursor stays open");
    }
    assert!(
        harness.cursors.lock_sessions().by_session.is_empty(),
        "no entry outlives the session"
    );
}

// Killed by a relaunch's mark that only its record or forget settles: a relaunch whose future
// drops runs neither, so the driver's write to its binding would wait for good and the mark stay.
// A record of the same binding afterwards still lands, and the next write keeps its data on it.
#[tokio::test]
async fn a_relaunch_dropped_before_its_record_ends_the_writes_waiting_on_its_binding() {
    let harness = Harness::new().await;
    let run_id = harness.run();
    let leg = harness
        .cursors
        .create(harness.session_id, binding_of(run_id), None)
        .await
        .expect("the binding is recorded");
    let minted = binding_of(run_id).id;
    let reading = json!({ "contextFixedStartTokens": 14191 })
        .as_object()
        .cloned()
        .expect("the test's reading is an object");
    let (opened, is_opened) = tokio::sync::oneshot::channel();
    // A relaunch that opens its binding, then is dropped mid-way, as a canceled caller drops it.
    let mut relaunch = Box::pin(async {
        let _unrecorded = harness
            .cursors
            .open_relaunch(harness.session_id, &leg, minted.clone())
            .await
            .expect("the relaunch opens");
        opened.send(()).expect("the test hears the open");
        std::future::pending::<()>().await;
    });
    tokio::select! {
        () = &mut relaunch => unreachable!("the relaunch never ends by itself"),
        heard = is_opened => heard.expect("the relaunch opens"),
    }
    let mut write = harness
        .cursors
        .keep_recovery_data(minted.clone(), reading.clone());
    assert!(
        futures::poll!(&mut write).is_pending(),
        "a write waits for the row while its relaunch runs"
    );

    drop(relaunch);

    let unwritten = write.await.expect_err("the binding has no row to write");
    assert!(
        matches!(
            unwritten.downcast_ref::<RuntimeBindingStoreError>(),
            Some(RuntimeBindingStoreError::NoRowToWrite { binding_id }) if *binding_id == minted
        ),
        "{unwritten}"
    );
    assert!(
        lock(&harness.cursors.unrecorded_relaunches.marks).is_empty(),
        "no mark outlives its relaunch"
    );
    harness
        .cursors
        .record_relaunch(RuntimeBindingRelaunch {
            returning_payer: None,
            live_route: LiveRoutePatch::default(),
            predecessor_id: leg.id.clone(),
            binding_id: minted.clone(),
            resume_handle: "conversation-2".to_owned(),
            spawned_version: spawned_build("2.0.0", "/opt/provider/bin"),
            left_conversations: Vec::new(),
        })
        .await
        .expect("a later record of the binding lands");
    harness
        .cursors
        .keep_recovery_data(minted.clone(), reading.clone())
        .await
        .expect("the reading is kept on the recorded row");
    let recorded = read_binding(&harness.database.reader(), &minted)
        .expect("the binding reads")
        .expect("the binding has a row");
    assert_eq!(recorded.runtime_metadata, reading);
}

// Killed by the fence skipped, so the fork has no cursor and a delivery from before the cut
// reads as current, and by the fork's binding left out of its run's cursors, so it is not the
// session's current binding and its cursor outlives the session's close.
#[tokio::test]
async fn a_fenced_fork_opens_the_new_epoch_on_a_binding_its_run_holds() {
    let harness = Harness::new().await;
    let run_id = harness.run();
    let cut_binding = harness.bind(run_id).await;
    let fork_binding = binding_of(run_id).id;
    let operation = |is_opening| {
        Some(DeliveryOperation {
            correlation_key: "call",
            is_opening,
        })
    };
    {
        let mut epochs = harness
            .epochs
            .lock()
            .expect("no test thread panics holding them");
        epochs
            .move_to_next_position(&cut_binding)
            .expect("the cursor is open");
        epochs
            .attribute(&cut_binding, operation(true))
            .expect("the cursor is open");
    }

    harness
        .cursors
        .fence_cut(ConfirmedCut::ForkRestart {
            binding_id: cut_binding.clone(),
            point: SourcePosition(SafeInt::new(1).expect("a small turn")),
            new_binding_id: fork_binding.clone(),
        })
        .expect("the cut binding's cursor is open and not frozen");

    {
        let mut epochs = harness
            .epochs
            .lock()
            .expect("no test thread panics holding them");
        assert_eq!(
            epochs
                .attribute(&cut_binding, operation(false))
                .expect("the cut binding's cursor stays open"),
            DeliveryAttribution::BeforeCut {
                source: EpochPosition {
                    epoch: RUN_START_POSITION.epoch,
                    position: SourcePosition(SafeInt::new(1).expect("a small turn")),
                },
            }
        );
        assert_eq!(
            epochs
                .attribute(&fork_binding, None)
                .expect("the fork's cursor is open"),
            DeliveryAttribution::Current
        );
    }
    assert_eq!(
        harness.cursors.current_binding(&harness.session_id),
        Some(fork_binding.clone())
    );
    harness.hear_close();
    assert!(
        !harness.is_open(&fork_binding),
        "the fork's cursor drops with its session"
    );
}

// A lead's binding a driver moves onto another account carries, in the same write, the binding of
// each run a live helper of its session runs under: the binding of an earlier lead run a helper
// it left running still rides reads the new account in its row, and a usage frame on it is charged
// to the new account the moment the lead's move returns, with no write of its own after; so does
// the lead binding a helper rides whose parent helper has ended, and an older binding of the
// moved lead's own run, which a copy asked before its relaunch rides, and the binding of an ended
// lead run a side question's copy is still in flight on. An ended lead run's binding no agent or
// copy rides stays. A helper charged to the old account between the two writes spends the limit
// its lead left. Killed by the helpers' bindings moved in a later write or not at all, by a
// helper's own run read in place of the run it runs under (it has no binding, so nothing rides),
// by the walk up the parent runs dropped (the nested helper's lead stays), by the moved run's
// own older binding left out, by the copies in flight left unread (the copy's binding stays), by
// the cursors left on the old account, and by every binding of the session moved (the ended one
// moves).
#[tokio::test]
async fn a_moved_binding_carries_the_bindings_its_helpers_ride_in_the_same_write() {
    let harness = Harness::new().await;
    let (old, to) = (
        test_provider_account_id(),
        ProviderAccountId::new("account-2".to_owned()).expect("the test's account id is valid"),
    );
    let ended = harness.bind(harness.run_in("completed")).await;
    let earlier = harness.run_in("completed");
    let left_running_on = harness.bind(earlier).await;
    let nested_lead = harness.run_in("completed");
    let nested_on = harness.bind(nested_lead).await;
    let ended_parent = harness.helper(nested_lead, "helper-parent-ended", "completed");
    harness.helper(ended_parent, "helper-nested", "running");
    let copied_on = harness.bind(harness.run_in("completed")).await;
    let copy = harness
        .cursors
        .hold_copy(harness.session_id, copied_on.clone());
    let current = harness.run();
    let before_relaunch = harness.bind(current).await;
    let current_binding = harness.bind(current).await;
    harness.helper(earlier, "helper-left-running", "running");
    harness.helper(current, "helper-current", "running");

    harness
        .cursors
        .move_account(current_binding.clone().into(), to.clone())
        .await
        .expect("the binding moves");

    drop(copy);
    for moved in [
        &left_running_on,
        &nested_on,
        &before_relaunch,
        &current_binding,
        &copied_on,
    ] {
        assert_eq!(harness.stored_account(moved), to);
        assert_eq!(harness.charged_account(moved), to);
    }
    assert_eq!(harness.stored_account(&ended), old);
    assert_eq!(harness.charged_account(&ended), old);
}

// A bridged run pinned to another account keeps its binding there when its lead moves, and so
// does the binding its helper rides: pinned means pinned. So does a run pinned to the very account
// the lead leaves. Killed by the riders read off the account the lead moves to (the pinned run's
// binding, not on it, moves), by every rider moved whatever its account, and by the pin left
// unread (the run pinned to the lead's account moves with it).
#[tokio::test]
async fn a_run_pinned_to_another_account_stays_on_it_when_its_lead_moves() {
    let harness = Harness::new().await;
    let (pinned, to) = (
        ProviderAccountId::new("account-pinned".to_owned()).expect("the test's account id"),
        ProviderAccountId::new("account-2".to_owned()).expect("the test's account id"),
    );
    let lead = harness.run();
    let lead_binding = harness.bind(lead).await;
    let bridged = harness.running_bridged_run(lead);
    let pinned_binding = harness.bind_on(bridged, pinned.clone()).await;
    harness.helper(bridged, "helper-of-the-pinned-run", "running");
    let pinned_here = harness.running_bridged_run(lead);
    let pinned_here_binding = harness
        .cursors
        .create(
            harness.session_id,
            CreateRuntimeBindingInput {
                spawn_config: RuntimeBindingSpawnConfig {
                    is_account_pinned: true,
                    ..spawn_config_on(test_provider_account_id())
                },
                ..binding_of(pinned_here)
            },
            None,
        )
        .await
        .expect("the binding is recorded")
        .id;
    harness.helper(pinned_here, "helper-of-the-run-pinned-here", "running");

    harness
        .cursors
        .move_account(lead_binding.clone().into(), to.clone())
        .await
        .expect("the binding moves");

    assert_eq!(harness.stored_account(&lead_binding), to);
    assert_eq!(harness.stored_account(&pinned_binding), pinned);
    assert_eq!(harness.charged_account(&pinned_binding), pinned);
    assert_eq!(
        harness.stored_account(&pinned_here_binding),
        test_provider_account_id()
    );
    assert_eq!(
        harness.charged_account(&pinned_here_binding),
        test_provider_account_id()
    );
}

struct Harness {
    database: TestDatabase,
    session_id: SessionId,
    epochs: Arc<Mutex<ExecutionEpochs>>,
    cursors: RunBindingCursors,
}

impl Harness {
    async fn new() -> Self {
        let database =
            TestDatabase::new(schema_parts().with_parts(crate::agent_tree::schema::schema_parts()));
        let store = open_store(&database).await;
        let epochs = Arc::new(Mutex::new(ExecutionEpochs::new(
            NonZeroUsize::new(8).expect("the cap is not zero"),
        )));
        let cursors = RunBindingCursors::new(
            Arc::new(DatabaseReadPool::new(
                database.path(),
                RUN_BINDING_CURSORS_STATEMENT_CAPACITY,
            )),
            Arc::new(|_: &SessionId| None),
            Arc::new(store),
            Arc::clone(&epochs),
        );
        Self {
            database,
            session_id: test_session_id(),
            epochs,
            cursors,
        }
    }

    // A running run of the session.
    fn run(&self) -> RunId {
        self.run_in("running")
    }

    // A run of the session in `state`.
    fn run_in(&self, state: &str) -> RunId {
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        insert_run(&self.database, self.session_id, run_id, state);
        run_id
    }

    // A run in `state` under `parent`, reached as `reached_by` names.
    fn child_run(&self, parent: RunId, reached_by: ChildRunProvenance, state: &str) -> RunId {
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        self.database
            .reader()
            .execute(
                "INSERT INTO runs
                   (run_id, session_id, parent_run_id, reached_by, state, run_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1)",
                params![
                    run_id.text().as_str(),
                    self.session_id.text().as_str(),
                    parent.text().as_str(),
                    <&'static str>::from(reached_by),
                    state,
                ],
            )
            .expect("the test writes the child's run");
        run_id
    }

    // A running bridged run under `parent`, queued for an agent of its own as its log says.
    fn running_bridged_run(&self, parent: RunId) -> RunId {
        let run_id = self.child_run(parent, ChildRunProvenance::BridgeRun, "running");
        let reader = self.database.reader();
        let sequence = reader
            .query_row(
                "SELECT coalesce(max(sequence), 0) + 1 FROM session_events WHERE session_id = ?1",
                [self.session_id.text().as_str()],
                |row| row.get(0),
            )
            .expect("the log's next sequence reads");
        write_log_row(
            &reader,
            self.session_id,
            sequence,
            (
                SessionEventType::AgentRunQueued,
                &json!({ "agentId": mint_uuid_v7().to_string() }),
            ),
            Some(run_id),
            WireInstant::now().as_str(),
        );
        run_id
    }

    // The provider's helper `subagent_id` under `parent`, its own run in `state`, with its node in
    // the tree; answers that own run.
    fn helper(&self, parent: RunId, subagent_id: &str, state: &str) -> RunId {
        let run_id = self.child_run(parent, ChildRunProvenance::ProviderSubagent, state);
        let reader = self.database.reader();
        let node = NewAgentTreeNode {
            child_handle: ChildHandle::new(format!("handle-{subagent_id}"))
                .expect("a child handle"),
            session_id: self.session_id,
            provider_name: first_provider(),
            subagent_id: subagent_id.to_owned(),
            parent_subagent_id: None,
            parent_child_handle: None,
            name: None,
            role: None,
            provider_path: None,
            ask: None,
            model_id: None,
            effort: None,
            start_call_id: None,
            own_run_id: run_id,
            started_at: WireInstant::now(),
        };
        run_statement(&reader, &insert_node(&node)).expect("the test writes the helper's node");
        run_id
    }

    // The account binding `binding_id`'s row names.
    fn stored_account(&self, binding_id: &RuntimeBindingId) -> ProviderAccountId {
        read_binding(&self.database.reader(), binding_id)
            .expect("the binding reads")
            .expect("the binding has a row")
            .spawn_config
            .provider_account_id
    }

    // The account a delivery on `binding_id` is charged to now, by its open cursor.
    fn charged_account(&self, binding_id: &RuntimeBindingId) -> ProviderAccountId {
        lock(&self.epochs)
            .binding(binding_id)
            .expect("the binding's cursor is open")
            .provider_account_id
            .clone()
    }

    // Records a binding of `run_id` through the cursors.
    async fn bind(&self, run_id: RunId) -> RuntimeBindingId {
        self.bind_on(run_id, test_provider_account_id()).await
    }

    // Records a binding of `run_id` on `provider_account_id` through the cursors.
    async fn bind_on(
        &self,
        run_id: RunId,
        provider_account_id: ProviderAccountId,
    ) -> RuntimeBindingId {
        let input = CreateRuntimeBindingInput {
            spawn_config: spawn_config_on(provider_account_id),
            ..binding_of(run_id)
        };
        self.cursors
            .create(self.session_id, input, None)
            .await
            .expect("the binding is recorded")
            .id
    }

    // Has the cursors hear `event`, a session event as the wire writes it.
    fn hear(&self, event: serde_json::Value) {
        let event: SessionEvent =
            serde_json::from_value(event).expect("the test writes a session event");
        self.cursors
            .observe(&CommittedEvent {
                envelope: Arc::new(test_envelope(self.session_id, &event)),
                sequence: SafeInt::new(1).expect("a sequence"),
            })
            .expect("the event reads as its type");
    }

    fn is_open(&self, binding_id: &RuntimeBindingId) -> bool {
        self.cursors.is_binding_open(binding_id)
    }

    // Has the cursors hear the session close.
    fn hear_close(&self) {
        self.hear(json!({
            "type": SessionEventType::SessionClosed.as_str(),
            "payload": {
                "sessionId": self.session_id,
                "previousState": "active",
                "newState": "closed",
            },
        }));
    }
}

fn binding_of(run_id: RunId) -> CreateRuntimeBindingInput {
    CreateRuntimeBindingInput {
        run_id,
        ..binding_input(
            spawn_config_on(test_provider_account_id()),
            spawned_build("2.0.0", "/opt/provider/bin"),
        )
    }
}
