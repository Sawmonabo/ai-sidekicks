//! A session's start held until its command window's before-capture: sent on once the window
//! opened or its open failed, refused and never sent on when a terminate, its connection's drop or
//! the undo's stop comes first, and its window closed at its process's end, the executor's
//! included.

use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::port::command_capture::{
    CaptureCall, CommandWindowEnd, next_call, no_call, register_held_capture,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::{
    CALL, FakeExecutor, LINE_WAIT, THREAD, assert_executor_quiet, command_id, exited,
    initialized_executor, next_forwarded, next_line, relay_for,
};
use crate::exec_relay::CodexExecRelay;
use crate::exec_relay::executor::{CodexExecutor, RelayConnectionId};
use crate::exec_relay::session_environments::{SessionEnvironment, SessionEnvironmentKind};

// What comes during a held start.
enum HeldStop {
    Terminate,
    DroppedConnection,
    UndoStop,
}

// A relay over a fake executor whose capture's opens settle as `opens` sets them, with one
// connection of its session's conversation attached.
struct HeldRelay {
    relay: Arc<CodexExecRelay>,
    executor: Arc<CodexExecutor>,
    fake: FakeExecutor,
    connection: RelayConnectionId,
    received: mpsc::Receiver<String>,
    opens: watch::Sender<Option<bool>>,
    called: mpsc::UnboundedReceiver<CaptureCall>,
    session_id: SessionId,
    _folder: tempfile::TempDir,
}

impl HeldRelay {
    async fn new() -> Self {
        let folder = tempfile::tempdir().expect("a test folder");
        let session_id = new_session_id();
        let relay = relay_for(session_id, folder.path());
        let (opens, opens_read) = watch::channel(None);
        let (called, _starts) =
            register_held_capture(&relay.dependencies.command_capture, opens_read);
        let (executor, fake) = initialized_executor().await;
        relay.take_executor(Arc::clone(&executor));
        let conversation = SessionEnvironment {
            session_id,
            kind: SessionEnvironmentKind::Conversation,
        };
        let (client, received) = mpsc::channel(16);
        let (executor, connection) = relay
            .attach_client(
                client,
                CancellationToken::new(),
                conversation.environment_id().into(),
                Some(conversation),
            )
            .expect("an executor runs");
        Self {
            relay,
            executor,
            fake,
            connection,
            received,
            opens,
            called,
            session_id,
            _folder: folder,
        }
    }

    // Hands `message` to the relay as the connection's.
    async fn send(&self, message: &Value) {
        self.relay
            .take_client_message(&self.executor, self.connection, message.to_string())
            .await;
    }

    // Answers `sent`, the start the executor read, as started, reads the connection's answer and
    // returns the relay id the process runs under.
    async fn answer_start(&mut self, sent: &Value) -> String {
        let relay_process = sent["params"]["processId"].clone();
        self.fake
            .write(&json!({ "id": sent["id"], "result": { "processId": relay_process } }))
            .await;
        assert_eq!(next_line(&mut self.received).await["id"], 1);
        relay_process
            .as_str()
            .expect("a relay process id is text")
            .to_owned()
    }
}

// The start of a shell line from the session's conversation, under the connection's id `held`.
fn held_start() -> Value {
    json!({ "id": 1, "method": "process/start", "params": {
        "processId": "held",
        "argv": ["/bin/sh", "-c", "touch changed"],
        "cwd": "file:///tmp",
        "env": {},
        "tty": false,
        "arg0": null,
        "metadata": { "threadId": THREAD, "toolCallId": CALL },
    }})
}

// A session's start reaches the executor only once its window's before-capture is written, and its
// exit passes at once and closes the window with its exit code. Killed by sending the start on
// before the open settles, and by leaving the window open at the exit.
#[tokio::test]
async fn a_sessions_start_reaches_the_executor_only_after_its_before_capture() {
    let mut held = HeldRelay::new().await;
    held.send(&held_start()).await;
    assert_eq!(next_call(&mut held.called).await, CaptureCall::Open(1));
    assert_executor_quiet(&mut held.fake).await;

    held.opens.send_replace(Some(true));
    let sent = next_forwarded(&mut held.fake).await;
    assert_eq!(sent["method"], "process/start");
    assert_eq!(
        next_call(&mut held.called).await,
        CaptureCall::Began(1, true)
    );
    let relay_process = held.answer_start(&sent).await;
    held.fake.write(&exited(&relay_process)).await;

    assert_eq!(
        next_line(&mut held.received).await["method"],
        "process/exited"
    );
    assert_eq!(
        next_call(&mut held.called).await,
        CaptureCall::Close(
            1,
            CommandWindowEnd::Exited {
                exit_code: Some(3),
                signal: None,
            }
        )
    );
}

// A capture that fails lets the start go on with no window: the capture itself named the command
// run uncovered, so nothing is told it began or closed. Killed by holding the start on a failed
// open.
#[tokio::test]
async fn a_failed_capture_lets_the_command_run_uncovered() {
    let mut held = HeldRelay::new().await;
    held.send(&held_start()).await;
    assert_eq!(next_call(&mut held.called).await, CaptureCall::Open(1));

    held.opens.send_replace(Some(false));
    let sent = next_forwarded(&mut held.fake).await;
    assert_eq!(sent["method"], "process/start");
    let relay_process = held.answer_start(&sent).await;
    held.fake.write(&exited(&relay_process)).await;

    assert_eq!(
        next_line(&mut held.received).await["method"],
        "process/exited"
    );
    no_call(&mut held.called, "a command with no window is told nothing").await;
}

// A terminate, the connection's drop or the undo's stop during a held start answers it with an
// error, a dropped connection's reaching no one, and it is never sent on; its window closes empty
// once it opened. Killed by sending the start on after the stop, and by leaving its window open.
#[rstest]
#[case::terminate(HeldStop::Terminate)]
#[case::dropped_connection(HeldStop::DroppedConnection)]
#[case::undo_stop(HeldStop::UndoStop)]
#[tokio::test]
async fn a_stop_during_a_held_start_refuses_it_and_never_sends_it(#[case] stop: HeldStop) {
    let mut held = HeldRelay::new().await;
    held.send(&held_start()).await;
    assert_eq!(next_call(&mut held.called).await, CaptureCall::Open(1));

    match stop {
        HeldStop::Terminate => {
            let terminate = json!({ "id": 2, "method": "process/terminate", "params": {
                "processId": "held",
            }});
            held.send(&terminate).await;
            let refused = next_line(&mut held.received).await;
            assert_eq!(refused["id"], 1);
            assert!(refused["error"].is_object(), "{refused}");
            let sent = next_forwarded(&mut held.fake).await;
            assert_eq!(sent["method"], "process/terminate");
            held.fake
                .write(&json!({ "id": sent["id"], "result": { "running": false } }))
                .await;
            assert_eq!(next_line(&mut held.received).await["id"], 2);
        }
        HeldStop::DroppedConnection => {
            held.relay.let_go(&held.executor, held.connection).await;
            let answered = tokio::time::timeout(LINE_WAIT, held.received.recv())
                .await
                .expect("the dropped connection's queue closes");
            assert_eq!(answered, None, "a dropped connection is answered nothing");
        }
        HeldStop::UndoStop => {
            let command = held
                .relay
                .relayed_command(held.session_id, &command_id())
                .expect("the held start's command is kept");
            assert!(
                held.relay
                    .stop_held_start(&command.executor_process_id)
                    .is_some()
            );
            let refused = next_line(&mut held.received).await;
            assert_eq!(refused["id"], 1);
            assert!(refused["error"].is_object(), "{refused}");
        }
    }

    held.opens.send_replace(Some(true));
    assert_eq!(
        next_call(&mut held.called).await,
        CaptureCall::Close(1, CommandWindowEnd::Unrun)
    );
    assert_executor_quiet(&mut held.fake).await;
}

// An executor that ends while a held start's command runs still closes its window, once, which
// takes the after-capture. Killed by leaving the window open when the exit watch closes.
#[tokio::test]
async fn an_executor_ending_mid_command_closes_the_window() {
    let mut held = HeldRelay::new().await;
    held.send(&held_start()).await;
    assert_eq!(next_call(&mut held.called).await, CaptureCall::Open(1));
    held.opens.send_replace(Some(true));
    let sent = next_forwarded(&mut held.fake).await;
    assert_eq!(
        next_call(&mut held.called).await,
        CaptureCall::Began(1, true)
    );
    held.answer_start(&sent).await;

    drop(held.fake);

    assert_eq!(
        next_call(&mut held.called).await,
        CaptureCall::Close(1, CommandWindowEnd::Untold)
    );
    no_call(&mut held.called, "the window closes once").await;
}
