//! The person's move of a helper to the background while its lead waits on it.

use std::time::Duration;

use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::command::helper_background::HelperBackgroundParams;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_std::mutex_lock::lock;

use super::{DEADLOCK_BOUND, live_run};
use crate::delivery::children::ChildRunLookup;
use crate::run::helper_move::is_codex_helper_move_note;
use crate::session::inbound::{CodexNotification, CodexSessionInbound};
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

/// A helper's own conversation, which is its id.
const HELPER_THREAD: &str = "helper-thread";

// On the newer runtime a move with no wait open moves nothing; with the lead's wait open it sends
// one `turn/steer` into the lead's turn under an id of the note's own form, records the helper in
// the background once, at the note's echo, and a second move finds the wait already steered. The
// note's echo is no message of the person's, and the lead's next wait records the helper waited on
// again. Killed by the note's echo taken as a message (the queue hears of it and a steer row is
// written), by a note id of any other form, by the move recorded before Codex took the note, twice
// or not at all, by a second steer into the same wait, and by a new wait that clears nothing.
#[tokio::test]
async fn a_move_steers_the_leads_wait_once_and_a_new_wait_ends_it() {
    let mut session = TestCodexSession::start().await;
    let (control, lead_run_id) = live_run(&mut session).await;
    let spawned = json!({
        "type": "subAgentActivity", "id": "call-1", "kind": "started",
        "agentThreadId": HELPER_THREAD, "agentPath": "/root/scout",
    });
    let helper_run_id = spawn_helper(&mut session, &spawned).await;
    let params = move_params(&session, lead_run_id);

    let unwaited = session
        .task
        .drive(control.move_helper_to_background(params.clone()))
        .await;
    assert!(
        !unwaited.expect("nothing to move is no failure"),
        "no wait is open"
    );
    session.task.handle(wait_started("wait-1")).await;
    let task = &mut session.task;
    let script = &mut session.scripted.script;
    let service_side = async {
        let steer = script.next_sent().await;
        assert_eq!(steer["method"], "turn/steer");
        assert_eq!(steer["params"]["threadId"], TEST_THREAD);
        assert_eq!(steer["params"]["expectedTurnId"], "turn-1");
        let note_id = steer["params"]["clientUserMessageId"].clone();
        let sent_id = QueueItemId::new(note_id.as_str().expect("the note names its id"));
        assert!(
            sent_id.is_ok_and(is_codex_helper_move_note),
            "the note's id has its own form"
        );
        script.send(&json!({
            "jsonrpc": "2.0",
            "method": "item/completed",
            "params": {"threadId": TEST_THREAD, "turnId": "turn-1", "item": {
                "type": "userMessage", "id": "item-note", "clientId": note_id,
                "content": steer["params"]["input"],
            }},
        }));
        script.answer(&steer, &json!({"turnId": "turn-1"}));
    };
    let (moved, ()) = tokio::time::timeout(
        DEADLOCK_BOUND,
        Box::pin(async {
            tokio::join!(
                task.drive(control.move_helper_to_background(params.clone())),
                service_side
            )
        }),
    )
    .await
    .expect("the move settles");
    assert!(moved.expect("Codex took the note"), "the helper moved");
    let moved_again = session
        .task
        .drive(control.move_helper_to_background(params))
        .await;
    assert!(
        !moved_again.expect("a steered wait is no failure"),
        "the wait is already steered"
    );
    assert!(
        session
            .scripted
            .script
            .next_sent_within(Duration::from_millis(200))
            .await
            .is_none(),
        "one steer per wait"
    );
    assert!(
        lock(&session.queue.taken).is_empty(),
        "the note is no queued message"
    );
    assert!(
        session
            .engine
            .deliveries()
            .iter()
            .all(|delivery| delivery.kind != "turnSteered"),
        "the note's echo writes no message row"
    );
    assert_eq!(
        helper_rows(&session),
        [("backgrounded", lead_run_id, helper_run_id)]
    );

    session.task.handle(wait_started("wait-2")).await;

    assert_eq!(
        helper_rows(&session),
        [
            ("backgrounded", lead_run_id, helper_run_id),
            ("foregrounded", lead_run_id, helper_run_id),
        ]
    );
}

