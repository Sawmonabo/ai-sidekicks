use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::run_control::HelperStopReason;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::reviewer_denial::recording::RecordingReviewerDenials;
use sidekicks_provider::run::delivery::{LateAppendableRow, RunSetupRefusal};
use sidekicks_provider::run::state_entry::RunStateEntry;
use tokio_util::sync::CancellationToken;

use super::{ChildRunLookup, CodexHelperStart};
use crate::DESCRIPTOR;
use crate::delivery::rows::{CodexRowRun, test_row_run};
use crate::hooks::collaboration::CollaborationTools;
use crate::hooks::server::{
    CodexHookAnswer, CodexHookAnswerer as _, CodexHookEvent, CodexHookInput, CodexHookOwner,
};
use crate::run::routes::CodexRunBinding;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::inbound::{CodexNotification, CodexSessionInbound};
use crate::session::test_fixture::messages::turn_completed;
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

/// A helper's own conversation, which is its id.
const HELPER_THREAD: &str = "helper-thread";

/// The turn the helper is running as its run is refused.
const HELPER_TURN: &str = "helper-turn";

/// A turn of the lead's live while its helpers are spawned.
const LEAD_TURN: &str = "lead-turn";

/// A second helper's own conversation, which messages the first.
const SENDER_THREAD: &str = "sender-thread";

/// The sender's turn its message rides.
const SENDER_TURN: &str = "sender-turn";

/// The helper's turn its message starts.
const NEXT_HELPER_TURN: &str = "helper-turn-2";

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
    let answer = delivery
        .dependencies
        .stopped_helpers
        .answer(
            &pre_tool_call(session.task.record.session_id, HELPER_THREAD),
            &CancellationToken::new(),
        )
        .await
        .expect("the stopped helpers never fail");
    assert_eq!(
        answer,
        Some(CodexHookAnswer::Deny {
            reason: HelperStopReason::SetupRefused { refusal }.sentence(),
        })
    );
}

// A Codex helper whose turn completed keeps its registration and usage base, and when another
// helper messages it its next turn opens a new own run beneath the sender's run, with a
// `subagent.started` row naming that run on the helper's node, its usage counted on from the kept
// base. Kills: the identity dropped at `turn/completed`; the run hung under the lead when another
// helper sent the message; the base dropped, so the new run meters the whole total.
#[tokio::test]
async fn a_messaged_helper_opens_a_new_own_run_beneath_its_sender() {
    let mut session = TestCodexSession::start().await;
    let (lead_run, sender_run) = spawn_helper_beside_sender(&mut session).await;
    assert_eq!(
        helper_usage_deltas(&mut session, HELPER_TURN, 100, 100).await,
        [Some(100)]
    );
    end_helper_turn(&mut session, "completed").await;

    assert!(matches!(
        session.task.record.child_run_on(HELPER_THREAD),
        ChildRunLookup::Unstarted
    ));
    assert!(session.task.routing.is_helper_thread(HELPER_THREAD));
    assert!(session.task.routing.is_metered_thread(HELPER_THREAD));

    session
        .task
        .handle(helper_message(SENDER_THREAD, SENDER_TURN, "call-3"))
        .await;
    session
        .task
        .handle(turn_started_on(HELPER_THREAD, NEXT_HELPER_TURN))
        .await;

    let next_run = bound_run(&session, HELPER_THREAD);
    assert_eq!(
        child_run_parents(&session, HELPER_THREAD),
        [lead_run, sender_run]
    );
    assert!(session.engine.deliveries().iter().any(|delivery| {
        matches!(
            &delivery.row,
            Some(LateAppendableRow::AgentSubagentStarted(started))
                if started.child_run_id == Some(next_run)
                    && started.run_id == sender_run
                    && started.provider == DESCRIPTOR.provider_id()
                    && started.subagent_id.as_str() == HELPER_THREAD
        )
    }));
    assert_eq!(
        helper_usage_deltas(&mut session, NEXT_HELPER_TURN, 160, 60).await,
        [Some(60)]
    );
}

