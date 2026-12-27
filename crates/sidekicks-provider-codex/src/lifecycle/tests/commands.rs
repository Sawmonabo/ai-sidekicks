//! A Codex command's row as a live session's task keeps it, the call its ending names, the
//! person's stop of a command the relay does not hold, and when its agent stops waiting on it.

use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::command::running_set::unbound_running_command_sets;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::running_command_publisher::{CommandStopCause, StopCommandParams};

use super::{LiveCodexSession, TEST_TURN};
use crate::session::test_fixture::TEST_THREAD;
use crate::session::test_fixture::messages::turn_completed;

const CALL: &str = "call-1";

// A command's row survives its turn's end and its service's exit, a stop of it reaches Codex's
// own terminate for its process although the relay holds no record of it, and only its item's end
// ends the row. Killed by closing the row at its turn's end or at the service's exit
// (`provider_exited`), and by answering a stop the relay cannot place without sending Codex's
// terminate.
#[tokio::test]
async fn a_commands_row_outlives_its_turn_and_service_and_its_stop_reaches_codex() {
    let mut session = LiveCodexSession::start(&[]).await;
    let sets = unbound_running_command_sets();
    assert!(
        session
            .driver
            .ports
            .command_output
            .register(Arc::clone(&sets) as _)
            .is_ok()
    );
    let session_id = session.session_id;
    let item = json!({ "type": "commandExecution", "id": CALL, "command": "sleep 60",
        "processId": "7" });

    session
        .scripted
        .script
        .send(&command_frame("item/started", &item));
    poll_until(
        || sets.has_running_commands(session_id),
        |is_running| *is_running,
    )
    .await;
    session
        .scripted
        .script
        .send(&turn_completed(TEST_THREAD, TEST_TURN, "completed"));
    let parts = Arc::clone(session.driver.parts().expect("the driver composes"));
    parts
        .recovery
        .end_turns_on_exit(&session.scripted.service, None)
        .await;
    assert!(
        sets.has_running_commands(session_id),
        "the row outlives both"
    );

    let params = StopCommandParams {
        command: sets
            .command_start(
                session_id,
                &CommandId::new(CALL.to_owned()).expect("a call id"),
                |start| start.process_id.as_deref() == Some("7"),
            )
            .expect("the original command"),
        cause: CommandStopCause::Person,
    };
    let (driver, scripted) = (&session.driver, &mut session.scripted);
    for terminated in [false, true] {
        let answering = async {
            let list = scripted
                .next_request("thread/backgroundTerminals/list")
                .await;
            scripted
                .script
                .answer(&list, &json!({"data":[{"itemId": CALL,"processId":"7"}]}));
            let request = tokio::time::timeout(
                Duration::from_secs(10),
                scripted.next_request("thread/backgroundTerminals/terminate"),
            )
            .await
            .expect("the stop sends Codex's terminate");
            assert_eq!(
                request["params"],
                json!({ "threadId": TEST_THREAD, "processId": "7" })
            );
            scripted
                .script
                .answer(&request, &json!({ "terminated": terminated }));
        };
        let (stopped, ()) = tokio::join!(driver.stop_command(params.clone()), answering);
        match stopped {
            Ok(_parties) => assert!(terminated),
            Err(DriverError::Refused(refusal)) => {
                assert!(!terminated);
                assert_eq!(refusal.code, RefusalCode::AgentCommandNotStopped);
            }
            Err(other) => panic!("the stop failed otherwise: {other:?}"),
        }
    }
    assert!(
        sets.has_running_commands(session_id),
        "a stop leaves the row"
    );

    session.scripted.script.send(&command_frame(
        "item/completed",
        &json!({ "type": "commandExecution", "id": CALL, "command": "sleep 60",
            "processId": "7", "exitCode": 143 }),
    ));
    poll_until(
        || sets.has_running_commands(session_id),
        |is_running| !is_running,
    )
    .await;
}

// A command's row reads its agent waiting on it from its start until the agent's first check of
// its output, the `terminalInteraction` a write of input also is, or else until the turn that
// started it ends. Killed by starting a Codex command in the background, by leaving the check
// unrouted, and by leaving a command the agent never checked waited on past its turn's end.
#[rstest]
#[case::checked_once(true)]
#[case::never_checked(false)]
#[tokio::test]
async fn a_commands_waiting_ends_at_its_first_check_or_its_turns_end(#[case] is_checked: bool) {
    let session = LiveCodexSession::start(&[]).await;
    let sets = unbound_running_command_sets();
    assert!(
        session
            .driver
            .ports
            .command_output
            .register(Arc::clone(&sets) as _)
            .is_ok()
    );
    let session_id = session.session_id;
    let command_id = CommandId::new(CALL.to_owned()).expect("a call id");
    let is_waited_on = || sets.is_test_command_waited_on(session_id, &command_id);
    let item = json!({ "type": "commandExecution", "id": CALL, "command": "pnpm dev",
        "processId": "7" });

    session
        .scripted
        .script
        .send(&command_frame("item/started", &item));
    poll_until(&is_waited_on, Option::is_some).await;
    assert_eq!(
        is_waited_on(),
        Some(true),
        "a started command holds its agent"
    );
    let moving_frame = if is_checked {
        json!({
            "jsonrpc": "2.0",
            "method": "item/commandExecution/terminalInteraction",
            "params": { "threadId": TEST_THREAD, "turnId": TEST_TURN, "itemId": CALL,
                "processId": "7", "stdin": "q\n" },
        })
    } else {
        turn_completed(TEST_THREAD, TEST_TURN, "completed")
    };
    session.scripted.script.send(&moving_frame);
    poll_until(&is_waited_on, |waited| *waited == Some(false)).await;
}

fn command_frame(method: &str, item: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": { "threadId": TEST_THREAD, "turnId": TEST_TURN, "item": item },
    })
}
