//! What a Claude Code session hands the chat versions' intake: each `Write`, `Edit` and
//! `NotebookEdit` call, the lead's or a helper's, opened on its path and settled by its result, and
//! every call still open settled unread at the turn's end, the interrupt's answer and the
//! process's end, each settle recorded off the session's task.

use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_provider::port::file_tool_write::settle_queue::ClaimHold;
use sidekicks_provider::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOpened, FileToolWriteOutcome, FileToolWritePort,
    FileToolWriteSettled,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Semaphore;

use crate::delivery::file_tool_writes::SETTLE_QUEUE_CLAIM_BYTES_BUDGET;
use crate::session::scripted::held_calls::init;
use crate::session::scripted::{SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle};

// With the intake held, a claim that would take the queue's held text past its budget is handed on
// unread, holding no text, while a smaller one after it still fits, so the held bytes never pass
// the budget and no frame waits; once the intake resumes, every call is recorded in order and none
// is left open or held. Killed by no budget or a count cap (`w2` claimed), by a refusal that drops
// the settle (`w2` never recorded), by bytes never given back (held reads above zero at the end)
// and by refusing every claim once one did not fit (`w3` unread).
#[tokio::test(start_paused = true)]
async fn settles_past_the_queues_byte_budget_are_handed_unread_while_the_intake_is_held() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let kept = register_intake(
        &session,
        KeptFileToolWrites {
            settle_gate: Some(Semaphore::new(0)),
            ..KeptFileToolWrites::default()
        },
    );
    let large = "x".repeat(SETTLE_QUEUE_CLAIM_BYTES_BUDGET / 2 + 1);
    let write = |call_id: &str, path: &str| {
        call(
            call_id,
            "Write",
            &json!({"file_path": path, "content": "-"}),
            None,
        )
    };
    let written = |call_id: &str, path: &str, content: &str| {
        answer(
            &[call_id],
            false,
            Some(
                json!({"type": "create", "filePath": path, "content": content,
                        "structuredPatch": [], "originalFile": null}),
            ),
            None,
        )
    };

    session.frame(&init());
    session.frame(&write("w1", "/chat/a.md"));
    session.frame(&written("w1", "/chat/a.md", &large));
    session.frame(&write("w2", "/chat/b.md"));
    session.frame(&written("w2", "/chat/b.md", &large));
    session.frame(&write("w3", "/chat/c.md"));
    session.frame(&written("w3", "/chat/c.md", "one\n"));
    let files = &session.stream.file_tool_writes;
    wait_until(|| files.held_claim_bytes() == large.len() + 4).await;
    assert!(
        files.held_claim_bytes() <= SETTLE_QUEUE_CLAIM_BYTES_BUDGET,
        "the held text stays within the budget"
    );
    assert!(
        lock(&kept.settled).is_empty(),
        "the intake still records the first settle"
    );

    kept.settle_gate
        .as_ref()
        .expect("the intake is gated")
        .add_permits(3);
    wait_until(|| lock(&kept.settled).len() == 3).await;

    let settled = lock(&kept.settled).clone();
    let call_ids: Vec<&str> = settled
        .iter()
        .map(|(call_id, _)| call_id.as_str())
        .collect();
    assert_eq!(call_ids, ["w1", "w2", "w3"]);
    assert!(
        settled[0].1 == claimed(&large),
        "the first claim fits the budget"
    );
    assert_eq!(settled[1].1, FileToolWriteOutcome::Unread);
    assert_eq!(settled[2].1, claimed("one\n"));
    wait_until(|| files.open_count() == 0).await;
    assert_eq!(files.held_claim_bytes(), 0);
}

// What reached the intake, in order: each call opened on its path, then each settled.
#[derive(Default)]
struct KeptFileToolWrites {
    opened: Mutex<Vec<(String, PathBuf)>>,
    settled: Mutex<Vec<(String, FileToolWriteOutcome)>>,
    // Where set, each settle waits for one of its permits, as an intake still recording would.
    settle_gate: Option<Semaphore>,
}

impl FileToolWritePort for KeptFileToolWrites {
    fn open_file_tool_write(
        &self,
        opened: FileToolWriteOpened,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.opened).push((opened.call_id, opened.path));
        async { Ok(()) }.boxed()
    }

    fn settle_file_tool_write(
        &self,
        settled: FileToolWriteSettled,
        hold: Option<ClaimHold>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            if let Some(gate) = &self.settle_gate {
                gate.acquire()
                    .await
                    .expect("the gate is never closed")
                    .forget();
            }
            lock(&self.settled).push((settled.call_id, settled.outcome));
            drop(hold);
            Ok(())
        }
        .boxed()
    }
}

// `kept` registered on `session`'s driver, as the daemon's start registers the chat versions.
fn register_intake(session: &ScriptedSession, kept: KeptFileToolWrites) -> Arc<KeptFileToolWrites> {
    let kept = Arc::new(kept);
    session
        .driver
        .sources
        .ports
        .file_tool_writes
        .register(Arc::clone(&kept) as Arc<dyn FileToolWritePort>)
        .expect("the intake registers once");
    kept
}

// Waits until `is_reached` holds of what reached the intake.
async fn wait_until(is_reached: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !is_reached() {
            settle().await;
        }
    })
    .await
    .expect("the intake is reached");
}

// An assistant frame calling `tool_name` under `call_id` with `input`, the helper `agent_id`'s or,
// with none, the lead's.
fn call(call_id: &str, tool_name: &str, input: &Value, agent_id: Option<&str>) -> Value {
    let mut frame = json!({
        "type": "assistant",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "message": {
            "id": format!("message-{call_id}"),
            "role": "assistant",
            "content": [{"type": "tool_use", "id": call_id, "name": tool_name, "input": input}],
        },
    });
    if let Some(agent_id) = agent_id {
        frame["agent_id"] = json!(agent_id);
    }
    frame
}

// A user frame answering each of `call_ids`, an error where `is_error`, with Claude Code's
// structured result `tool_use_result` beside it where given.
fn answer(
    call_ids: &[&str],
    is_error: bool,
    tool_use_result: Option<Value>,
    agent_id: Option<&str>,
) -> Value {
    let content: Vec<Value> = call_ids
        .iter()
        .map(|call_id| {
            json!({"type": "tool_result", "tool_use_id": call_id, "content": "done",
                   "is_error": is_error})
        })
        .collect();
    let mut frame = json!({
        "type": "user",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "message": {"role": "user", "content": content},
    });
    if let Some(tool_use_result) = tool_use_result {
        frame["tool_use_result"] = tool_use_result;
    }
    if let Some(agent_id) = agent_id {
        frame["agent_id"] = json!(agent_id);
    }
    frame
}

fn claimed(text: &str) -> FileToolWriteOutcome {
    FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(text.to_owned()))
}
