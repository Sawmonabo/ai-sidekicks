use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::question::QuestionClose;
use sidekicks_provider::driver::contract::params_and_results::ProviderRequestAnswer;
use sidekicks_provider::port::question::test_card::QuestionCard;
use sidekicks_provider::port::question::{QuestionPort, QuestionReply};

use super::ClaudeRequestSession;
use crate::run::controls::claude_dialog_session;
use crate::session::scripted::channel::ScriptedWrite;
use crate::session::scripted::daemon_services::PortCall;
use crate::session::scripted::{ScriptedSession, settle};
use crate::session::tool_server_calls::ClaudeToolServerCalls;

// Killed by handing on an ask Claude Code withdrew while its admission was in flight, and by
// keeping a withdrawal of an ask already handed on from the approval pipeline.
#[tokio::test(start_paused = true)]
async fn a_withdrawal_reaches_the_approval_pipeline_only_once_the_ask_did() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let tool_server_calls = ClaudeToolServerCalls::default();
    let request_session = ClaudeRequestSession {
        stream: &session.stream,
        dialog: claude_dialog_session(&session.live, "opus"),
        channel: Arc::clone(&session.live.channel),
        tool_server_calls: &tool_server_calls,
        interventions: &session.interventions,
        live: &session.live,
    };
    let admission = session.engine.hold_next_ask();

    let asked = session.requests.take_request(
        &request_session,
        session.read_request("early", &tool_ask("call-1")),
    );
    let withdrawn = async {
        tokio::task::yield_now().await;
        session
            .requests
            .take_request(&request_session, session.read_cancel("early"))
            .await;
        drop(admission);
    };
    tokio::join!(asked, withdrawn);
    settle().await;
    assert_eq!(session.ports.calls(), []);

    session.request("late", &tool_ask("call-2"));
    settle().await;
    session.cancel("late");
    settle().await;
    let calls = session.ports.calls();
    let [PortCall::Ask(key), PortCall::AskWithdrawn(withdrawn)] = calls.as_slice() else {
        panic!("the approval service sees one request and one withdrawal");
    };
    assert_eq!(withdrawn, key);
}

// Claude Code withdraws a question while its record's write is still queued: the withdrawal finds
// nothing on the card, and the question's own take withdraws it once the record lands. Killed by
// leaving the let-go out of a pending request's close.
#[tokio::test(start_paused = true)]
async fn a_question_withdrawn_before_its_record_landed_is_withdrawn_once_it_lands() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let card = Arc::new(QuestionCard::default());
    card.hold_records();
    let port: Arc<dyn QuestionPort> = card.clone();
    assert!(
        session
            .requests
            .dependencies
            .questions
            .register(port)
            .is_ok()
    );
    session.request(
        "question",
        &json!({
            "subtype": "can_use_tool",
            "tool_name": "AskUserQuestion",
            "tool_use_id": "call-1",
            "input": {"questions": [{"question": "Which name?", "header": "Name", "options": []}]},
        }),
    );
    card.wait_until_records_held(1).await;

    session.cancel("question");
    card.wait_until_withdrawals(1).await;
    assert!(card.taken().is_empty(), "the withdrawal finds nothing");
    card.land_records();
    card.wait_until_withdrawals(2).await;

    let taken = card.taken();
    assert_eq!(taken.len(), 1, "the record landed");
    let key = taken[0].request_id.as_str();
    assert_eq!(card.withdrawals(), [key, key]);
    card.wait_until_none_open().await;
}

