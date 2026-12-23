//! A message the daemon hands a live Codex session through the driver: held while a turn runs,
//! steered in at its run's next tool boundary or opening the next turn once the session is idle,
//! and what becomes of each read from the session message readings.

use std::time::Duration;

use serde_json::json;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::run_control::PauseRunParams;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageSent,
    SessionMessageTarget,
};
use sidekicks_provider::driver::test_registry::{new_message_id, new_session_id};
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReading;
use sidekicks_std::mutex_lock::lock;

use super::{LiveCodexSession, TEST_TURN, answer_stopping_request};
use crate::session::test_fixture::TEST_THREAD;
use crate::session::test_fixture::messages::turn_completed;

/// How long a step of the exchange may take before the test fails.
const PATIENCE: Duration = Duration::from_secs(10);

// Real time under a timeout, as above. A message steered into a busy turn that a pause then stops
// before Codex echoes it goes back by id on the readings port, as the daemon's own message. Killed
// by dropping the dropped steers' give-back at the turn's end, and by telling it to the run queue,
// which holds no such message.
#[tokio::test]
async fn a_steered_message_a_pause_stops_unechoed_is_given_back() {
    let mut session = LiveCodexSession::start(&[]).await;
    let message_id = new_message_id();
    let sent = tokio::time::timeout(
        PATIENCE,
        ProviderDriver::deliver_session_message(&session.driver, delivery(&session, message_id)),
    )
    .await
    .expect("the delivery settles")
    .expect("the delivery is taken");
    assert_eq!(sent, SessionMessageSent::Sent);
    let script = &mut session.scripted.script;
    script.send(&json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": TEST_TURN,
            "item": {"type": "commandExecution", "id": "call-1", "command": "true",
                "exitCode": 0},
        },
    }));
    loop {
        let sent = tokio::time::timeout(PATIENCE, script.next_sent())
            .await
            .expect("the held message is steered");
        if sent["method"] == "turn/steer" {
            script.answer(&sent, &json!({"turnId": TEST_TURN}));
            break;
        }
        answer_stopping_request(script, &sent);
    }

    let parts = session
        .driver
        .parts()
        .expect("the driver's session parts are composed");
    parts
        .run_control
        .pause_run(PauseRunParams {
            session_id: session.session_id,
            run_id: session.run_id,
        })
        .await
        .expect("the pause is marked on the live turn");
    let script = &mut session.scripted.script;
    script.send(&json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": TEST_TURN,
            "item": {"type": "reasoning", "id": "item-1", "summary": [], "content": []},
        },
    }));
    let interrupt = loop {
        let sent = tokio::time::timeout(PATIENCE, script.next_sent())
            .await
            .expect("the step's end interrupts the turn");
        if sent["method"] == "turn/interrupt" {
            break sent;
        }
        answer_stopping_request(script, &sent);
    };
    script.send(&turn_completed(TEST_THREAD, TEST_TURN, "interrupted"));
    script.send(&json!({"jsonrpc": "2.0", "id": interrupt["id"], "result": {}}));
    let readings = wait_for_readings(&session, 1).await;

    assert_eq!(
        readings,
        [SessionMessageReading::GivenBack {
            message_id: message_id.to_string(),
        }]
    );
    assert_eq!(*lock(&session.queue.given_back), Vec::<String>::new());
}

// A message from another session to the live one, under `message_id`.
fn delivery(session: &LiveCodexSession, message_id: QueueItemId) -> SessionMessageDelivery {
    SessionMessageDelivery {
        target: SessionMessageTarget::Hosted(session.session_id),
        message_id,
        sender: SessionMessageSender::Session(new_session_id()),
        sender_name: "planner".to_owned(),
        attachments: Vec::new(),
        kind: SessionMessageKind::Message {
            body: "Use the new Money type.".to_owned(),
            sender_level: PermissionLevel::Ask,
            hop_chain: Vec::new(),
        },
    }
}

// The session message readings once there are at least `count`.
async fn wait_for_readings(session: &LiveCodexSession, count: usize) -> Vec<SessionMessageReading> {
    loop {
        let readings = lock(&session.queue.readings).clone();
        if readings.len() >= count {
            return readings;
        }
        tokio::time::timeout(PATIENCE, session.queue.changed.notified())
            .await
            .expect("the readings come in time");
    }
}
