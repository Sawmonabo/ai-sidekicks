//! Hands: each takes its place on the chain before its call returns, none sends again a message
//! settled after its read, a tool boundary never makes the provider's reader wait, an interrupt's
//! hold stops every hand queued behind it and waits out one in flight, a message sent while the
//! run waits on the person goes as its next turn, and a review goes behind the running turn.

use std::pin::pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use rstest::rstest;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemNotDeliveredReason};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_provider::driver::message_handing::{HandMoment, MessageHanding, NextTurnHandMoment};
use sidekicks_provider::driver::ports::{
    MessageGivenBackListener as _, MessageRefusedListener as _, MessageTakenListener as _,
};
use sidekicks_provider::driver::run_control::{InterruptPendingChoice, RunToolBoundary, SteerRank};
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_session::driver_resolution::read_run_driver;
use sidekicks_session::interventions::interrupt_queue::InterruptChoice;
use sidekicks_session::queue_store::test_items::{self, words};
use sidekicks_session::queue_store::{QueueItemBody, RecordedQueueItemState};
use sidekicks_session::run::engine::test_fixture::insert_run;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::{
    HANDS_AT_ONCE, HANDS_AT_TOOL_BOUNDARY, WAIT, applied, continued_ids, count_steers,
    driver_handing, fixture, hand, hold_chain, insert_item, intervention_id, release_chain,
    set_run_state, settle, steered_item, stored_item,
};
use crate::delivery::{DeliveryError, InterruptHoldRelease};

/// An interrupt's choice that leaves the waiting messages waiting.
const KEEP_WAITING: InterruptChoice = InterruptChoice {
    pending: InterruptPendingChoice::KeepWaiting,
    deliver_first: None,
};

/// The person's choice an interrupt holds the run with.
#[derive(Clone, Copy, Debug)]
enum HeldChoice {
    NextTurn,
    NextTurnWithAMessageFirst,
    ReturnToDraft,
}

/// What the provider reports of a message it was handed, through the queue's listener ports.
#[derive(Clone, Copy, Debug)]
enum ProviderReport {
    Taken,
    Refused,
}

// A handed message its provider took reads admitted, and one it refused reads not delivered with
// the hook's words; either way its hand is let go, so the next message is handed. Killed by
// keeping the hand, and by either listener settling the other's report.
#[rstest]
#[case::taken(ProviderReport::Taken)]
#[case::refused(ProviderReport::Refused)]
#[tokio::test]
async fn a_handed_message_the_provider_settles_reads_its_settlement_and_lets_its_hand_go(
    #[case] report: ProviderReport,
) {
    let mut driver = driver_handing(HANDS_AT_ONCE);
    let steers = count_steers(&mut driver);
    let fixture = fixture(driver).await;
    let item = insert_item(&fixture).await;
    hand(&fixture).await;
    settle(&fixture).await;
    let reason = QueueItemNotDeliveredReason::RefusedByHook {
        words: Some(
            FreeFormText::new("No secrets in prompts".to_owned()).expect("the hook's words"),
        ),
    };

    let message_id = item.id.text();
    let settled = match report {
        ProviderReport::Taken => {
            fixture
                .delivery
                .message_taken(fixture.session_id, message_id.as_str(), fixture.run_id);
            RecordedQueueItemState::Admitted
        }
        ProviderReport::Refused => {
            fixture.delivery.message_refused(
                fixture.session_id,
                message_id.as_str(),
                reason.clone(),
            );
            RecordedQueueItemState::NotDelivered { reason }
        }
    };
    settle(&fixture).await;
    let next = insert_item(&fixture).await;
    hand(&fixture).await;
    settle(&fixture).await;

    assert_eq!(stored_item(&fixture, item.id).state, settled);
    assert!(!fixture.delivery.is_handed(&item.id));
    assert!(fixture.delivery.is_handed(&next.id));
    assert_eq!(steers.load(Ordering::SeqCst), 2);
}

