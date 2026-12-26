//! A plan message's withdrawal once what it carried out ended, on a hand-off's seed: found by its
//! plan whatever key a retry sent it under, canceled while it waits or reads not delivered, and
//! answered as taken once a run took it or starts with it; a late admission of one canceled leaves
//! it canceled, and the session's other messages stay as they were.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::run::queue::{MessageText, PlanMessageKind};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_provider::driver::ports::{
    MessageDispatch, MessageReceipt, MessageTakenListener as _,
};
use sidekicks_session::create::hand_off::{
    HandOffLead, SessionHandOff, delete_unseeded_hand_off_statement, has_hand_off,
    record_hand_off_statement,
};
use sidekicks_session::queue_store::RecordedQueueItemState;
use tokio::time::timeout;

use super::sends::{new_plan_id, queue_item_id_of};
use super::{
    DriverCalls, Fixture, WAIT, client_key, first_provider, fixture, recording_driver, start_failed,
};
use crate::service::withdrawal::CancelOutcome;

// A seed waiting behind a running turn is taken back and reads canceled, its cancel recorded,
// while a person's message waiting beside it stays queued. Killed by a waiting seed left for a
// run to open with, and by the withdrawal taking the person's message with it.
#[tokio::test]
async fn a_waiting_seed_is_canceled_and_the_message_beside_it_stays() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let run_id = fixture.insert_run("running").await;
    let plan_id = new_plan_id();
    let build_id = fixture
        .send_plan_message(plan_id, PlanMessageKind::Build, client_key())
        .await;
    let other_seed_id = fixture
        .send_plan_message(new_plan_id(), PlanMessageKind::Seed, client_key())
        .await;
    let events = fixture.count_events(None, None);
    assert_eq!(fixture.withdraw_seed(plan_id).await, None);
    assert_eq!(fixture.count_events(None, None), events);

    let seed_id = fixture
        .send_plan_message(plan_id, PlanMessageKind::Seed, client_key())
        .await;
    let message_id = fixture.queue_message(run_id).await;

    let withdrawn = fixture.withdraw_seed(plan_id).await;
    fixture.queue.stop().await;

    assert_eq!(withdrawn, Some(CancelOutcome::Canceled));
    assert_eq!(
        fixture.stored_state(seed_id),
        RecordedQueueItemState::Canceled
    );
    assert_eq!(
        fixture.count_events(Some("agent.queueItem.canceled"), Some(seed_id)),
        1
    );
    for item_id in [message_id, build_id, other_seed_id] {
        assert_eq!(
            fixture.stored_state(item_id),
            RecordedQueueItemState::Queued
        );
    }
}

// A seed its retry sent again in its own words, under the retry's key, is found by its plan: the
// retry, not delivered either, reads canceled and the first stays superseded. Killed by the seed
// matched by the key the hand-off sent it under.
#[tokio::test]
async fn a_seed_sent_again_by_its_retry_is_found_by_its_plan() {
    let calls = Arc::new(DriverCalls::default());
    calls.start_failures_left.store(2, Ordering::SeqCst);
    let fixture = fixture(recording_driver(&calls)).await;
    let plan_id = new_plan_id();
    let first_id = fixture
        .send_plan_message(plan_id, PlanMessageKind::Seed, client_key())
        .await;
    let first_run = fixture
        .stored_item(first_id)
        .target_run_id
        .expect("the seed waited for its run");
    timeout(WAIT, fixture.queue.admission.settled(first_run))
        .await
        .expect("the first opening settles");
    let retry_key = client_key();
    let retried = fixture
        .replace_item_carrying(first_id, |request| {
            request.client_idempotency_key = retry_key.clone();
            request.content =
                MessageText::new("Build this plan.".to_owned()).expect("a test message");
        })
        .await
        .expect("the retry is queued");
    let retried_id = queue_item_id_of(&retried);
    let run_id = fixture
        .stored_item(retried_id)
        .target_run_id
        .expect("the seed waited for its run");
    timeout(WAIT, fixture.queue.admission.settled(run_id))
        .await
        .expect("the retry settles");
    assert_eq!(fixture.stored_state(retried_id), start_failed());
    let first = fixture.sent_message_payload(first_id);
    assert!(first.get("clientIdempotencyKey").is_none(), "{first}");
    assert_eq!(
        fixture.sent_message_payload(retried_id)["clientIdempotencyKey"].as_str(),
        Some(retry_key.as_str())
    );

    let withdrawn = fixture.withdraw_seed(plan_id).await;
    fixture.queue.delivery.message_receipt(
        fixture.session_id,
        MessageDispatch {
            item_id: retried_id,
            provider_id: retried_id,
        },
        MessageReceipt::Taken(run_id),
    );
    timeout(WAIT, fixture.queue.delivery.settle(fixture.session_id))
        .await
        .expect("the late admission settles");
    fixture.queue.stop().await;

    assert_eq!(withdrawn, Some(CancelOutcome::Canceled));
    assert_eq!(
        fixture.stored_state(retried_id),
        RecordedQueueItemState::Canceled
    );
    assert_eq!(
        fixture.count_events(Some("agent.queueItem.canceled"), Some(retried_id)),
        1
    );
    assert_eq!(
        fixture.count_events(Some("agent.queueItem.admitted"), Some(retried_id)),
        0
    );
    assert_eq!(
        fixture.stored_state(first_id),
        RecordedQueueItemState::Superseded
    );
}

