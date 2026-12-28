//! A person's send: into a paused run, which it resumes, into a session whose lead run changes
//! between the send's read and its write, with a skill its provider does not list, and repeated
//! under its key after its account was removed; a review queued as the session's next item, which
//! opens a run of its own, takes no edit and is sent again once not delivered, a retry carrying
//! none of a message's extras; and a plan message, which goes as a review does, opens its run as a
//! message carrying its plan, takes no edit, is sent again only in its own words and with none of a
//! message's extras, and is removed by a person only when it builds the plan, never when it seeds a
//! hand-off; and a compaction, which holds the lead's starts while it compacts at rest, and asked
//! behind a running turn waits on the lead's queue and runs at the run's end ahead of the next
//! run's start, the message behind it handed for after its command's turn where the provider
//! keeps one out of a turn, the run then never started, and opening the session again where its
//! process went unheard.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt as _;
use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plan::{PlanAcceptedPayload, PlanHandOffCompletedPayload, PlanId};
use sidekicks_contracts::provider::driver::compaction::SessionContextCompactResponse;
use sidekicks_contracts::run::queue::{
    AgentQueueItemCancelRequest, AgentQueueItemCreateRequest, AgentQueueItemCreateResponse,
    MessageText, PlanMessage, PlanMessageKind, QueueItemId,
};
use sidekicks_contracts::session::controls::methods::{
    SessionCodeReviewStartRequest, SessionContextCompactRequest, SessionReviewTarget,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::{
    RunOpeningItem, SessionProcessState,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_session::queue_store::plan_message::{PlanPrompt, SeedMarkdown};
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord, RecordedQueueItemState};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::{
    DriverCalls, Fixture, HELD_WATCH, WAIT, client_key, fixture, queue_over, recording_driver,
    resumed_with_runs_waiting, start_failed,
};
use crate::error::QueueError;
use crate::provider_session::test_opening::record_first_provider_capabilities;

/// The words of the plan messages the tests send.
const PLAN_MESSAGE_TEXT: &str = "Implement the plan.";

/// The device whose verdict the tests' plan messages carry out.
const VERDICT_DEVICE: &str = "device-verdict";

// A send into a paused run resumes it with the message, which the provider is handed on the
// continue and reads admitted, and the run is running. Killed by leaving the message waiting
// while the run stays paused.
#[tokio::test]
async fn a_send_resumes_a_paused_run_with_the_message() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let run_id = fixture.insert_run("paused").await;
    // Paused in this daemon, so its session's process is open.
    fixture.open_session(run_id).await;

    let item_id = timeout(WAIT, fixture.send())
        .await
        .expect("the send answers")
        .expect("the send is saved");
    fixture.queue.stop().await;

    assert_eq!(calls.resumes(), [(run_id, vec![item_id])]);
    assert_eq!(fixture.run_state(run_id), "running");
    let item = fixture.stored_item(item_id);
    assert_eq!(item.state, RecordedQueueItemState::Admitted);
    assert_eq!(
        fixture.sent_message_payload(item_id)["clientIdempotencyKey"],
        json!(item.client_idempotency_key.expect("the send has a key"))
    );
}

// A lead run that starts between a send's read and its write turns the send's next attempt into
// that run, writing no run of its own. Killed by refusing at the first changed route.
#[tokio::test]
async fn a_send_whose_lead_run_started_meanwhile_goes_into_it() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let before_write = fixture.queue.sends.route_write_pause.arm();
    let changing = async {
        before_write
            .reached
            .await
            .expect("the send reads its route");
        let run_id = fixture.insert_run("running").await;
        before_write.release.send(()).expect("the send waits");
        run_id
    };

    let (sent, run_id) = Box::pin(timeout(WAIT, async {
        tokio::join!(fixture.send(), changing)
    }))
    .await
    .expect("the send answers");
    fixture.queue.stop().await;

    let item_id = sent.expect("the send is saved");
    assert_eq!(fixture.stored_item(item_id).target_run_id, Some(run_id));
    let runs: i64 = fixture
        .database
        .reader()
        .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
        .expect("the test counts the runs");
    assert_eq!(runs, 1);
    assert_eq!(calls.steers(), [(item_id, false)]);
}