// A handed message its provider let go unsent waits again: a running run whose provider takes
// messages at once is handed it again, while a pausing one, or one whose provider takes messages
// at a tool boundary, is handed nothing, so the run's continue or its next boundary takes it.
// Killed by keeping the hand, and by giving it back without handing the run's waiting messages
// again (the at-once running case).
#[rstest]
#[case::running(HANDS_AT_ONCE, RunState::Running)]
#[case::pausing(HANDS_AT_ONCE, RunState::Pausing)]
#[case::at_a_tool_boundary(HANDS_AT_TOOL_BOUNDARY, RunState::Running)]
#[tokio::test]
async fn a_message_the_provider_gives_back_waits_again_and_an_at_once_running_run_takes_it(
    #[case] handing: MessageHanding,
    #[case] state: RunState,
) {
    let mut driver = driver_handing(handing);
    let steers = count_steers(&mut driver);
    let fixture = fixture(driver).await;
    let item = insert_item(&fixture).await;
    match handing.hands_at {
        HandMoment::AtOnce => hand(&fixture).await,
        HandMoment::AtToolBoundary => {
            let deps = &fixture.delivery.shared.deps;
            let driver =
                read_run_driver::<DeliveryError>(&deps.pool, &deps.providers, fixture.run_id)
                    .await
                    .expect("the run's driver is read");
            let hold = fixture.session_lock.hold_session(fixture.session_id).await;
            fixture
                .delivery
                .hand_at_boundary(&hold, fixture.run_id, driver, handing)
                .await
                .expect("the boundary's steer is queued");
        }
    }
    settle(&fixture).await;
    assert!(fixture.delivery.is_handed(&item.id));
    set_run_state(&fixture, state);

    fixture
        .delivery
        .message_given_back(fixture.session_id, item.id.text().as_str());
    settle(&fixture).await;
    let tasks = &fixture.delivery.shared.tasks;
    tasks.close();
    timeout(WAIT, tasks.wait())
        .await
        .expect("the hand after the give-back ends");

    assert_eq!(
        stored_item(&fixture, item.id).state,
        RecordedQueueItemState::Queued
    );
    if state == RunState::Running && handing.hands_at == HandMoment::AtOnce {
        assert!(fixture.delivery.is_handed(&item.id));
        assert_eq!(steers.load(Ordering::SeqCst), 2);
    } else {
        assert!(!fixture.delivery.is_handed(&item.id));
        assert_eq!(steers.load(Ordering::SeqCst), 1);
        assert_eq!(continued_ids(&fixture).await, [item.id]);
    }
}

// Killed by a hand that joins the chain from a task of its own: a gate joined as soon as the
// hand's call returns then runs ahead of the hand.
#[tokio::test]
async fn a_hand_takes_its_place_on_the_chain_before_its_call_returns() {
    let mut driver = driver_handing(HANDS_AT_ONCE);
    let steered = record_steers(&mut driver);
    let fixture = fixture(driver).await;
    let item = insert_item(&fixture).await;
    let (release, holder) = hold_chain(&fixture).await;

    hand(&fixture).await;
    let seen = Arc::clone(&steered);
    let mut gate = pin!(
        fixture
            .delivery
            .run_between_hands(fixture.session_id, async move { steers_of(&seen) })
    );
    assert!(futures::poll!(&mut gate).is_pending());
    release_chain(release, holder).await;
    let steered_before_the_gate = timeout(WAIT, gate).await.expect("the gate gets its turn");

    assert_eq!(steered_before_the_gate, [(item.id, SteerRank::NextStep)]);
}

