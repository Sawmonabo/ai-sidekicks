//! What a run's end does with the lead's messages still waiting for it: rest with them and
//! continue, move them to the run before it, to the live run or to a next run; rest until a send
//! when a limit ended it; a start that failed; a process gone for good after its restart; and the
//! queue's stop waiting for a start a run's end made meanwhile and the hand that start's drain made
//! after it; a lead running before its session's process opened, which is handed nothing; a lead's
//! messages withheld only while it waits on an ask of its own, and handed when it runs again; and
//! a lead whose continue after an orphaned answer the provider failed, moved back to its wait, or
//! left running where only its settle or hand failed after the provider carried it.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt as _;
use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::daemon::recovery::DaemonRecoveryHaltedRun;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemNotDeliveredReason;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::test_registry::bind_run_to_first_provider;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_session::queue_store::RecordedQueueItemState;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::test_file::test_envelope;
use sidekicks_store::events::session::followers::CommittedEvent;
use tokio::time::{sleep, timeout};

use super::{DriverCalls, Fixture, HELD_WATCH, WAIT, fixture, recording_driver};
use crate::provider_session::held_run_continue::OrphanedAnswerSource as _;
/// How the session's lead runs stand when one of them ends with a message waiting.
#[derive(Clone, Copy, Debug)]
enum EndedRun {
    /// A person interrupted the session's current lead run.
    Interrupted,
    /// A newer lead run failed before it ran, so the interrupted run before it is current again.
    FailedAfterInterrupted,
    /// A run ended while a newer lead run runs.
    CompletedBeforeLiveRun,
    /// The session's only run completed.
    Completed,
}

/// Where the ended run's message goes.
enum Expected {
    /// It continues this run, which the driver starts with it.
    Continues(RunId),
    /// It is steered into this live run.
    Steered(RunId),
    /// A next run, which the driver starts with it.
    NextRun,
}

impl Fixture {
    /// Ends `run_id` as the lifecycle settles a run's end, then waits for what that end started.
    pub(super) async fn settle_end(&self, run_id: RunId) {
        self.queue
            .lifecycle
            .settle_ended_run(self.session_id, run_id);
        timeout(WAIT, self.queue.stop())
            .await
            .expect("the run's end settles");
    }
}

// A run's end with a message waiting: the session's current run a person interrupted rests and
// is continued with it; a newer run that failed before it ran gives it to the interrupted run
// before it, which is continued with it; a run ended under a live run steers it into that run;
// and the session's last run ended queues a next run that starts with it. Killed by removing any
// of these branches, the move back to an interrupted run and the move into the live run among
// them.
#[rstest]
#[case::interrupted(EndedRun::Interrupted)]
#[case::failed_after_interrupted(EndedRun::FailedAfterInterrupted)]
#[case::completed_before_live_run(EndedRun::CompletedBeforeLiveRun)]
#[case::completed(EndedRun::Completed)]
#[tokio::test]
async fn a_runs_end_moves_its_waiting_message_on(#[case] ended: EndedRun) {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let (ended_run_id, expected) = match ended {
        EndedRun::Interrupted => {
            let run_id = fixture.insert_run("interrupted").await;
            fixture.insert_interrupted_end(run_id, None);
            (run_id, Expected::Continues(run_id))
        }
        EndedRun::FailedAfterInterrupted => {
            let interrupted_run_id = fixture.insert_run("interrupted").await;
            fixture.insert_interrupted_end(interrupted_run_id, None);
            (
                fixture.insert_run("failed").await,
                Expected::Continues(interrupted_run_id),
            )
        }
        EndedRun::CompletedBeforeLiveRun => {
            let ended_run_id = fixture.insert_run("completed").await;
            let live_run_id = fixture.insert_run("running").await;
            (ended_run_id, Expected::Steered(live_run_id))
        }
        EndedRun::Completed => (fixture.insert_run("completed").await, Expected::NextRun),
    };
    let item_id = fixture.queue_message(ended_run_id).await;

    fixture.settle_end(ended_run_id).await;

    let target = fixture
        .stored_item(item_id)
        .target_run_id
        .expect("the message waits for a run");
    match expected {
        Expected::Continues(run_id) => {
            assert_eq!(calls.starts(), [(run_id, item_id)]);
            assert_eq!(target, run_id);
            assert_eq!(fixture.run_state(run_id), "running");
        }
        Expected::Steered(run_id) => {
            assert!(calls.starts().is_empty(), "{:?}", calls.starts());
            assert_eq!(calls.steers(), [(item_id, false)]);
            assert_eq!(target, run_id);
        }
        Expected::NextRun => {
            assert_ne!(target, ended_run_id);
            assert_eq!(calls.starts(), [(target, item_id)]);
        }
    }
}

