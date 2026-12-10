use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_provider::driver::run_control::HelperStopReason;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::reviewer_denial::recording::RecordingReviewerDenials;
use sidekicks_provider::run::delivery::RunSetupRefusal;
use tokio_util::sync::CancellationToken;

use super::{ChildRunLookup, CodexHelperStart};
use crate::delivery::rows::{CodexRowRun, test_row_run};
use crate::hooks::server::{
    CodexHookAnswer, CodexHookAnswerer as _, CodexHookEvent, CodexHookInput,
};
use crate::run::routes::CodexRunBinding;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::inbound::CodexSessionInbound;
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

/// A helper's own conversation, which is its id.
const HELPER_THREAD: &str = "helper-thread";

/// The turn the helper is running as its run is refused.
const HELPER_TURN: &str = "helper-turn";

/// A turn of the lead's live while its helpers are spawned.
const LEAD_TURN: &str = "lead-turn";

// A helper whose run the daemon refused stays bound to that ended run, has the turn it is running
// interrupted on its own conversation, and has its next tool call denied with the refusal's
// sentence. Killed by a refusal that stops nothing, by one that leaves the helper with no run, so
// its rows have no owner, and by a stop that drops the refusal's reason.
#[tokio::test]
async fn a_refused_helpers_running_turn_is_interrupted() {
    let mut session = TestCodexSession::start().await;
    let delivery = Arc::clone(&session.task.calls.forks.delivery);
    let refusal = RunSetupRefusal {
        cause: "the test's gate refuses the run".to_owned(),
        is_posture_rejection: true,
    };
    let refused = session.engine.refuse_next_child_run(refusal.clone());
    let mut lead = test_row_run();
    lead.session_id = session.task.record.session_id;
    session
        .task
        .record
        .note_spawn_call(TEST_THREAD, "call-1", &lead);

    delivery
        .start_child(
            &mut session.task.record,
            HELPER_THREAD,
            TEST_THREAD,
            HELPER_THREAD,
            Some("call-1"),
            CodexHelperStart {
                name: None,
                role: None,
                provider_path: None,
                ask: None,
                model_id: None,
                effort: None,
                multi_agent_version: CodexMultiAgentVersion::V2,
            },
        )
        .await;

    let list = session.scripted.script.next_sent().await;
    assert_eq!(list["method"], "thread/turns/list");
    assert_eq!(list["params"]["threadId"], HELPER_THREAD);
    session.scripted.script.send(&json!({
        "jsonrpc": "2.0",
        "id": list["id"],
        "result": {"data": [{"id": HELPER_TURN, "status": "inProgress"}]},
    }));
    let interrupt = session.scripted.script.next_sent().await;
    assert_eq!(interrupt["method"], "turn/interrupt");
    assert_eq!(
        interrupt["params"],
        json!({"threadId": HELPER_THREAD, "turnId": HELPER_TURN})
    );
    session.scripted.script.answer(&interrupt, &json!({}));
    let ChildRunLookup::Bound { run, .. } = session.task.record.child_run_on(HELPER_THREAD) else {
        panic!("the refused helper keeps its ended run");
    };
    assert_eq!(run.run_id, refused);
    let helper_call = CodexHookInput {
        event: CodexHookEvent::PreToolUse,
        thread_id: HELPER_THREAD.to_owned(),
        session_id: None,
        turn_id: None,
        tool_name: None,
        tool_use_id: None,
        tool_input: None,
        tool_response: None,
        cwd: None,
    };
    let answer = delivery
        .dependencies
        .stopped_helpers
        .answer(&helper_call, &CancellationToken::new())
        .await
        .expect("the stopped helpers never fail");
    assert_eq!(
        answer,
        Some(CodexHookAnswer::Deny {
            reason: HelperStopReason::SetupRefused { refusal }.sentence(),
        })
    );
}

/// Opens the live turn `turn_id` on [`TEST_THREAD`] under a run of its own, delivered on.
fn open_live_turn(session: &mut TestCodexSession, turn_id: &str) -> CodexRowRun {
    let mut run = test_row_run();
    run.session_id = session.task.record.session_id;
    session.task.run_routes.bind_run_delivery(
        run.run_id,
        CodexRunBinding {
            session_id: run.session_id,
            binding_id: run.binding_id.clone(),
            agent_id: run.agent_id,
            step_bound: None,
        },
    );
    session
        .task
        .record
        .add_active_turn(turn_id.to_owned(), run.run_id);
    run
}

/// A notification of `method` with `params`, as the session's queue carries it.
fn notification(method: &str, params: &Value) -> CodexSessionInbound {
    CodexSessionInbound::Frame {
        method: method.to_owned(),
        params: RawValue::from_string(params.to_string()).expect("the params are JSON"),
    }
}