// A provider's event reader asking for a tool boundary's hand is answered while the session lock
// is held, and the hand goes once the lock is free. Killed by taking the session lock in the call.
#[tokio::test]
async fn a_tool_boundary_answers_its_caller_while_the_session_lock_is_held() {
    let mut driver = driver_handing(HANDS_AT_TOOL_BOUNDARY);
    let steers = count_steers(&mut driver);
    let fixture = fixture(driver).await;
    insert_item(&fixture).await;
    let boundary = RunToolBoundary {
        session_id: fixture.session_id,
        run_id: fixture.run_id,
    };

    let hold = fixture.session_lock.hold_session(fixture.session_id).await;
    let answered = timeout(WAIT, fixture.delivery.on_tool_boundary(boundary)).await;
    let steers_under_the_lock = steers.load(Ordering::SeqCst);
    drop(hold);
    let tasks = &fixture.delivery.shared.tasks;
    tasks.close();
    timeout(WAIT, tasks.wait())
        .await
        .expect("the boundary's hand ends");

    answered
        .expect("the call answers while the lock is held")
        .expect("the boundary's driver is read");
    assert_eq!(steers_under_the_lock, 0);
    assert_eq!(steers.load(Ordering::SeqCst), 1);
}

// A second interrupt failing while the first is unanswered lets go of its own hold only: the run
// stays held, so a hand to it makes no driver call, until the first lets go. Killed by holds kept
// per run, which the second's release would end.
#[tokio::test]
async fn a_second_interrupt_failing_keeps_the_first_ones_hold() {
    let mut driver = driver_handing(HANDS_AT_ONCE);
    let steers = count_steers(&mut driver);
    let fixture = fixture(driver).await;
    insert_item(&fixture).await;
    let (first, second) = (intervention_id(), intervention_id());
    {
        let hold = fixture.session_lock.hold_session(fixture.session_id).await;
        for intervention_id in [first, second] {
            timeout(
                WAIT,
                fixture.delivery.hold_for_interrupt(
                    &hold,
                    fixture.run_id,
                    intervention_id,
                    KEEP_WAITING,
                ),
            )
            .await
            .expect("no hand is inside its driver call");
        }
    }

    let second_released = fixture
        .delivery
        .release_interrupt_hold(fixture.run_id, second);
    hand(&fixture).await;
    settle(&fixture).await;
    let steers_while_held = steers.load(Ordering::SeqCst);
    let first_released = fixture
        .delivery
        .release_interrupt_hold(fixture.run_id, first);

    assert_eq!(second_released, InterruptHoldRelease::StillHeld);
    assert_eq!(steers_while_held, 0);
    assert_eq!(first_released, InterruptHoldRelease::Released);
}

// An interrupt's hold waits out a hand already inside its driver call, a tool boundary's included,
// and answers once that call returns. Killed by not waiting for the hand in flight, or by a hand
// that never marks its run in flight.
#[rstest]
#[case::a_hand(HANDS_AT_ONCE)]
#[case::a_tool_boundary(HANDS_AT_TOOL_BOUNDARY)]
#[tokio::test]
async fn an_interrupt_hold_waits_out_a_hand_inside_its_driver_call(
    #[case] handing: MessageHanding,
) {
    let (driver, mut steered, release_steer) = driver_holding_first_steer(handing);
    let fixture = fixture(driver).await;
    insert_item(&fixture).await;
    match handing.hands_at {
        HandMoment::AtOnce => hand(&fixture).await,
        HandMoment::AtToolBoundary => fixture
            .delivery
            .on_tool_boundary(RunToolBoundary {
                session_id: fixture.session_id,
                run_id: fixture.run_id,
            })
            .await
            .expect("the boundary's driver is read"),
    }
    timeout(WAIT, steered.recv())
        .await
        .expect("the hand steers");

    let hold = fixture.session_lock.hold_session(fixture.session_id).await;
    let mut holding = pin!(fixture.delivery.hold_for_interrupt(
        &hold,
        fixture.run_id,
        intervention_id(),
        KEEP_WAITING
    ));
    let early = timeout(Duration::from_millis(100), &mut holding).await;
    release_steer
        .send(())
        .expect("the steer waits to be released");
    let settled = timeout(WAIT, holding).await;

    assert!(
        early.is_err(),
        "the hold waits while the steer is in flight"
    );
    assert!(settled.is_ok(), "the hold answers once the steer returns");
}