// A seed its run is starting with is answered as taken while it still reads queued, and the run
// then takes it. Killed by an opening seed canceled under its starting run.
#[tokio::test]
async fn a_seed_a_starting_run_opens_with_is_answered_taken() {
    let calls = Arc::new(DriverCalls::default());
    let start = calls.start_pause.arm();
    let fixture = fixture(recording_driver(&calls)).await;
    let plan_id = new_plan_id();
    let seed_id = fixture
        .send_plan_message(plan_id, PlanMessageKind::Seed, client_key())
        .await;
    timeout(WAIT, start.reached)
        .await
        .expect("the seed's run starts")
        .expect("the start reaches the driver");

    let withdrawn = fixture.withdraw_seed(plan_id).await;
    let state_during_start = fixture.stored_state(seed_id);
    start.release.send(()).expect("the start waits");
    fixture.queue.stop().await;

    assert_eq!(withdrawn, Some(CancelOutcome::Taken));
    assert_eq!(state_during_start, RecordedQueueItemState::Queued);
    assert_eq!(
        fixture.stored_state(seed_id),
        RecordedQueueItemState::Admitted
    );
    let events = fixture.count_events(None, None);
    assert_eq!(
        fixture.withdraw_seed(plan_id).await,
        Some(CancelOutcome::Taken)
    );
    assert_eq!(
        fixture.stored_state(seed_id),
        RecordedQueueItemState::Admitted
    );
    assert_eq!(fixture.count_events(None, None), events);
}

impl Fixture {
    /// Give each seed its hand-off, including a seed beside an older plan's waiting message.
    pub(super) async fn record_hand_off(&self, plan_id: PlanId, key: ClientUuid) -> SessionId {
        let hand_off = SessionHandOff {
            session_id: self.session_id,
            planning_session_id: SessionId::try_from(mint_uuid_v7()).expect("a session id"),
            client_idempotency_key: key,
            plan_id,
            lead: HandOffLead::Inherited(SessionLead {
                provider_name: first_provider(),
                model_id: ProviderToken::new("model".to_owned()).expect("a model"),
                effort: None,
                output_speed: None,
                options: None,
                larger_window: None,
            }),
            permission_level: PermissionLevel::Ask,
            title: "Plan".to_owned(),
            device_id: DeviceId::new("device-verdict".to_owned()).expect("a device"),
        };
        let mut writes = Vec::new();
        if has_hand_off(&self.database.reader(), &self.session_id).expect("the hand-off reads") {
            writes.push(delete_unseeded_hand_off_statement(&self.session_id));
        }
        writes.push(record_hand_off_statement(&hand_off));
        self.log
            .writer
            .write(writes)
            .await
            .expect("the hand-off is recorded");
        hand_off.planning_session_id
    }

    /// Withdraws the session's hand-off seed of `plan_id` as the hand-off's end does.
    async fn withdraw_seed(&self, plan_id: PlanId) -> Option<CancelOutcome> {
        timeout(
            WAIT,
            self.queue
                .withdraw_plan_message(self.session_id, plan_id, PlanMessageKind::Seed),
        )
        .await
        .expect("the withdrawal answers")
        .expect("the withdrawal reads and writes")
    }
}