// A resting helper's turn that starts before the message carrying it is read opens its new own
// run beneath the lead's, moved once beneath the sender's run when the message lands, and a later
// message moves nothing. Kill: no correction.
#[tokio::test]
async fn a_helpers_turn_before_its_message_is_moved_beneath_the_sender_once() {
    let mut session = TestCodexSession::start().await;
    let (lead_run, sender_run) = spawn_helper_beside_sender(&mut session).await;
    end_helper_turn(&mut session, "completed").await;

    session
        .task
        .handle(turn_started_on(HELPER_THREAD, NEXT_HELPER_TURN))
        .await;
    for call_id in ["call-3", "call-4"] {
        session
            .task
            .handle(helper_message(SENDER_THREAD, SENDER_TURN, call_id))
            .await;
    }

    assert_eq!(
        child_run_parents(&session, HELPER_THREAD),
        [lead_run, lead_run]
    );
    let corrections: Vec<_> = session
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| delivery.kind == "childRunParentCorrected")
        .map(|delivery| delivery.parent_run_id)
        .collect();
    assert_eq!(corrections, [Some(sender_run)]);
}

// A helper whose turn Codex ends interrupted at its token limit ends that run stopped for the
// limit, and a `followup_task` then opens a new own run whose turn is not interrupted and whose
// tool calls go through; a helper stopped with every agent opens no run and its turn is still
// interrupted. Kills: the release dropped, so the new turn is interrupted and its calls denied; a
// `StopAll` stop cleared.
#[rstest]
#[case::token_limit(HelperStopReason::TokenLimit, true)]
#[case::stop_all(HelperStopReason::StopAll, false)]
#[tokio::test]
async fn a_followup_runs_a_helper_stopped_at_its_token_limit_again(
    #[case] reason: HelperStopReason,
    #[case] runs_again: bool,
) {
    let mut session = TestCodexSession::start().await;
    let (lead_run, sender_run) = spawn_helper_beside_sender(&mut session).await;
    let first_run = bound_run(&session, HELPER_THREAD);
    let delivery = Arc::clone(&session.task.calls.forks.delivery);
    let stopped_helpers = &delivery.dependencies.stopped_helpers;
    let sentence = reason.sentence();
    stopped_helpers
        .stop(
            session.task.record.session_id,
            HELPER_THREAD,
            first_run,
            reason,
            || bound_run(&session, HELPER_THREAD) == first_run,
        )
        .expect("the first run still owns the helper");
    end_helper_turn(&mut session, "interrupted").await;

    assert_eq!(
        session
            .engine
            .moves_of_run(first_run)
            .last()
            .is_some_and(|entry| matches!(
                entry,
                RunStateEntry::Stopped {
                    trigger: Some(StopTrigger::TokenLimit),
                    ..
                }
            )),
        runs_again
    );
    session
        .task
        .handle(helper_message(SENDER_THREAD, SENDER_TURN, "call-3"))
        .await;
    session
        .task
        .handle(turn_started_on(HELPER_THREAD, NEXT_HELPER_TURN))
        .await;

    let interrupt = session
        .scripted
        .script
        .next_sent_within(Duration::from_millis(300))
        .await;
    let expected_answer = if runs_again {
        assert_eq!(interrupt, None);
        assert_eq!(
            child_run_parents(&session, HELPER_THREAD),
            [lead_run, sender_run]
        );
        CodexHookAnswer::Pass
    } else {
        let interrupt = interrupt.expect("the new turn is interrupted");
        assert_eq!(interrupt["method"], "turn/interrupt");
        assert_eq!(
            interrupt["params"],
            json!({"threadId": HELPER_THREAD, "turnId": NEXT_HELPER_TURN})
        );
        session.scripted.script.answer(&interrupt, &json!({}));
        assert_eq!(child_run_parents(&session, HELPER_THREAD), [lead_run]);
        CodexHookAnswer::Deny { reason: sentence }
    };
    let answer = stopped_helpers
        .answer(
            &pre_tool_call(session.task.record.session_id, HELPER_THREAD),
            &CancellationToken::new(),
        )
        .await
        .expect("the stopped helpers never fail");
    assert_eq!(answer, Some(expected_answer));
}

/// Spawns [`HELPER_THREAD`] and [`SENDER_THREAD`] on a live lead turn and starts the first's turn
/// [`HELPER_TURN`]; answers the lead's run and the sender's own run.
async fn spawn_helper_beside_sender(session: &mut TestCodexSession) -> (RunId, RunId) {
    let lead_run = open_live_turn(session, LEAD_TURN).run_id;
    spawn_helper(session, HELPER_THREAD, "call-1", "/root/scout").await;
    spawn_helper(session, SENDER_THREAD, "call-2", "/root/sender").await;
    let sender_run = bound_run(session, SENDER_THREAD);
    session
        .task
        .handle(turn_started_on(HELPER_THREAD, HELPER_TURN))
        .await;
    (lead_run, sender_run)
}