// The delivery's stop waits out a hand inside its driver call and answers once that call returns.
// Killed by a stop that does not wait for the chains' tasks.
#[tokio::test]
async fn a_stop_waits_out_a_hand_inside_its_driver_call() {
    let (driver, mut steered, release_steer) = driver_holding_first_steer(HANDS_AT_ONCE);
    let fixture = fixture(driver).await;
    insert_item(&fixture).await;
    hand(&fixture).await;
    timeout(WAIT, steered.recv())
        .await
        .expect("the hand steers");

    fixture.delivery.close();
    let mut stopping = pin!(fixture.delivery.wait());
    let early = timeout(Duration::from_millis(100), &mut stopping).await;
    release_steer
        .send(())
        .expect("the steer waits to be released");
    let stopped = timeout(WAIT, stopping).await;

    assert!(
        early.is_err(),
        "the stop waits while the steer is in flight"
    );
    assert!(stopped.is_ok(), "the stop answers once the steer returns");
}

// A message the provider records as taken between a hand's read of the waiting messages and its
// hand, its outcome written and its hand forgotten in that window, is not handed again: the hand
// reads the messages again. Killed by handing from the read made before the hand was forgotten
// (the message is steered twice).
#[tokio::test]
async fn a_message_settled_after_the_hands_read_is_not_handed_again() {
    let mut driver = driver_handing(HANDS_AT_ONCE);
    let steers = record_steers(&mut driver);
    let fixture = fixture(driver).await;
    let item_id = insert_item(&fixture).await.id;
    hand(&fixture).await;
    settle(&fixture).await;
    let reader = fixture.database.reader();
    let delivery = fixture.delivery.clone();
    fixture.openings.after_next_read(move || {
        reader
            .execute(
                "UPDATE queue_items SET state = 'admitted' WHERE id = ?1",
                [item_id.text().as_str()],
            )
            .expect("the test records the message taken");
        delivery.forget(&[item_id]);
    });

    hand(&fixture).await;
    settle(&fixture).await;

    assert_eq!(steers_of(&steers), [(item_id, SteerRank::NextStep)]);
}

// A message sent while the run waits on the person goes as its next turn: on a provider that
// takes such a message during the turn it is handed at once, marked for after the turn, the
// messages queued ahead of it with it, and one behind a compaction waits, since the compaction
// runs first; the provider's process keeps it past the run's end, so that end queues no run for
// it, and the turn the provider starts with it takes it. On a provider that takes it only at the
// turn's end it waits. Killed by holding it on the first provider, where a job that came due would
// take the next turn, by handing it into the running turn, by handing a message ahead of the
// compaction it waits behind, by letting it go at the run's end, or by refusing it to the run of
// the provider's own turn.
#[rstest]
#[case::during_the_turn(NextTurnHandMoment::DuringTurn)]
#[case::at_the_turns_end(NextTurnHandMoment::AtTurnEnd)]
#[tokio::test]
async fn a_message_sent_while_the_run_waits_on_the_person_goes_as_its_next_turn(
    #[case] moment: NextTurnHandMoment,
) {
    let is_handed_during_the_turn = matches!(moment, NextTurnHandMoment::DuringTurn);
    let mut driver = driver_handing(MessageHanding {
        hands_next_turn_at: moment,
        kept_by_process: is_handed_during_the_turn,
        ..HANDS_AT_ONCE
    });
    let steers = record_steers(&mut driver);
    let fixture = fixture(driver).await;
    set_run_state(&fixture, RunState::WaitingForInput);
    let earlier = insert_item(&fixture).await;
    let sent = insert_item(&fixture).await;
    let writer = &fixture.log.writer;
    let (session_id, run_id) = (fixture.session_id, fixture.run_id);
    test_items::insert_item(writer, session_id, run_id, QueueItemBody::Compaction {}).await;
    let behind = test_items::insert_item(
        writer,
        session_id,
        run_id,
        QueueItemBody::Message(words("After the compaction")),
    )
    .await;

    let hold = fixture.session_lock.hold_session(session_id).await;
    fixture
        .delivery
        .accept_send(&hold, &sent, run_id)
        .await
        .expect("the send is taken");
    drop(hold);
    settle(&fixture).await;

    let expected = match moment {
        NextTurnHandMoment::DuringTurn => vec![
            (earlier.id, SteerRank::AfterTurn),
            (sent.id, SteerRank::AfterTurn),
        ],
        NextTurnHandMoment::AtTurnEnd => Vec::new(),
    };
    assert_eq!(steers_of(&steers), expected);
    assert!(!fixture.delivery.is_handed(&behind));
    if !is_handed_during_the_turn {
        return;
    }
    set_run_state(&fixture, RunState::Completed);
    fixture.delivery.end_run(session_id, run_id);
    assert!(fixture.delivery.is_handed(&sent.id));
    let turn_run_id = new_run_id();
    insert_run(&fixture.database, session_id, turn_run_id, "running");
    fixture
        .delivery
        .message_taken(session_id, sent.id.text().as_str(), turn_run_id);
    settle(&fixture).await;
    assert_eq!(
        stored_item(&fixture, sent.id).state,
        RecordedQueueItemState::Admitted
    );
}