// A review queued behind a running turn waits for that run's end: a message sent after it is
// steered into the turn, and the review is neither steered nor started. Killed by a hand that
// steers a review into the running turn.
#[tokio::test]
async fn a_review_behind_a_running_turn_is_never_handed_into_it() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let run_id = fixture.insert_run("running").await;

    fixture.queue_review(client_key()).await;
    let message_id = timeout(WAIT, fixture.send())
        .await
        .expect("the send answers")
        .expect("the send is saved");
    fixture.queue.stop().await;

    let review = fixture.stored_review();
    assert_eq!(calls.steers(), [(message_id, false)]);
    assert!(calls.starts().is_empty(), "{:?}", calls.starts());
    assert_eq!(review.target_run_id, Some(run_id));
    assert_eq!(review.state, RecordedQueueItemState::Queued);
}

// A review whose run failed to start reads not delivered, and a send naming it queues the same
// review again: the failed one reads superseded, with its superseded event written, and the new
// review opens a run of its own through the driver. Killed by a retry that answers the review as
// an item the queue does not hold, one sent as a message, and a retry that writes no superseded
// event.
#[tokio::test]
async fn a_review_not_delivered_is_sent_again_as_the_same_review() {
    let calls = Arc::new(DriverCalls::default());
    calls.start_failures_left.store(1, Ordering::SeqCst);
    let fixture = fixture(recording_driver(&calls)).await;
    let failed_id = fixture.queue_review(client_key()).await;
    fixture.queue.stop().await;
    assert_eq!(fixture.stored_state(failed_id), start_failed());

    let retried = fixture
        .replace_item(failed_id)
        .await
        .expect("the retry is queued");
    fixture.queue.stop().await;

    let (AgentQueueItemCreateResponse::Queued { queue_item_id, .. }
    | AgentQueueItemCreateResponse::Admitted { queue_item_id, .. }) = retried
    else {
        panic!("the retry waits or is admitted: {retried:?}");
    };
    let review = fixture.stored_item(queue_item_id);
    assert_eq!(
        review.body,
        QueueItemBody::Review {
            target: SessionReviewTarget::Staged
        }
    );
    assert_eq!(review.state, RecordedQueueItemState::Admitted);
    assert_eq!(
        fixture.stored_state(failed_id),
        RecordedQueueItemState::Superseded
    );
    let superseded_events: i64 = fixture
        .database
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM session_events
             WHERE type = 'agent.queueItem.superseded' AND instr(payload, ?1) > 0",
            [failed_id.to_string()],
            |row| row.get(0),
        )
        .expect("the test reads the superseded events");
    assert_eq!(superseded_events, 1);
    let run_id = review.target_run_id.expect("the retry waits for its run");
    assert_eq!(calls.starts().last(), Some(&(run_id, queue_item_id)));
    assert_eq!(
        calls.opening_items(),
        [
            RunOpeningItem::Review {
                target: SessionReviewTarget::Staged
            },
            RunOpeningItem::Review {
                target: SessionReviewTarget::Staged
            }
        ]
    );
}

// A send that opens the session's next lead run admits it under the daemon's configured
// `Tokens per run`, kept on its creation record. Killed by admission that writes no limit.
#[tokio::test]
async fn a_new_lead_run_is_admitted_with_the_configured_token_limit() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;

    timeout(WAIT, fixture.send())
        .await
        .expect("the send answers")
        .expect("the send is saved");
    fixture.queue.stop().await;

    let token_limit: Option<i64> = fixture
        .database
        .reader()
        .query_row(
            "SELECT json_extract(payload, '$.effectiveRunConfig.tokenLimit') FROM session_events
             WHERE type = 'agent.run.queued'",
            [],
            |row| row.get(0),
        )
        .expect("the test reads the run's creation record");
    assert_eq!(token_limit, Some(500_000));
}