// A queued run whose start failed leaves its opening not delivered and its other message waiting
// for a next run, which starts with it. Killed by dropping the opening's not-delivered write, so
// the next run opens with the failed message again.
#[tokio::test]
async fn a_failed_start_leaves_its_opening_not_delivered_and_the_rest_to_a_next_run() {
    let calls = Arc::new(DriverCalls::default());
    calls.start_failures_left.store(1, Ordering::SeqCst);
    let fixture = fixture(recording_driver(&calls)).await;
    let run_id = fixture.insert_run("queued").await;
    let opening = fixture.queue_message(run_id).await;
    let rest = fixture.queue_message(run_id).await;

    timeout(WAIT, fixture.queue.lifecycle.reconcile(fixture.session_id))
        .await
        .expect("the reconcile answers")
        .expect("the reconcile is heard")
        .expect("the reconcile starts the queued run");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the failed start settles");

    assert_eq!(
        fixture.stored_state(opening),
        RecordedQueueItemState::NotDelivered {
            reason: QueueItemNotDeliveredReason::Failed {}
        }
    );
    let rest_item = fixture.stored_item(rest);
    assert_eq!(rest_item.state, RecordedQueueItemState::Admitted);
    let next_run_id = rest_item.target_run_id.expect("the rest went to a run");
    assert_ne!(next_run_id, run_id);
    assert_eq!(calls.starts(), [(run_id, opening), (next_run_id, rest)]);
}

// The queue's stop waits for a start that a run's end, settled during the stop, made after the
// starts were first waited for, and then for the hand that the drain of that start's `running`
// change makes after the start ended. Killed by waiting each kind of work once, in turn, so the
// stop answers while the start is with the driver, or before the drain's hand reaches it.
#[tokio::test]
async fn stop_waits_for_the_work_a_runs_end_starts_during_the_stop() {
    let calls = Arc::new(DriverCalls::default());
    let start = calls.start_pause.arm();
    let steer = calls.steer_pause.arm();
    let fixture = fixture(recording_driver(&calls)).await;
    let run_id = fixture.insert_run("completed").await;
    let opening = fixture.queue_message(run_id).await;
    let rest = fixture.queue_message(run_id).await;

    let hold = fixture
        .queue
        .session_lock
        .hold_session(fixture.session_id)
        .await;
    fixture
        .queue
        .lifecycle
        .settle_ended_run(fixture.session_id, run_id);
    let queue = Arc::clone(&fixture.queue);
    let stopping = tokio::spawn(async move { queue.stop().await });
    // The stop has waited for the starts before the run's end can take the session.
    sleep(HELD_WATCH).await;
    drop(hold);
    timeout(WAIT, start.reached)
        .await
        .expect("the run's end starts a next run")
        .expect("the start reaches the driver");
    sleep(HELD_WATCH).await;
    let is_stopped_during_start = stopping.is_finished();
    start.release.send(()).expect("the start waits");
    timeout(WAIT, steer.reached)
        .await
        .expect("the next run's `running` change hands it the rest")
        .expect("the hand reaches the driver");
    sleep(HELD_WATCH).await;
    let is_stopped_during_hand = stopping.is_finished();
    steer.release.send(()).expect("the hand waits");
    timeout(WAIT, stopping)
        .await
        .expect("the stop answers once the hand does")
        .expect("the stop's task ends");

    assert!(!is_stopped_during_start, "the stop waits for the start");
    assert!(
        !is_stopped_during_hand,
        "the stop waits for the drain's hand"
    );
    let next_run_id = fixture
        .stored_item(opening)
        .target_run_id
        .expect("the opening went to a run");
    assert_eq!(calls.starts(), [(next_run_id, opening)]);
    assert_eq!(calls.steers(), [(rest, false)]);
}