// While an interrupt holds a running run, a message is handed for its next turn on a provider that
// takes one during the turn only where the person sends the waiting messages on as the next turn
// with none put first: the provider then runs what it holds right after the stopped turn, while
// any other choice has it drop what it holds. Killed by handing under every hold, or under none.
#[rstest]
#[case::next_turn(HeldChoice::NextTurn)]
#[case::next_turn_with_a_message_first(HeldChoice::NextTurnWithAMessageFirst)]
#[case::return_to_draft(HeldChoice::ReturnToDraft)]
#[tokio::test]
async fn an_interrupt_hold_hands_for_the_next_turn_only_under_a_plain_next_turn_choice(
    #[case] held: HeldChoice,
) {
    let mut driver = driver_handing(MessageHanding {
        hands_next_turn_at: NextTurnHandMoment::DuringTurn,
        kept_by_process: true,
        ..HANDS_AT_TOOL_BOUNDARY
    });
    let steers = record_steers(&mut driver);
    let fixture = fixture(driver).await;
    let item = insert_item(&fixture).await;
    let choice = match held {
        HeldChoice::NextTurn => InterruptChoice {
            pending: InterruptPendingChoice::NextTurn,
            deliver_first: None,
        },
        HeldChoice::NextTurnWithAMessageFirst => InterruptChoice {
            pending: InterruptPendingChoice::NextTurn,
            deliver_first: Some(item.id),
        },
        HeldChoice::ReturnToDraft => InterruptChoice {
            pending: InterruptPendingChoice::ReturnToDraft,
            deliver_first: None,
        },
    };
    {
        let hold = fixture.session_lock.hold_session(fixture.session_id).await;
        timeout(
            WAIT,
            fixture
                .delivery
                .hold_for_interrupt(&hold, fixture.run_id, intervention_id(), choice),
        )
        .await
        .expect("no hand is inside its driver call");
    }

    hand(&fixture).await;
    settle(&fixture).await;

    let expected = match held {
        HeldChoice::NextTurn => vec![(item.id, SteerRank::AfterTurn)],
        HeldChoice::NextTurnWithAMessageFirst | HeldChoice::ReturnToDraft => Vec::new(),
    };
    assert_eq!(steers_of(&steers), expected);
}

/// Answers every steer as sent and records each one's message and where the provider reads it.
fn record_steers(driver: &mut MockProviderDriver) -> Arc<Mutex<Vec<(QueueItemId, SteerRank)>>> {
    let steers = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&steers);
    driver.expect_apply_intervention().returning(move |params| {
        recorded
            .lock()
            .expect("the steers are recorded")
            .push(steered_item(&params));
        async { Ok(applied()) }.boxed()
    });
    steers
}