// A send repeated under its key answers what the first send saved, though no account of its
// provider is registered any more. Killed by resolving the account before reading the saved send
// (the repeat is refused `provider.account.notRegistered`).
#[tokio::test]
async fn a_send_repeated_after_its_account_was_removed_answers_the_saved_one() {
    let mut original = MockProviderDriver::new();
    original
        .expect_session_process_state()
        .times(1)
        .return_const(SessionProcessState::Down);
    original
        .expect_check_session_start()
        .withf(|launch| launch.provider_account_id == test_provider_account_id())
        .times(1)
        .returning(|_| async { Ok(None) }.boxed());
    let fixture = fixture(original).await;
    fixture.insert_run("queued").await;
    let item_id = fixture.send().await.expect("the original send was saved");
    let key = fixture
        .stored_item(item_id)
        .client_idempotency_key
        .expect("the saved send keeps its key");
    let queue = queue_over(
        &fixture.database,
        &fixture.log,
        &fixture.home,
        MockProviderDriver::new(),
        Arc::clone(&fixture.process) as _,
        CurrentProviderAccount::NoneRegistered,
        Arc::clone(&fixture.halted_runs) as _,
        &fixture.orphaned_approvals,
        &fixture.resumed_runs,
    );

    let answer = queue
        .create(
            AgentQueueItemCreateRequest {
                session_id: fixture.session_id,
                retry_turn: None,
                first_send: None,
                to: None,
                mentions: Vec::new(),
                file_mentions: Vec::new(),
                agents: Vec::new(),
                workspace_id: None,
                client_idempotency_key: key,
                content: MessageText::new("Look again".to_owned()).expect("a test message"),
                attachments: None,
                skills: None,
                replaces_queue_item_id: None,
                answers_question_id: None,
                picked_labels: None,
                output_speed_for_turn: None,
            },
            DeviceId::new("device-1".to_owned()).expect("a test device id"),
        )
        .await
        .expect("the repeated send answers the saved one");

    assert!(
        matches!(
            answer,
            AgentQueueItemCreateResponse::Queued { queue_item_id, .. } if queue_item_id == item_id
        ),
        "{answer:?}"
    );
    assert_eq!(fixture.count_items(), 1);
}

// A plan message on a session with no live run opens a run of its own at once, through the driver
// as a message of its words alone, and reads admitted; its transcript row is `user.message.sent`
// naming the verdict's device as its actor and carrying the plan, with no voice origin. Killed by
// a plan message opened as a review, a row naming another actor, one without the plan, and the
// plan put on the message's origin.
#[tokio::test]
async fn a_plan_message_at_rest_opens_a_run_of_its_own_recorded_with_its_plan() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let plan_id = new_plan_id();

    let item_id = fixture
        .send_plan_message(plan_id, PlanMessageKind::Build, client_key())
        .await;
    fixture.queue.stop().await;

    let item = fixture.stored_item(item_id);
    let run_id = item
        .target_run_id
        .expect("the plan message waits for its run");
    assert_eq!(calls.starts(), [(run_id, item_id)]);
    assert_eq!(calls.opening_items(), [plan_message_opening()]);
    assert_eq!(item.state, RecordedQueueItemState::Admitted);
    let sent = fixture.sent_message_payload(item_id);
    assert_eq!(sent["actor"], json!(VERDICT_DEVICE));
    assert_eq!(sent["deviceId"], json!(VERDICT_DEVICE));
    assert_eq!(sent["message"], json!("Build it"));
    assert_eq!(
        sent["planMessage"],
        json!({ "planId": plan_id, "kind": "build" })
    );
    assert!(sent.get("origin").is_none(), "{sent}");
}