// A helper spawned by the older multi-agent tools' `spawnAgent`, whose wait no steer wakes, is
// refused as unsupported even while its lead waits. Killed by the version check dropped, which
// steers it, and by a `spawnAgent` spawn read as the newer runtime's.
#[tokio::test]
async fn a_move_of_an_older_runtimes_helper_is_refused_as_unsupported() {
    let mut session = TestCodexSession::start().await;
    let (control, lead_run_id) = live_run(&mut session).await;
    let spawned = json!({
        "type": "collabAgentToolCall", "id": "call-1", "tool": "spawnAgent",
        "status": "completed", "senderThreadId": TEST_THREAD,
        "receiverThreadIds": [HELPER_THREAD], "prompt": "check the links", "agentsStates": {},
    });
    spawn_helper(&mut session, &spawned).await;
    let params = move_params(&session, lead_run_id);
    session.task.handle(wait_started("wait-1")).await;

    let refused = session
        .task
        .drive(control.move_helper_to_background(params))
        .await;

    assert!(
        matches!(
            &refused,
            Err(DriverError::Refused(refusal))
                if refusal.code == RefusalCode::ProviderCapabilityUnsupported
        ),
        "{refused:?}"
    );
}

/// Spawns the helper [`HELPER_THREAD`] on the lead's `turn-1` by Codex's `spawned` item, its
/// conversation's read answered, and answers the child run it started beneath the lead's run.
async fn spawn_helper(session: &mut TestCodexSession, spawned: &Value) -> RunId {
    session
        .task
        .handle(item_frame("item/started", spawned))
        .await;
    let task = &mut session.task;
    let script = &mut session.scripted.script;
    let answer_read = async {
        let read = script
            .next_sent_within(Duration::from_secs(5))
            .await
            .expect("the helper's conversation is read");
        assert_eq!(read["method"], "thread/read", "{read}");
        script.answer(&read, &json!({"thread": {"id": HELPER_THREAD}}));
    };
    tokio::join!(
        task.handle(item_frame("item/completed", spawned)),
        answer_read
    );
    let ChildRunLookup::Bound { run, .. } = session.task.record.child_run_on(HELPER_THREAD) else {
        panic!("the helper's child run started");
    };
    run.run_id
}

/// The person's move of [`HELPER_THREAD`], which runs beneath `lead_run_id`.
fn move_params(session: &TestCodexSession, lead_run_id: RunId) -> HelperBackgroundParams {
    HelperBackgroundParams {
        session_id: session.task.record.session_id,
        run_id: lead_run_id,
        child_handle: ChildHandle::new("child-1".to_owned()).expect("a handle"),
        subagent_id: SubagentId::new(HELPER_THREAD.to_owned()).expect("a helper id"),
    }
}

/// The start of the lead's v2 wait `item_id` on `turn-1`, which names no helper.
fn wait_started(item_id: &str) -> CodexSessionInbound {
    let wait = json!({
        "type": "collabAgentToolCall", "id": item_id, "tool": "wait", "status": "inProgress",
        "senderThreadId": TEST_THREAD, "receiverThreadIds": [], "agentsStates": {},
    });
    item_frame("item/started", &wait)
}

/// An item frame of `method` carrying `item` on the lead's `turn-1`.
fn item_frame(method: &str, item: &Value) -> CodexSessionInbound {
    let params = json!({"threadId": TEST_THREAD, "turnId": "turn-1", "item": item});
    CodexSessionInbound::Frame(CodexNotification::without_limit(
        method.to_owned(),
        RawValue::from_string(params.to_string()).expect("the params are JSON"),
    ))
}

/// Each helper move row the engine was handed, as its kind, its run and the child run it names.
fn helper_rows(session: &TestCodexSession) -> Vec<(&'static str, RunId, RunId)> {
    session
        .engine
        .deliveries()
        .into_iter()
        .filter_map(|delivery| {
            let row = delivery.row?;
            if let LateAppendableRow::AgentSubagentBackgrounded(moved) = &row {
                return Some(("backgrounded", moved.run_id, moved.child_run_id?));
            }
            if let LateAppendableRow::AgentSubagentForegrounded(waited) = &row {
                return Some(("foregrounded", waited.run_id, waited.child_run_id?));
            }
            None
        })
        .collect()
}