fn steers_of(steers: &Mutex<Vec<(QueueItemId, SteerRank)>>) -> Vec<(QueueItemId, SteerRank)> {
    steers.lock().expect("the steers are readable").clone()
}

/// A driver handing as `handing` that reports each steer's message and holds the first steer
/// inside its call until the returned sender is sent.
pub(super) fn driver_holding_first_steer(
    handing: MessageHanding,
) -> (
    MockProviderDriver,
    mpsc::UnboundedReceiver<QueueItemId>,
    oneshot::Sender<()>,
) {
    let (called, steered) = mpsc::unbounded_channel();
    let (release_steer, steer_released) = oneshot::channel::<()>();
    let steer_released = Mutex::new(Some(steer_released));
    let mut driver = driver_handing(handing);
    driver.expect_apply_intervention().returning(move |params| {
        called
            .send(steered_item(&params).0)
            .expect("the test reads each steer");
        let released = steer_released
            .lock()
            .expect("the steer's release is readable")
            .take();
        async move {
            if let Some(released) = released {
                released.await.expect("the test releases the steer");
            }
            Ok(applied())
        }
        .boxed()
    });
    (driver, steered, release_steer)
}

// A review of the working tree or the branch goes behind the running turn, for after it, on a
// provider that keeps an item out of the turn for after it, in the queue's order: after the
// messages handed into the turn, or with those for its next turn, and never past a review of the
// staged set, which opens a run of its own. Killed by handing a review into the turn, to a provider
// that keeps nothing for after the turn, or past an item still waiting ahead of it.
#[rstest]
#[case::running_keeps_for_after_turn(RunState::Running, NextTurnHandMoment::DuringTurn)]
#[case::waiting_on_the_person(RunState::WaitingForInput, NextTurnHandMoment::DuringTurn)]
#[case::running_keeps_nothing(RunState::Running, NextTurnHandMoment::AtTurnEnd)]
#[tokio::test]
async fn a_review_goes_behind_the_running_turn_in_the_queues_order(
    #[case] state: RunState,
    #[case] hands_next_turn_at: NextTurnHandMoment,
) {
    let mut driver = driver_handing(MessageHanding {
        hands_next_turn_at,
        kept_by_process: true,
        ..HANDS_AT_ONCE
    });
    let steers = record_steers(&mut driver);
    let fixture = fixture(driver).await;
    set_run_state(&fixture, state);
    let message = insert_item(&fixture).await;
    let review = insert_body(&fixture, review_of(SessionReviewTarget::WorkingTree)).await;
    insert_body(&fixture, review_of(SessionReviewTarget::Staged)).await;
    insert_body(&fixture, review_of(SessionReviewTarget::Branch)).await;

    hand(&fixture).await;
    settle(&fixture).await;

    let expected = match (state, hands_next_turn_at) {
        (RunState::Running, NextTurnHandMoment::DuringTurn) => vec![
            (message.id, SteerRank::NextStep),
            (review, SteerRank::AfterTurn),
        ],
        (_, NextTurnHandMoment::DuringTurn) => vec![
            (message.id, SteerRank::AfterTurn),
            (review, SteerRank::AfterTurn),
        ],
        (_, NextTurnHandMoment::AtTurnEnd) => vec![(message.id, SteerRank::NextStep)],
    };
    assert_eq!(steers_of(&steers), expected);
}

fn review_of(target: SessionReviewTarget) -> QueueItemBody {
    QueueItemBody::Review { target }
}

/// Stores a lead item of `body` waiting for the fixture's run, after those stored before it.
async fn insert_body(fixture: &super::Fixture, body: QueueItemBody) -> QueueItemId {
    test_items::insert_item(
        &fixture.log.writer,
        fixture.session_id,
        fixture.run_id,
        body,
    )
    .await
}