// A person's removal of a waiting build message is admitted as any message of theirs and reads
// canceled, while one of a hand-off's seed is refused `agent.queueItem.changeRefused`,
// `handOffSeed`, the seed still waiting and nothing written. Killed by a seed a person cancels,
// and by a build message's removal refused as a seed's.
#[tokio::test]
async fn a_person_removes_a_build_message_but_never_a_hand_off_s_seed() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    fixture.insert_run("running").await;
    let build_id = fixture
        .send_plan_message(new_plan_id(), PlanMessageKind::Build, client_key())
        .await;
    let seed_id = fixture
        .send_plan_message(new_plan_id(), PlanMessageKind::Seed, client_key())
        .await;

    fixture
        .cancel_item(build_id)
        .await
        .expect("the build message is removed");
    let events = fixture.count_events(None, None);
    let seed_canceled = fixture.cancel_item(seed_id).await;
    fixture.queue.stop().await;

    assert_eq!(
        fixture.stored_state(build_id),
        RecordedQueueItemState::Canceled
    );
    let Err(QueueError::Refused(DomainError { code, detail, .. })) = seed_canceled else {
        panic!("the seed's removal is refused, got {seed_canceled:?}");
    };
    assert_eq!(code, RefusalCode::AgentQueueItemChangeRefused);
    assert_eq!(
        detail.expect("the refusal names its reason")["reason"],
        json!("handOffSeed")
    );
    assert_eq!(
        fixture.stored_state(seed_id),
        RecordedQueueItemState::Queued
    );
    assert_eq!(fixture.count_events(None, None), events);
}