// A question recorded waiting for its run whose take fails is withdrawn from the card by its
// request id, and Claude Code's request is answered denied, so the agent never waits on a request
// no card holds. Killed by leaving out the take's withdrawal or the driver's refusal.
#[tokio::test(start_paused = true)]
async fn a_question_whose_take_failed_is_withdrawn_and_refused() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let card = Arc::new(QuestionCard::default());
    card.fail_waiting_opens();
    let _withdrawal = card.hold_withdrawals();
    let port: Arc<dyn QuestionPort> = card.clone();
    assert!(
        session
            .requests
            .dependencies
            .questions
            .register(port)
            .is_ok()
    );
    session.request(
        "question",
        &json!({
            "subtype": "can_use_tool",
            "tool_name": "AskUserQuestion",
            "tool_use_id": "call-1",
            "input": {"questions": [{"question": "Which name?", "header": "Name", "options": []}]},
        }),
    );
    card.wait_until_waiting(1).await;
    let key = card.waiting()[0].request_id.clone();
    card.release_withdrawals();
    card.wait_until_withdrawals(1).await;
    settle().await;

    assert_eq!(card.withdrawals(), [key]);
    assert!(card.taken().is_empty(), "it never opened");
    card.wait_until_none_waiting().await;
    let answers = session.channel.answers();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].0, "question");
    assert_eq!(answers[0].1["behavior"], "deny");
}

// An ask from a helper no route holds stays pending at Claude Code: no answer, no card, no
// delivery. Killed by an unknown helper's ask falling back to the lead's run.
#[tokio::test(start_paused = true)]
async fn an_unknown_helpers_ask_stays_pending_at_the_provider() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");

    session.request("ask", &helper_ask("agent-unknown"));
    settle().await;

    assert_eq!(session.ports.calls(), []);
    assert!(
        session
            .engine
            .deliveries()
            .iter()
            .all(|delivery| delivery.kind != "permissionAsk")
    );
    let is_answered = session.channel.writes().into_iter().any(
        |write| matches!(write, ScriptedWrite::Answer { request_id, .. } if request_id == "ask"),
    );
    assert!(!is_answered, "the ask stays pending at the provider");
}

// A tool server's form the person closed goes back to Claude Code as the bare action with no
// content, and it is the one thing written: no interrupt, so the turn runs on. Killed by sending a
// close as `accept`, carrying content with it, or interrupting the turn.
#[rstest]
#[case::declined(QuestionClose::Declined, json!({"action": "decline"}))]
#[case::canceled(QuestionClose::Canceled, json!({"action": "cancel"}))]
#[tokio::test(start_paused = true)]
async fn a_closed_tool_server_form_goes_back_as_its_bare_action(
    #[case] close: QuestionClose,
    #[case] expected: Value,
) {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let card = Arc::new(QuestionCard::default());
    let port: Arc<dyn QuestionPort> = card.clone();
    assert!(
        session
            .requests
            .dependencies
            .questions
            .register(port)
            .is_ok()
    );
    let written_before = session.channel.writes().len();
    session.request(
        "form",
        &json!({
            "subtype": "elicitation",
            "mcp_server_name": "formprobe",
            "message": "Please enter your name",
            "mode": "form",
            "requested_schema": {
                "type": "object",
                "properties": {"name": {"type": "string", "title": "Name"}},
                "required": ["name"],
            },
            "property_order": ["name"],
        }),
    );
    card.wait_until_taken(1).await;
    let taken = card.taken();
    assert!(taken[0].is_tool_server_form);

    session
        .requests
        .respond(
            &session.live,
            &session.start.slots,
            taken[0].run_id,
            &taken[0].request_id,
            ProviderRequestAnswer::Question(QuestionReply::Close(close)),
        )
        .await
        .expect("the close is written");
    settle().await;

    assert_eq!(
        session.channel.writes().split_off(written_before),
        [ScriptedWrite::Answer {
            request_id: "form".to_owned(),
            answer: expected,
        }]
    );
}

// A helper's ask, asked while the lead holds its turn.
fn helper_ask(agent_id: &str) -> Value {
    json!({
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "input": {"command": "ls"},
        "tool_use_id": "call-1",
        "agent_id": agent_id,
    })
}

fn tool_ask(tool_use_id: &str) -> Value {
    json!({
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "input": {"command": "ls"},
        "tool_use_id": tool_use_id,
    })
}
