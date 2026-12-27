//! Run control against the scripted service, on real time under a bound: the session's binding
//! store sits on a real database, whose writer does not run under paused time.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::test_registry::new_message_id;
use sidekicks_std::mutex_lock::lock;

use super::CodexRunControl;
use crate::intervention::CodexSteerRunRequest;
use crate::run::routes::CodexRunBinding;
use crate::session::test_fixture::messages::turn_completed;
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

mod helper_move;
mod owed_continuation;

/// How long a test waits before it counts a hold on the session's task as a deadlock.
const DEADLOCK_BOUND: Duration = Duration::from_secs(10);

// Kills: `canceled` left empty; `canceled` read at the interrupt's answer rather than after the
// turn's end, which names the echo that came between the interrupt's send and its answer; a steer
// registered on its reply rather than before its send, which leaves the echo that came first
// untaken; and the interrupt marking nothing before it goes, which writes the steer that came
// after it into the turn being stopped.
#[tokio::test]
async fn an_interrupt_cancels_only_the_steers_codex_dropped_unechoed() {
    let mut session = TestCodexSession::start().await;
    let (control, run_id) = live_run(&mut session).await;
    let [echoed_first, dropped, echoed_after_interrupt, late] = [
        new_message_id(),
        new_message_id(),
        new_message_id(),
        new_message_id(),
    ];
    let task = &mut session.task;
    let script = &mut session.scripted.script;
    let (interrupt_sent, interrupt_seen) = tokio::sync::oneshot::channel::<()>();
    let (late_refused, late_seen) = tokio::sync::oneshot::channel::<()>();
    let control_side = async {
        let steered = tokio::join!(
            control.steer_run(steer(run_id, echoed_first)),
            control.steer_run(steer(run_id, dropped)),
            control.steer_run(steer(run_id, echoed_after_interrupt)),
        );
        let interrupt = control.interrupt_run(run_id);
        let late_steer = async {
            interrupt_seen.await.expect("the service saw the interrupt");
            let refused = control.steer_run(steer(run_id, late)).await;
            late_refused
                .send(())
                .expect("the service waits for the late steer");
            refused
        };
        let (canceled, late_steer) = tokio::join!(interrupt, late_steer);
        (steered, canceled, late_steer)
    };
    let service_side = async {
        for (message_id, is_echoed_first) in [
            (echoed_first, true),
            (dropped, false),
            (echoed_after_interrupt, false),
        ] {
            let steered = script.next_sent().await;
            assert_eq!(steered["method"], "turn/steer");
            assert_eq!(
                steered["params"]["clientUserMessageId"],
                message_id.to_string()
            );
            if is_echoed_first {
                script.send(&echo(message_id));
            }
            script.answer(&steered, &json!({"turnId": "turn-1"}));
        }
        let interrupt = script.next_sent().await;
        assert_eq!(interrupt["method"], "turn/interrupt");
        interrupt_sent.send(()).expect("the late steer waits");
        late_seen.await.expect("the late steer was answered");
        script.send(&echo(echoed_after_interrupt));
        script.answer(&interrupt, &json!({}));
        let listed = script.next_sent().await;
        assert_eq!(
            listed["method"], "thread/backgroundTerminals/list",
            "nothing but the commands' list follows the interrupt"
        );
        script.answer(&listed, &json!({"data": []}));
        script.send(&turn_completed(TEST_THREAD, "turn-1", "interrupted"));
    };
    let ((steered, canceled, late_steer), ()) = tokio::time::timeout(
        DEADLOCK_BOUND,
        Box::pin(async { tokio::join!(task.drive(control_side), service_side) }),
    )
    .await
    .expect("the steers and the interrupt settle");
    for acknowledged in [steered.0, steered.1, steered.2] {
        acknowledged.expect("Codex took each steer's request");
    }
    assert!(
        matches!(late_steer, Err(DriverError::SteerTurnEnded(_))),
        "a steer after the interrupt waits for the next turn: {late_steer:?}"
    );
    assert_eq!(
        canceled.expect("the interrupt applies"),
        vec![dropped],
        "only the steer Codex dropped unechoed is canceled"
    );
    assert_eq!(
        *lock(&session.queue.taken),
        vec![echoed_first.to_string(), echoed_after_interrupt.to_string()],
        "each echoed steer is taken once"
    );
}

/// The test session's run control, with the run `run_id` live on turn `turn-1`.
async fn live_run(session: &mut TestCodexSession) -> (Arc<CodexRunControl>, RunId) {
    let binding_id = session.record_binding().await;
    let run_id = session.admit_run().await;
    let session_id = session.task.record.session_id;
    let run_routes = Arc::clone(&session.task.run_routes);
    run_routes.bind_run_delivery(
        run_id,
        CodexRunBinding {
            session_id,
            binding_id,
            agent_id: session.daemon_turn_bindings.agent_id,
            step_bound: None,
        },
    );
    session
        .task
        .record
        .add_active_turn("turn-1".to_owned(), run_id);
    run_routes.bind_run(run_id, session_id);
    (Arc::clone(&session.task.run_control), run_id)
}

fn steer(run_id: RunId, message_id: QueueItemId) -> CodexSteerRunRequest {
    CodexSteerRunRequest {
        origin: sidekicks_provider::outbound_text::OutboundTextOrigin::HumanText,
        run_id,
        requires_build: false,
        content: MessageText::new("also check the tests".to_owned()).expect("the words"),
        skills: Vec::new(),
        attachments: Vec::new(),
        expected_turn_id: None,
        client_idempotency_key: message_id,
    }
}

/// The `userMessage` echo of the steer `message_id` on `turn-1`, as Codex writes it.
fn echo(message_id: QueueItemId) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": "turn-1",
            "item": {
                "type": "userMessage",
                "id": format!("item-{message_id}"),
                "clientId": message_id.to_string(),
                "content": [],
            },
        },
    })
}