// A lead whose continue resumed, but whose waiting messages could not be handed after, stays
// running as the provider runs it, and is halted in the recovery status as the daemon's own
// failure. Killed by the failed hand moving the lead back to its wait, and by its halt dropped.
#[tokio::test]
async fn a_lead_whose_hand_failed_after_its_continue_stays_running() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let run_id = fixture.insert_run("waitingForApproval").await;
    fixture.set_run_state(run_id, "running");
    let binding_id = bind_run_to_first_provider(&fixture.database, run_id);
    let reader = fixture.database.reader();
    reader
        .execute(
            "UPDATE runtime_bindings SET resume_handle = 'conversation-1' WHERE id = ?1",
            [binding_id.as_str()],
        )
        .expect("the test gives the run's binding a conversation");
    // The hand reads the waiting messages first, so with their table gone it fails.
    reader
        .execute_batch("DROP TABLE queue_items")
        .expect("the test drops the waiting messages' table");

    fixture.queue.continue_after_answer(
        fixture.session_id,
        run_id,
        RunStateEntry::WaitingForApproval,
    );
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the continue's task ends");

    assert_eq!(fixture.run_state(run_id), "running");
    let halted = lock(&fixture.halted_runs.0).clone();
    assert_eq!(
        halted,
        [(
            fixture.session_id,
            DaemonRecoveryHaltedRun {
                run_id,
                recovery_condition: RecoveryCondition::RecoveryNeeded,
                failure_category: Some(RunFailureCategory::LocalPersistenceFailure),
            }
        )]
    );
}

impl Fixture {
    // Has the lifecycle take `run_id`'s move from a wait to running, as the log's follow delivers
    // it.
    fn observe_running(&self, run_id: RunId) {
        let running: SessionEvent = serde_json::from_value(json!({
            "type": "agent.run.running",
            "payload": {
                "sessionId": self.session_id,
                "runId": run_id,
                "runVersion": 2,
                "previousState": "waitingForApproval",
                "newState": "running",
            },
        }))
        .expect("the test's running event reads");
        self.queue
            .lifecycle
            .observe(&CommittedEvent {
                envelope: Arc::new(test_envelope(self.session_id, &running)),
                sequence: SafeInt::new(1).expect("a sequence"),
            })
            .expect("the running event reads as its type");
    }

    // Reconciles the session and waits for its answer.
    async fn reconcile(&self) {
        timeout(WAIT, self.queue.lifecycle.reconcile(self.session_id))
            .await
            .expect("the reconcile answers")
            .expect("the reconcile is heard")
            .expect("the reconcile reads the session");
    }
}

// A message withheld while the lead waits on its own ask is handed once the person answers and
// the lead moves to running, with no reconcile behind it, in a live session as after a restart.
// Killed by the withheld message never handed at the lead's move to running.
#[tokio::test]
async fn a_message_withheld_on_a_leads_own_ask_is_handed_when_it_runs_again() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let lead = fixture.insert_run("running").await;
    fixture.orphaned_approvals.set_open_ask(lead, true);
    let item_id = fixture.queue_message(lead).await;
    fixture.reconcile().await;
    let steered_while_asking = calls.steers();

    fixture.orphaned_approvals.set_open_ask(lead, false);
    fixture.observe_running(lead);
    timeout(WAIT, async {
        while calls.steers().is_empty() {
            sleep(HELD_WATCH).await;
        }
    })
    .await
    .expect("the withheld message is handed");

    assert!(steered_while_asking.is_empty(), "the message was steered");
    assert_eq!(calls.steers(), [(item_id, false)]);
}
