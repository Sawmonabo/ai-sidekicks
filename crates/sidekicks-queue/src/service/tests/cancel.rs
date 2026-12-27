//! A person's removal of an item, answered by what it reads: a waiting one is canceled, a queued
//! run left with none ending `stopped`; a failed delivery can be removed for editing.
//! An admission landing first answers it taken.

use rstest::rstest;
use rusqlite::params;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::run::children::AgentChildRunSteerRequest;
use sidekicks_contracts::run::queue::{
    AgentQueueItemCancelRequest, AgentQueueItemCreateResponse, MessageContent,
    QueueItemDeliveryFailureCause, QueueItemId,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_session::agent_tree::agent_queue_handle;
use sidekicks_session::interventions::interrupt_queue::{InterruptQueue, QueuedChildStop};
use sidekicks_session::queue_store::RecordedQueueItemState;

use super::{Fixture, client_key, fixture};
use crate::delivery::run_end::failed_delivery;
use crate::service::withdrawal::CancelOutcome;
use crate::test_items::Form;

/// What the removed item reads when the person removes it.
#[derive(Clone, Copy, Debug)]
enum Removed {
    /// A lead item of this form that reads not delivered.
    LeadNotDelivered(Form),
    /// A helper's message that reads not delivered.
    HelperNotDelivered,
    /// The only message a queued run waits for.
    LastOfQueuedRun,
    /// A lead message read not delivered, which a late admission takes before the cancel writes.
    AdmittedFirst,
}

#[rstest]
#[case::a_lead_message_not_delivered(Removed::LeadNotDelivered(Form::Words("Look again")))]
#[case::a_lead_plan_message_not_delivered(Removed::LeadNotDelivered(Form::PlanMessage))]
#[case::a_helpers_message_not_delivered(Removed::HelperNotDelivered)]
#[case::the_last_message_of_a_queued_run(Removed::LastOfQueuedRun)]
#[case::a_late_admission_first(Removed::AdmittedFirst)]
#[tokio::test]
async fn a_removal_answers_by_what_the_item_reads(#[case] removed: Removed) {
    let fixture = fixture(MockProviderDriver::new()).await;
    let run_state = match removed {
        Removed::LastOfQueuedRun => "queued",
        Removed::LeadNotDelivered(_) | Removed::HelperNotDelivered | Removed::AdmittedFirst => {
            "completed"
        }
    };
    let run_id = fixture.insert_run(run_state).await;
    let form = match removed {
        Removed::LeadNotDelivered(form) => form,
        Removed::HelperNotDelivered => Form::Helper("Look again"),
        Removed::LastOfQueuedRun | Removed::AdmittedFirst => Form::Words("Look again"),
    };
    let item_id = fixture.queue_form(run_id, form).await;
    let child_handle = match removed {
        Removed::HelperNotDelivered => ChildHandle::new("helper".to_owned()),
        Removed::LeadNotDelivered(_) | Removed::LastOfQueuedRun | Removed::AdmittedFirst => None,
    };
    if !matches!(removed, Removed::LastOfQueuedRun) {
        fixture.fail_delivery(item_id).await;
    }

    match removed {
        // The cancel's own write, from the not-delivered read it was given, after the admission.
        Removed::AdmittedFirst => {
            let not_delivered = fixture.stored_item(item_id);
            let recipient = fixture.insert_run("completed").await;
            fixture
                .queue
                .recorder
                .record_late_admission(&not_delivered, recipient, &WireInstant::now())
                .await
                .expect("the late admission lands");
            let taken = fixture
                .queue
                .cancel_undelivered(&not_delivered, None)
                .await
                .expect("a refused cancel re-reads as taken");
            assert!(matches!(taken, CancelOutcome::Taken));
            assert_eq!(
                fixture.stored_state(item_id),
                RecordedQueueItemState::Admitted
            );
            assert_eq!(fixture.stored_item(item_id).target_run_id, Some(recipient));
            assert_eq!(
                fixture.count_events(Some("user.message.moved"), Some(item_id)),
                1
            );
            assert_eq!(
                fixture.count_events(Some("agent.queueItem.canceled"), None),
                0
            );
        }
        Removed::LeadNotDelivered(_) | Removed::HelperNotDelivered | Removed::LastOfQueuedRun => {
            if child_handle.is_some() {
                fixture
                    .queue
                    .cancel(AgentQueueItemCancelRequest {
                        queue_item_id: item_id,
                        return_to_draft: false,
                        child_handle: None,
                    })
                    .await
                    .expect_err("the lead cannot remove the helper's words");
            }
            fixture
                .queue
                .cancel(AgentQueueItemCancelRequest {
                    queue_item_id: item_id,
                    return_to_draft: false,
                    child_handle,
                })
                .await
                .expect("the person can remove this item");
            assert_eq!(
                fixture.stored_state(item_id),
                RecordedQueueItemState::Canceled
            );
            assert_eq!(
                fixture.count_events(Some("agent.queueItem.canceled"), None),
                1
            );
            if matches!(removed, Removed::LastOfQueuedRun) {
                assert_eq!(fixture.run_state(run_id), "stopped");
                assert_eq!(fixture.count_stopped_by_removal(), 1);
                assert_eq!(fixture.count_events(Some("agent.run.failed"), None), 0);
            }
        }
    }
}

impl Fixture {
    /// Moves `item_id` to not delivered as a failed hand does.
    async fn fail_delivery(&self, item_id: QueueItemId) {
        self.queue
            .recorder
            .record_outcome(
                &self.stored_item(item_id),
                failed_delivery(QueueItemDeliveryFailureCause::HandFailed, None),
                &WireInstant::now(),
            )
            .await
            .expect("the test fails the item's delivery");
    }
}

// A stopped child must leave neither a stranded opening nor a route into the lead's turn.
#[tokio::test]
async fn stopping_a_queued_helper_cancels_its_edited_opening_alone() {
    let fixture = fixture(MockProviderDriver::new()).await;
    let lead = fixture.insert_run("paused").await;
    let lead_message = fixture.queue_message(lead).await;
    let child = fixture.insert_run("queued").await;
    let agent = AgentId::try_from(mint_uuid_v7()).expect("a minted agent id");
    let reader = fixture.database.reader();
    reader
        .execute(
            "UPDATE runs SET parent_run_id = ?1, reached_by = 'bridgeRun' WHERE run_id = ?2",
            params![lead.text().as_str(), child.text().as_str()],
        )
        .expect("the queued run belongs to the lead");
    reader
        .execute(
            "UPDATE session_events SET payload = json_set(payload, '$.agentId', ?1)
           WHERE run_id = ?2 AND type = 'agent.run.queued'",
            params![agent.text().as_str(), child.text().as_str()],
        )
        .expect("the queued run names its agent");
    let request = AgentChildRunSteerRequest {
        session_id: fixture.session_id,
        child_handle: agent_queue_handle(agent),
        content: MessageContent::new("Check the change".to_owned()).expect("an instruction"),
        client_idempotency_key: client_key(),
        replaces_queue_item_id: None,
    };
    let device = DeviceId::new("device-1".to_owned()).expect("a device");
    let original = fixture
        .queue
        .steer_child(request.clone(), device.clone())
        .await
        .expect("the steer waits");
    let AgentQueueItemCreateResponse::Queued {
        queue_item_id: first,
        ..
    } = original
    else {
        panic!("the helper has not started");
    };
    let edit = AgentChildRunSteerRequest {
        content: MessageContent::new("Check the latest change".to_owned()).expect("an edit"),
        client_idempotency_key: client_key(),
        replaces_queue_item_id: Some(first),
        ..request
    };
    let changed = fixture
        .queue
        .steer_child(edit.clone(), device.clone())
        .await
        .expect("the edit replaces the steer");
    assert_eq!(
        fixture
            .queue
            .steer_child(edit, device)
            .await
            .expect("a resend"),
        changed
    );
    let AgentQueueItemCreateResponse::Queued {
        queue_item_id: second,
        ..
    } = changed
    else {
        panic!("the edited message still waits");
    };
    assert_eq!(
        fixture
            .queue
            .stop_queued_child(child, None)
            .await
            .expect("the helper stops before admission"),
        QueuedChildStop::Stopped
    );
    assert_eq!(fixture.run_state(child), "stopped");
    assert_eq!(
        fixture.stored_state(first),
        RecordedQueueItemState::Superseded
    );
    assert_eq!(
        fixture.stored_state(second),
        RecordedQueueItemState::Canceled
    );
    assert_eq!(
        fixture.stored_state(lead_message),
        RecordedQueueItemState::Queued
    );
}