/// Ends [`HELPER_TURN`] of [`HELPER_THREAD`] with `status`, so the helper rests.
async fn end_helper_turn(session: &mut TestCodexSession, status: &str) {
    let completed = turn_completed(HELPER_THREAD, HELPER_TURN, status);
    session
        .task
        .handle(notification("turn/completed", &completed["params"]))
        .await;
}

/// Routes one cumulative usage reading of [`HELPER_THREAD`] on `turn_id`, `total` tokens with
/// `last` of them the last request's, and answers the totals metered on the helper.
async fn helper_usage_deltas(
    session: &mut TestCodexSession,
    turn_id: &str,
    total: u64,
    last: u64,
) -> Vec<Option<u64>> {
    let delivery = Arc::clone(&session.task.calls.forks.delivery);
    let params = json!({"threadId": HELPER_THREAD, "turnId": turn_id, "tokenUsage": {
        "total": {"inputTokens": total, "outputTokens": 0, "totalTokens": total},
        "last": {"inputTokens": last, "outputTokens": 0, "totalTokens": last},
    }});
    let routed = session
        .task
        .routing
        .route_notification(
            &delivery,
            &mut session.task.record,
            CodexNotification::without_limit(
                "thread/tokenUsage/updated".to_owned(),
                RawValue::from_string(params.to_string()).expect("the params are JSON"),
            ),
        )
        .await;
    routed
        .metered_usage
        .iter()
        .filter(|delta| delta.thread_id == HELPER_THREAD)
        .map(|delta| delta.axis_deltas.total)
        .collect()
}

/// A pre-tool call on `thread_id`.
fn pre_tool_call(
    session_id: sidekicks_contracts::session::id::SessionId,
    thread_id: &str,
) -> CodexHookInput {
    CodexHookInput {
        owner: CodexHookOwner {
            session_id,
            is_side_question: false,
        },
        event: CodexHookEvent::PreToolUse,
        thread_id: thread_id.to_owned(),
        root_thread_id: None,
        turn_id: None,
        collaboration: CollaborationTools::default(),
        tool_name: None,
        tool_use_id: None,
        tool_input: None,
        cwd: None,
    }
}

/// Spawns the v2 helper `helper_thread` at `agent_path` by the call `call_id` on [`LEAD_TURN`].
async fn spawn_helper(
    session: &mut TestCodexSession,
    helper_thread: &str,
    call_id: &str,
    agent_path: &str,
) {
    let spawned = json!({
        "type": "subAgentActivity", "id": call_id, "kind": "started",
        "agentThreadId": helper_thread, "agentPath": agent_path,
    });
    session
        .task
        .handle(item_frame("item/started", LEAD_TURN, &spawned))
        .await;
    handle_answering_read(
        session,
        item_frame("item/completed", LEAD_TURN, &spawned),
        helper_thread,
        json!({"result": {"thread": {"id": helper_thread}}}),
    )
    .await;
}

/// The child run bound to the helper on `helper_thread`.
fn bound_run(session: &TestCodexSession, helper_thread: &str) -> RunId {
    let ChildRunLookup::Bound { run, .. } = session.task.record.child_run_on(helper_thread) else {
        panic!("the helper on {helper_thread} has a run");
    };
    run.run_id
}

/// The run each child run of the helper on `helper_thread` started beneath, in order.
fn child_run_parents(session: &TestCodexSession, helper_thread: &str) -> Vec<RunId> {
    session
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| {
            delivery.kind == "childRun"
                && delivery
                    .subagent
                    .as_ref()
                    .is_some_and(|subagent| subagent.subagent_id.as_str() == helper_thread)
        })
        .filter_map(|delivery| delivery.parent_run_id)
        .collect()
}

/// A `turn/started` of `turn_id` on `thread_id`.
fn turn_started_on(thread_id: &str, turn_id: &str) -> CodexSessionInbound {
    notification(
        "turn/started",
        &json!({
            "threadId": thread_id,
            "turn": {"id": turn_id, "items": [], "status": "inProgress"},
        }),
    )
}

/// The `interacted` item `sender_thread` puts on `turn_id` as its call `call_id` messages
/// [`HELPER_THREAD`].
fn helper_message(sender_thread: &str, turn_id: &str, call_id: &str) -> CodexSessionInbound {
    notification(
        "item/started",
        &json!({"threadId": sender_thread, "turnId": turn_id, "item": {
            "type": "subAgentActivity", "id": call_id, "kind": "interacted",
            "agentThreadId": HELPER_THREAD, "agentPath": "/root/scout",
        }}),
    )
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
    CodexSessionInbound::Frame(CodexNotification::without_limit(
        method.to_owned(),
        RawValue::from_string(params.to_string()).expect("the params are JSON"),
    ))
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