/// An item frame of `method` carrying `item` on `turn_id` of [`TEST_THREAD`].
fn item_frame(method: &str, turn_id: &str, item: &Value) -> CodexSessionInbound {
    notification(
        method,
        &json!({"threadId": TEST_THREAD, "turnId": turn_id, "item": item}),
    )
}

/// Handles `frame` while answering the one `thread/read` of `helper_thread` it sends with `answer`,
/// a whole JSON-RPC answer but for its id.
async fn handle_answering_read(
    session: &mut TestCodexSession,
    frame: CodexSessionInbound,
    helper_thread: &str,
    mut answer: Value,
) {
    let script = &mut session.scripted.script;
    let answer_read = async {
        let read = script
            .next_sent_within(Duration::from_secs(1))
            .await
            .expect("the helper's conversation is read");
        assert_eq!(read["method"], "thread/read", "{read}");
        assert_eq!(read["params"]["threadId"], helper_thread, "{read}");
        answer["jsonrpc"] = json!("2.0");
        answer["id"] = read["id"].clone();
        script.send(&answer);
    };
    tokio::join!(session.task.handle(frame), answer_read);
}

/// The `thread/read` answer of a loaded helper spawned at `agent_path`, with Codex's own answer.
fn helper_thread_answer(agent_path: &Value, can_accept_direct_input: bool) -> Value {
    json!({"result": {"thread": {
        "id": HELPER_THREAD,
        "source": {"subAgent": {"thread_spawn": {
            "parent_thread_id": TEST_THREAD, "depth": 1, "agent_path": agent_path,
            "agent_nickname": null, "agent_role": null,
        }}},
        "canAcceptDirectInput": can_accept_direct_input,
    }}})
}

// A reviewer's denial on a helper's thread may be allowed once only when the read of its
// conversation says Codex takes direct input to it, and the lead's is never read. Kills: the block
// handed over unread, every helper's block made not overridable, a failed read answering `true`,
// and the lead's block read (its read waits out the bound and answers `false`) or narrowed.
#[rstest]
#[case::a_v2_helper(
    HELPER_THREAD,
    HELPER_TURN,
    Some(helper_thread_answer(&json!("/root/scout"), false)),
    false
)]
#[case::a_v1_helper(
    HELPER_THREAD,
    HELPER_TURN,
    Some(helper_thread_answer(&Value::Null, true)),
    true
)]
#[case::a_helper_whose_read_fails(
    HELPER_THREAD,
    HELPER_TURN,
    Some(json!({"error": {"code": -32600, "message": "the thread is not loaded"}})),
    false
)]
#[case::the_lead(TEST_THREAD, LEAD_TURN, None, true)]
#[tokio::test]
async fn a_block_inside_a_v2_helper_may_not_be_allowed_once(
    #[case] thread_id: &str,
    #[case] turn_id: &str,
    #[case] read_answer: Option<Value>,
    #[case] is_overridable: bool,
) {
    let mut session = TestCodexSession::start().await;
    open_live_turn(&mut session, LEAD_TURN);
    let spawned = json!({
        "type": "subAgentActivity", "id": "call-1", "kind": "started",
        "agentThreadId": HELPER_THREAD, "agentPath": "/root/scout",
    });
    session
        .task
        .handle(item_frame("item/started", LEAD_TURN, &spawned))
        .await;
    handle_answering_read(
        &mut session,
        item_frame("item/completed", LEAD_TURN, &spawned),
        HELPER_THREAD,
        json!({"result": {"thread": {"id": HELPER_THREAD}}}),
    )
    .await;
    let denials = Arc::new(RecordingReviewerDenials::new(|_released| {}));
    session
        .task
        .calls
        .forks
        .delivery
        .dependencies
        .reviewer_denials
        .register(Arc::clone(&denials) as Arc<dyn ReviewerDenialPort>)
        .expect("the port registers once");
    let review = notification(
        "item/autoApprovalReview/completed",
        &json!({
            "threadId": thread_id, "turnId": turn_id, "startedAtMs": 10, "completedAtMs": 20,
            "reviewId": "review-1", "targetItemId": "item-1", "decisionSource": "agent",
            "review": {"status": "denied", "rationale": "deletes the build"},
            "action": {"type": "command", "source": "unifiedExec", "command": "rm -rf build",
                "cwd": "/work"},
        }),
    );

    match read_answer {
        Some(answer) => handle_answering_read(&mut session, review, thread_id, answer).await,
        None => session.task.handle(review).await,
    }

    assert_eq!(denials.overridable(), [is_overridable]);
}
