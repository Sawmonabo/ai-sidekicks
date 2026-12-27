//! A provider move gives the first turn exactly one message, even when the driver refuses it.

use std::error::Error;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingSwitchBoundary, AgentBindingSwitchPending, PendingSwitchStatus, SwitchId,
    mint_switch_id,
};
use sidekicks_contracts::provider::driver::declared_loss::DeclaredLossKind;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::registry::test_token;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::driver::test_registry::second_provider;
use sidekicks_provider::hand_over::brief::frame::ComposedBrief;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_session::agents::projection::{
    StoredPendingSwitch, clear_pending_switch, read_session_agents, write_pending_switch,
};
use sidekicks_session::queue_store::RecordedQueueItemState;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use tokio::time::timeout;

use super::{DriverCalls, WAIT, fixture, recording_driver};
use crate::agent_switch::{
    AgentSwitchBoundary, HandOverDelivery, RunHandOver, RunTarget, SettledRunBinding,
};

fn brief() -> Arc<ComposedBrief> {
    Arc::new(ComposedBrief {
        text: "The first part is done.".to_owned(),
        declared_losses: vec![
            DeclaredLossKind::ConversationHistorySummarized,
            DeclaredLossKind::ProviderPrivateReasoning,
        ],
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Preparation {
    Ready,
    Unreadable,
    MissingDriver,
}

struct Move {
    locks: KeyedLock<AgentId>,
    preparation: Preparation,
    brief: Arc<ComposedBrief>,
    driver: Arc<DriverCalls>,
    settlements: Mutex<Vec<(bool, usize)>>,
}

impl AgentSwitchBoundary for Move {
    fn switch_locks(&self) -> &KeyedLock<AgentId> {
        &self.locks
    }

    fn settle_before_run(
        self: Arc<Self>,
        agent_id: AgentId,
        switch_id: SwitchId,
        mut target: RunTarget,
    ) -> BoxFuture<'static, Result<SettledRunBinding, Box<dyn Error + Send + Sync>>> {
        async move {
            if self.preparation == Preparation::Unreadable {
                return Err(Box::<dyn Error + Send + Sync>::from(
                    "the switch could not be read",
                ));
            }
            target.lead.binding = serde_json::from_value(json!({
                "providerName": target.lead.binding.provider_name,
                "providerAccountId":null, "modelId":"next", "effort":"high",
                "outputSpeed":"fast", "largerWindow":200_000,
                "options":[{"id":"targetOption","value":true}]
            }))
            .expect("a target binding");
            if self.preparation == Preparation::MissingDriver {
                target.lead.binding.provider_name = second_provider();
            }
            let hand_over = RunHandOver::new(
                switch_id,
                Arc::clone(&self.brief),
                Box::new(move |taken| {
                    assert!(self.locks.try_acquire(agent_id).is_err());
                    lock(&self.settlements).push((taken, self.driver.starts().len()));
                    async { Ok(()) }.boxed()
                }),
            );
            Ok(SettledRunBinding {
                target,
                hand_over: Some(Arc::new(hand_over)),
            })
        }
        .boxed()
    }
}

#[rstest]
#[case::delivered(Preparation::Ready, false, false)]
#[case::refused(Preparation::Ready, true, false)]
#[case::unreadable_switch(Preparation::Unreadable, false, false)]
#[case::missing_driver(Preparation::MissingDriver, false, false)]
#[case::canceled_while_waiting(Preparation::Ready, false, true)]
#[tokio::test]
async fn the_first_message_carries_the_brief_or_returns_to_the_draft(
    #[case] preparation: Preparation,
    #[case] is_refused: bool,
    #[case] is_canceled: bool,
) {
    let driver = Arc::new(DriverCalls::default());
    driver
        .start_failures_left
        .store(usize::from(is_refused), Ordering::SeqCst);
    let fixture = fixture(recording_driver(&driver)).await;
    let boundary = Arc::new(Move {
        locks: KeyedLock::new(),
        preparation,
        brief: brief(),
        driver: Arc::clone(&driver),
        settlements: Mutex::new(Vec::new()),
    });
    fixture
        .queue
        .admission
        .register_switches(Arc::clone(&boundary) as Arc<_>)
        .expect("the daemon registers once");
    let agent = read_session_agents(&fixture.database.reader(), &fixture.session_id)
        .expect("the session reads")
        .pop()
        .expect("the lead");
    let pending = StoredPendingSwitch {
        effort_toggle: None,
        switch: AgentBindingSwitchPending {
            status: PendingSwitchStatus::Value,
            switch_id: mint_switch_id(),
            applies_at: AgentBindingSwitchBoundary::RunBoundary,
            interrupt_requested: false,
            pending_axes: serde_json::from_value(json!({"modelId":"next","largerWindow":null}))
                .expect("the requested change"),
            replaced_switch_id: None,
        },
        actor: serde_json::from_value(json!("device-1")).expect("the device"),
        interrupt_dispatch: None,
    };
    fixture
        .log
        .writer
        .write(vec![write_pending_switch(&agent.agent_id, &pending)])
        .await
        .expect("the switch waits for the next run");

    let pause = is_canceled.then(|| fixture.queue.admission.head_read_pause.arm());
    let item = fixture.send().await.expect("the send is saved");
    if let Some(pause) = pause {
        timeout(WAIT, pause.reached)
            .await
            .expect("admission reaches the opening")
            .expect("the opening waits");
        let _hold = boundary.locks.acquire(agent.agent_id).await;
        fixture
            .log
            .writer
            .write(vec![clear_pending_switch(
                &agent.agent_id,
                &pending.switch.switch_id,
            )])
            .await
            .expect("the person cancels before the opening is read");
        pause.release.send(()).expect("the opening still waits");
    }
    let run_id = fixture
        .stored_item(item)
        .target_run_id
        .expect("a queued run");
    timeout(WAIT, fixture.queue.admission.settled(run_id))
        .await
        .expect("the opening settles");
    if preparation != Preparation::Ready {
        assert_eq!(driver.starts(), []);
        assert_eq!(fixture.stored_state(item), RecordedQueueItemState::Canceled);
        assert_eq!(fixture.draft_text().as_deref(), Some("Look again"));
        if preparation == Preparation::MissingDriver {
            assert_eq!(*lock(&boundary.settlements), [(false, 0)]);
        } else {
            assert!(lock(&boundary.settlements).is_empty());
        }
        assert_eq!(fixture.run_state(run_id), "failed");
        return;
    }
    assert_eq!(driver.starts(), [(run_id, item)]);
    let starts = lock(&driver.starts);
    let start = &starts[0];
    let RunOpeningItem::Message { content, .. } = &start.opening.item else {
        panic!("a hand-over opens with one message");
    };
    if is_canceled {
        assert!(lock(&boundary.settlements).is_empty());
        assert_eq!(start.origin, OutboundTextOrigin::HumanText);
        assert_eq!(content.as_str(), "Look again");
        assert_eq!(start.model.as_ref(), Some(&agent.binding.model_id));
        assert_eq!(fixture.stored_state(item), RecordedQueueItemState::Admitted);
        return;
    }
    assert_eq!(*lock(&boundary.settlements), [(!is_refused, 1)]);
    assert_eq!(
        content.as_str(),
        boundary.brief.with_persons_message("Look again")
    );
    assert_eq!(start.origin, OutboundTextOrigin::SystemNarration);
    assert_eq!(start.model.as_ref().expect("model").as_str(), "next");
    assert_eq!(
        start.effort,
        Some(RequestedEffort::Level(test_token("high")))
    );
    assert_eq!(start.larger_window.expect("window").get(), 200_000);
    assert_eq!(start.output_speed.as_ref().expect("speed").as_str(), "fast");
    assert_eq!(start.options[0].id.as_str(), "targetOption");
    if is_refused {
        assert_eq!(fixture.stored_state(item), RecordedQueueItemState::Canceled);
        assert_eq!(fixture.draft_text().as_deref(), Some("Look again"));
    } else {
        assert_eq!(fixture.stored_state(item), RecordedQueueItemState::Admitted);
        assert_eq!(fixture.draft_text(), None);
    }
}

#[tokio::test]
async fn an_immediate_move_opens_one_daemon_turn_without_a_persons_message() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let agent = read_session_agents(&fixture.database.reader(), &fixture.session_id)
        .expect("the session reads")
        .pop()
        .expect("the lead");
    let target = RunTarget {
        is_fresh: false,
        lead: SessionLead {
            agent_id: agent.agent_id,
            binding: agent.binding,
        },
        account: test_provider_account_id(),
    };
    let brief = brief();
    let delivery = timeout(
        WAIT,
        fixture.queue.admission.send_hand_over(
            fixture.session_id,
            target,
            Arc::clone(&brief),
            None,
        ),
    )
    .await
    .expect("the start answers")
    .expect("the daemon turn starts");
    assert!(matches!(delivery, HandOverDelivery::Started));
    let starts = lock(&calls.starts);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].origin, OutboundTextOrigin::SystemNarration);
    let RunOpeningItem::Message { content, .. } = &starts[0].opening.item else {
        panic!("the turn must carry the brief");
    };
    assert_eq!(content.as_str(), brief.text);
    assert_eq!(fixture.count_items(), 0);
}