// A compaction asked at rest holds the lead while the driver compacts: a message sent meanwhile
// starts its run only once the compaction answers. A compaction the driver refuses while the
// lead's turn runs is answered held on the lead's queue, waiting for that run, and at the run's
// end it is compacted through the driver ahead of the next run's opening, with no run started for
// it; the run's end asks it once while the turn still runs, and it is asked again only once the
// driver's turn changes. Killed by a compaction at rest that holds no lead, whose message's run
// starts while it compacts, by a start that does not run the compaction first, which never reaches
// the driver, and by a held compaction asked again with no change, on a timer or by its own ask.
#[tokio::test]
async fn a_compaction_held_during_a_turn_runs_at_its_end_ahead_of_the_next_start() {
    let rest_calls = Arc::new(DriverCalls::default());
    let at_rest = fixture(recording_driver(&rest_calls)).await;
    at_rest.offer_compaction();
    // A run that ran left the session a conversation, so the compaction reaches the driver.
    let ended_run_id = at_rest.insert_run("running").await;
    at_rest.set_run_state(ended_run_id, "completed");
    let rest_compaction = rest_calls.compaction_pause.arm();
    let compacting = tokio::spawn({
        let queue = Arc::clone(&at_rest.queue);
        let request = compaction_request(at_rest.session_id);
        async move {
            queue
                .compact_context(request, CancellationToken::new().into())
                .await
        }
    });
    timeout(WAIT, rest_compaction.reached)
        .await
        .expect("the compaction at rest reaches the driver")
        .expect("the compaction waits");
    let rest_message_id = timeout(WAIT, at_rest.send())
        .await
        .expect("the send answers")
        .expect("the send is saved");
    sleep(HELD_WATCH).await;
    let starts_while_compacting_at_rest = rest_calls.starts();
    rest_compaction
        .release
        .send(())
        .expect("the compaction waits");
    let compacted_at_rest = timeout(WAIT, compacting)
        .await
        .expect("the compaction at rest answers")
        .expect("the compaction's task ends")
        .expect("the compaction applies");
    timeout(WAIT, at_rest.queue.stop())
        .await
        .expect("the message's start settles");

    assert_eq!(compacted_at_rest, SessionContextCompactResponse::Applied {});
    assert!(
        starts_while_compacting_at_rest.is_empty(),
        "{starts_while_compacting_at_rest:?}"
    );
    let rest_run_id = at_rest
        .stored_item(rest_message_id)
        .target_run_id
        .expect("the message waits for a run");
    assert_eq!(rest_calls.starts(), [(rest_run_id, rest_message_id)]);

    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    fixture.offer_compaction();
    let run_id = fixture.insert_run("running").await;

    calls.is_turn_in_flight.store(true, Ordering::SeqCst);
    let held = timeout(
        WAIT,
        fixture.queue.compact_context(
            compaction_request(fixture.session_id),
            CancellationToken::new().into(),
        ),
    )
    .await
    .expect("the compaction answers")
    .expect("the compaction is held");
    let SessionContextCompactResponse::Held { queue_item_id } = held else {
        panic!("a compaction behind a running turn is held, not {held:?}");
    };
    let held_item = fixture.stored_item(queue_item_id);

    fixture.set_run_state(run_id, "completed");
    fixture
        .queue
        .lifecycle
        .settle_ended_run(fixture.session_id, run_id);
    timeout(WAIT, async {
        while calls.compactions.load(Ordering::SeqCst) < 2 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the run's end asks the held compaction");
    sleep(HELD_WATCH).await;
    let settled_asks = calls.compactions.load(Ordering::SeqCst);
    sleep(HELD_WATCH).await;
    let asks_while_the_turn_runs = calls.compactions.load(Ordering::SeqCst);
    let compaction = calls.compaction_pause.arm();
    let start = calls.start_pause.arm();
    calls.is_turn_in_flight.store(false, Ordering::SeqCst);
    calls.turn_changes.notify_one();
    timeout(WAIT, compaction.reached)
        .await
        .expect("the run's end compacts")
        .expect("the compaction reaches the driver");
    let message_id = timeout(WAIT, fixture.send())
        .await
        .expect("the send answers")
        .expect("the send is saved");
    compaction.release.send(()).expect("the compaction waits");
    timeout(WAIT, start.reached)
        .await
        .expect("the message's run starts")
        .expect("the start reaches the driver");
    start.release.send(()).expect("the start waits");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the start settles");

    assert_eq!(held_item.target_run_id, Some(run_id));
    assert!(matches!(held_item.body, QueueItemBody::Compaction {}));
    assert_eq!(held_item.state, RecordedQueueItemState::Queued);
    let next_run_id = fixture
        .stored_item(message_id)
        .target_run_id
        .expect("the message waits for a run");
    assert_ne!(next_run_id, run_id);
    assert_eq!(calls.starts(), [(next_run_id, message_id)]);
    assert_eq!(asks_while_the_turn_runs, settled_asks);
    assert_eq!(
        calls.compactions.load(Ordering::SeqCst),
        asks_while_the_turn_runs + 1
    );
    assert_eq!(
        fixture.stored_state(queue_item_id),
        RecordedQueueItemState::Admitted
    );
}

// A held compaction the driver refuses because the session's process went, while the queue still
// counts that process open, has the queue forget it and open the session again, which resumes its
// conversation, and is compacted then, instead of waiting on a change the gone process already
// raised. Killed by the forget dropped, where the compaction waits on a process that stays down
// and is never asked again.
#[tokio::test]
async fn a_held_compaction_whose_process_went_opens_it_again_and_runs() {
    let calls = Arc::new(DriverCalls::default());
    let mut driver = recording_driver(&calls);
    let reviving = Arc::clone(&calls);
    driver.expect_resume_session().returning(move |params| {
        reviving.is_process_down.store(false, Ordering::SeqCst);
        resumed_with_runs_waiting(params)
    });
    let fixture = fixture(driver).await;
    fixture.offer_compaction();
    let run_id = fixture.insert_run("running").await;
    calls.is_turn_in_flight.store(true, Ordering::SeqCst);
    let held = timeout(
        WAIT,
        fixture.queue.compact_context(
            compaction_request(fixture.session_id),
            CancellationToken::new().into(),
        ),
    )
    .await
    .expect("the compaction answers")
    .expect("the compaction is held");
    let SessionContextCompactResponse::Held { queue_item_id } = held else {
        panic!("a compaction behind a running turn is held, not {held:?}");
    };

    // The turn ends and the process goes with it, before the queue hears it gone.
    calls.is_turn_in_flight.store(false, Ordering::SeqCst);
    calls.is_process_down.store(true, Ordering::SeqCst);
    fixture.set_run_state(run_id, "completed");
    fixture
        .queue
        .lifecycle
        .settle_ended_run(fixture.session_id, run_id);
    timeout(WAIT, async {
        while fixture.stored_state(queue_item_id) != RecordedQueueItemState::Admitted {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the held compaction runs once its session is opened again");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the queue's work settles");

    assert!(!calls.is_process_down.load(Ordering::SeqCst));
    // Asked behind the turn, refused for the gone process, then compacted on the one reopened.
    assert_eq!(calls.compactions.load(Ordering::SeqCst), 3);
}

// A held compaction whose command holds the session's turn hands the message waiting behind it
// for after that turn, and the run it waits for gives way rather than start with it; a hand the
// driver refuses, nothing sent, leaves the message to open the run. Killed by handing nothing (the
// run then opens its own turn after the compaction), by handing before the turn changes, by
// handing for the running turn rather than after it, by the run's start taking the handed message
// anyway (the provider would run it twice), and by marking a refused one not delivered.
#[rstest]
#[case::taken(false)]
#[case::refused(true)]
#[tokio::test]
async fn a_held_compaction_hands_the_message_behind_it_once_its_command_holds_the_turn(
    #[case] is_refused: bool,
) {
    let calls = Arc::new(DriverCalls::default());
    calls
        .is_next_turn_handed_during_turn
        .store(true, Ordering::SeqCst);
    calls
        .refused_steers_left
        .store(usize::from(is_refused), Ordering::SeqCst);
    let fixture = fixture(recording_driver(&calls)).await;
    fixture.offer_compaction();
    let ended_run_id = fixture.insert_run("running").await;
    fixture.set_run_state(ended_run_id, "completed");
    let run_id = fixture.insert_run("queued").await;
    let compaction_id = fixture
        .queue_body(run_id, QueueItemBody::Compaction {})
        .await;
    let message_id = fixture.queue_message(run_id).await;
    let compaction = calls.compaction_pause.arm();

    let reconciled = fixture.queue.lifecycle.reconcile(fixture.session_id);
    timeout(WAIT, compaction.reached)
        .await
        .expect("the run's start compacts first")
        .expect("the compaction reaches the driver");
    sleep(HELD_WATCH).await;
    let steers_before_the_turn_changes = calls.steers();
    calls.turn_changes.notify_one();
    timeout(WAIT, async {
        while calls.steers().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the message is handed behind the compaction");
    compaction.release.send(()).expect("the compaction waits");
    timeout(WAIT, async {
        while fixture.stored_state(compaction_id) == RecordedQueueItemState::Queued {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the compaction's end is written");
    sleep(HELD_WATCH).await;
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the run's start settles, or gives up its wait at the stop");
    drop(reconciled);

    assert!(
        steers_before_the_turn_changes.is_empty(),
        "{steers_before_the_turn_changes:?}"
    );
    assert_eq!(calls.steers(), [(message_id, false)]);
    assert_eq!(
        fixture.stored_state(compaction_id),
        RecordedQueueItemState::Admitted
    );
    if is_refused {
        assert_eq!(calls.starts(), [(run_id, message_id)]);
        assert_eq!(
            fixture.stored_state(message_id),
            RecordedQueueItemState::Admitted
        );
    } else {
        assert!(calls.starts().is_empty(), "{:?}", calls.starts());
        assert_eq!(
            fixture.stored_state(message_id),
            RecordedQueueItemState::Queued
        );
        assert_eq!(fixture.run_state(run_id), "queued");
    }
}

impl Fixture {
    /// Has the first provider's driver offer compaction beside the resume every test's offers.
    fn offer_compaction(&self) {
        record_first_provider_capabilities(
            &self.queue.providers,
            &[
                DriverCapabilityFlag::Resume,
                DriverCapabilityFlag::ContextCompaction,
            ],
        );
    }

    /// Queues a review of the session's staged set under `key` as `session.codeReview.start` does,
    /// and answers the queued item's id.
    async fn queue_review(&self, key: ClientUuid) -> QueueItemId {
        let queued = timeout(
            WAIT,
            self.queue.queue_review(SessionCodeReviewStartRequest {
                session_id: self.session_id,
                client_idempotency_key: key,
                target: SessionReviewTarget::Staged,
            }),
        )
        .await
        .expect("the review answers")
        .expect("the review is queued");
        queue_item_id_of(&queued)
    }

    /// Sends again, or edits, the item `replaces` as a person's send naming it does, and answers
    /// the send. Fails as the queue refuses it.
    async fn replace_item(
        &self,
        replaces: QueueItemId,
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        self.replace_item_carrying(replaces, |_| {}).await
    }

    /// Sends again the item `replaces` with what `carry` adds to the send, and answers the send.
    pub(super) async fn replace_item_carrying(
        &self,
        replaces: QueueItemId,
        carry: impl FnOnce(&mut AgentQueueItemCreateRequest),
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        let mut request = AgentQueueItemCreateRequest {
            session_id: self.session_id,
            retry_turn: None,
            first_send: None,
            to: None,
            mentions: Vec::new(),
            file_mentions: Vec::new(),
            agents: Vec::new(),
            workspace_id: None,
            client_idempotency_key: client_key(),
            content: MessageText::new("Look again".to_owned()).expect("a test message"),
            attachments: None,
            skills: None,
            replaces_queue_item_id: Some(replaces),
            answers_question_id: None,
            picked_labels: None,
            output_speed_for_turn: None,
        };
        carry(&mut request);
        timeout(
            WAIT,
            self.queue.create(
                request,
                DeviceId::new("device-1".to_owned()).expect("a test device id"),
            ),
        )
        .await
        .expect("the send answers")
    }

    /// The session's one stored review.
    fn stored_review(&self) -> QueueItemRecord {
        let item_id = self
            .database
            .reader()
            .query_row(
                "SELECT id FROM queue_items WHERE json_extract(payload, '$.kind') = 'review'",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("the test reads its one review");
        self.stored_item(QueueItemId::new(&item_id).expect("a stored id is a queue item id"))
    }
}

impl Fixture {
    /// Sends the daemon's plan message of `kind` for `plan_id` under `key`, for the verdict of
    /// [`VERDICT_DEVICE`], and answers the queued item's id.
    pub(super) async fn send_plan_message(
        &self,
        plan_id: PlanId,
        kind: PlanMessageKind,
        key: ClientUuid,
    ) -> QueueItemId {
        let words = FreeFormText::new(PLAN_MESSAGE_TEXT.to_owned()).expect("a test message");
        let (source_session_id, prompt) = match kind {
            PlanMessageKind::Build => (None, PlanPrompt::Build(words)),
            PlanMessageKind::Seed => {
                let source = self.record_hand_off(plan_id, key.clone()).await;
                let folder = sidekicks_store::data_folder::session_storage_folder(
                    self.home.path(),
                    &self.session_id,
                );
                std::fs::create_dir_all(&folder).expect("the session's storage is ready");
                std::fs::write(
                    folder.join(sidekicks_provider::hand_over::PLANNING_TRANSCRIPT_FILE_NAME),
                    "The planning conversation.",
                )
                .expect("the seed has a retained transcript");
                (
                    Some(source),
                    PlanPrompt::Seed {
                        markdown: SeedMarkdown::Original(words.into()),
                    },
                )
            }
        };
        let queued = timeout(
            WAIT,
            self.queue.send_plan_message(
                self.session_id,
                PlanMessage {
                    plan_id,
                    kind,
                    seed_artifact_id: (kind == PlanMessageKind::Seed).then(|| {
                        ArtifactId::try_from(mint_uuid_v7())
                            .expect("a minted UUID is an artifact id")
                    }),
                    source_session_id,
                },
                prompt,
                key,
                DeviceId::new(VERDICT_DEVICE.to_owned()).expect("a test device id"),
                (
                    SessionEventDraft::of_session(
                        self.session_id,
                        &match kind {
                            PlanMessageKind::Build => {
                                SessionEvent::PlanAccepted(PlanAcceptedPayload {
                                    plan_id,
                                    session_id: self.session_id,
                                    device_id: DeviceId::new(VERDICT_DEVICE.to_owned())
                                        .expect("a device"),
                                })
                            }
                            PlanMessageKind::Seed => {
                                SessionEvent::PlanHandOffCompleted(PlanHandOffCompletedPayload {
                                    plan_id,
                                    fresh_session_id: self.session_id,
                                })
                            }
                        },
                    )
                    .expect("the verdict is valid"),
                    SessionEventLinkage::default(),
                ),
            ),
        )
        .await
        .expect("the plan message answers")
        .expect("the plan message is queued");
        queue_item_id_of(&queued)
    }

    /// Removes the lead's item `item_id` as a person's removal does.
    async fn cancel_item(&self, item_id: QueueItemId) -> Result<(), QueueError> {
        timeout(
            WAIT,
            self.queue.cancel(AgentQueueItemCancelRequest {
                queue_item_id: item_id,
                return_to_draft: false,
                child_handle: None,
            }),
        )
        .await
        .expect("the removal answers")
        .map(|_| ())
    }

    /// The `user.message.sent` payload recorded for `item_id`.
    pub(super) fn sent_message_payload(&self, item_id: QueueItemId) -> serde_json::Value {
        let payload: String = self
            .database
            .reader()
            .query_row(
                "SELECT payload FROM session_events
                 WHERE type = 'user.message.sent'
                   AND json_extract(payload, '$.queueItemId') = ?1",
                [item_id.to_string()],
                |row| row.get(0),
            )
            .expect("the test reads the item's transcript row");
        serde_json::from_str(&payload).expect("a stored payload is JSON")
    }
}

/// The id of the item a queued send answers.
pub(super) fn queue_item_id_of(queued: &AgentQueueItemCreateResponse) -> QueueItemId {
    match queued {
        AgentQueueItemCreateResponse::Queued { queue_item_id, .. }
        | AgentQueueItemCreateResponse::Admitted { queue_item_id, .. } => *queue_item_id,
        other @ (AgentQueueItemCreateResponse::Superseded { .. }
        | AgentQueueItemCreateResponse::Canceled { .. }
        | AgentQueueItemCreateResponse::NotDelivered { .. }
        | AgentQueueItemCreateResponse::HandedBack { .. }) => {
            panic!("the send waits or is admitted: {other:?}")
        }
    }
}

/// A compaction of `session_id`'s conversation under a fresh key.
fn compaction_request(session_id: SessionId) -> SessionContextCompactRequest {
    SessionContextCompactRequest {
        session_id,
        client_idempotency_key: client_key(),
    }
}

/// A new plan's id.
pub(super) fn new_plan_id() -> PlanId {
    PlanId::try_from(mint_uuid_v7()).expect("a minted UUID is a plan id")
}

/// The opening a plan message's run starts with: its words alone.
fn plan_message_opening() -> RunOpeningItem {
    RunOpeningItem::Message {
        content: MessageText::new(PLAN_MESSAGE_TEXT.to_owned()).expect("a test message"),
        attachments: Vec::new(),
        skills: Vec::new(),
    }
}
