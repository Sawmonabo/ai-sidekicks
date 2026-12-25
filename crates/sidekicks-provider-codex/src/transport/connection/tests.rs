use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::poll;
use rstest::rstest;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::question::QuestionClose;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::question::QuestionReply;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::Notify;

use super::scripted_service::{ScriptedService, connect_scripted_service};
use super::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexConnectionEvents,
    CodexConnectionHandlers, CodexForgottenRequest,
};
use crate::server_requests::{
    CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON, CodexAskKind, CodexInboundServerRequest,
    CodexRoutedMethod, CodexServerRequestAnswer, CodexServerRequestDecision,
    CodexServerRequestResponder, compose_unrouted_request_error,
};
use crate::session::errors::CodexError;

#[derive(Default)]
struct RecordedEvents {
    dropped: Mutex<Vec<String>>,
    held_requests_dropped: Mutex<Vec<CodexForgottenRequest>>,
}

enum TestResponder {
    // Holds every ask, notifying once it is held.
    Hold(Arc<Notify>),
    // Accepts every elicitation with one text answer.
    AcceptElicitation(String),
    // Fails every ask.
    Fail,
}

// Kills: a request past its deadline mapped back to `Transport`, which a caller would send again
// blind, or ended before the deadline.
#[tokio::test(start_paused = true)]
async fn a_request_past_its_deadline_is_unanswered() {
    let (connection, _service, _events) = connect(usize::MAX, None);
    let params = json!({});
    let request = connection.request("thread/read", &params);
    tokio::pin!(request);

    tokio::time::advance(CODEX_REQUEST_TIMEOUT.saturating_sub(Duration::from_millis(1))).await;
    let is_pending_before = poll!(request.as_mut()).is_pending();
    tokio::time::advance(Duration::from_millis(1)).await;
    let error = request.await.expect_err("no answer came");

    assert!(is_pending_before);
    assert_unanswered(error, "thread/read", RefusalCode::ProviderTimeout);
}

// Kills: the overloaded or draining answer left on the `Internal` arm, or the connection closed on
// either, which would cut the session's running turns; a draining answer's reason not read (the
// case whose words say nothing of draining) or, where it carries no reason, its words not read
// (the case of a release that sends none); a key the answer quotes carried unscrubbed.
#[rstest]
#[case::overloaded_quoting_a_key(
    json!({
        "code": -32001,
        "message": "Overloaded for sk-qqqqqqqqqqqqqqqqqqqqqqqq; retry later.",
    }),
    "retry later.",
    false
)]
#[case::draining_by_its_reason_alone(
    json!({
        "code": -32600,
        "message": "retry after reconnecting",
        "data": { "reason": "serverShuttingDown" },
    }),
    "retry after reconnecting",
    true
)]
#[case::draining_with_no_reason(
    json!({ "code": -32600, "message": "Server is draining; retry after reconnecting" }),
    "Server is draining; retry after reconnecting",
    true
)]
#[tokio::test]
async fn overloaded_and_draining_answers_refuse_the_request_and_keep_the_connection(
    #[case] answer: Value,
    #[case] unavailable_words: &str,
    #[case] is_draining_answer: bool,
) {
    let (connection, mut service, events) = connect(usize::MAX, None);
    let params = json!({});

    let refused = connection.request("turn/start", &params);
    tokio::pin!(refused);
    assert!(poll!(refused.as_mut()).is_pending());
    let request = service.next_sent().await;
    service.send(&json!({ "jsonrpc": "2.0", "id": request["id"], "error": answer }));
    let error = refused.await.expect_err("the service refused the request");
    let is_draining = error.is_service_draining();
    let driver_error = DriverError::from(error);

    let answered = connection.request("thread/read", &params);
    tokio::pin!(answered);
    assert!(poll!(answered.as_mut()).is_pending());
    let request = service.next_sent().await;
    service.answer(&request, &json!({ "thread": "t" }));
    let reply = answered.await.expect("the same connection still answers");

    assert_eq!(reply.get(), r#"{"thread":"t"}"#);
    assert!(
        events
            .dropped
            .lock()
            .expect("no test thread panicked")
            .is_empty()
    );
    assert_eq!(is_draining, is_draining_answer);
    let DriverError::Refused(refusal) = driver_error else {
        panic!("the driver error is {driver_error:?}");
    };
    assert_eq!(refusal.code, RefusalCode::ProviderUnavailable);
    let detail = refusal.detail.expect("the refusal carries its detail");
    let carried = detail["providerFailureDetail"]
        .as_str()
        .expect("the detail is text");
    assert!(carried.contains(unavailable_words), "{carried}");
    assert!(!carried.contains("sk-q"), "{carried}");
}

// On a paused clock a request the close did not fail would end at its deadline instead.
#[tokio::test(start_paused = true)]
async fn a_dropped_socket_fails_every_pending_request_and_withdraws_the_held_asks() {
    let held = Arc::new(Notify::new());
    let (connection, mut service, events) = connect(
        usize::MAX,
        Some(Arc::new(TestResponder::Hold(Arc::clone(&held)))),
    );
    service.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "thread-1", "turnId": "turn-1" },
    }));
    held.notified().await;
    let first_delivery = connection
        .shared
        .lock_state()
        .held
        .keys()
        .next()
        .unwrap()
        .clone();
    let late = connection.shared.route_ask(
        RawValue::from_string("8".to_owned()).expect("the id is JSON"),
        CodexRoutedMethod::CommandExecutionApproval,
        RawValue::from_string(r#"{"threadId":"thread-2","turnId":"turn-2"}"#.to_owned())
            .expect("the params are JSON"),
    );
    let second_delivery = connection
        .shared
        .lock_state()
        .held
        .keys()
        .find(|key| **key != first_delivery)
        .unwrap()
        .clone();

    let params = json!({});
    let first = connection.request("thread/read", &params);
    let second = connection.request("turn/start", &params);
    tokio::pin!(first, second);
    assert!(poll!(first.as_mut()).is_pending());
    assert!(poll!(second.as_mut()).is_pending());
    assert_eq!(service.next_sent().await["method"], "thread/read");
    assert_eq!(service.next_sent().await["method"], "turn/start");
    service.close("the service ended");

    for (outcome, method) in [(first.await, "thread/read"), (second.await, "turn/start")] {
        assert_unanswered(
            outcome.expect_err("the socket closed before the answer"),
            method,
            RefusalCode::ProviderUnavailable,
        );
    }

    let error = connection
        .request("thread/read", &params)
        .await
        .expect_err("the closed link cannot send");
    assert!(matches!(error, CodexError::Transport { .. }), "{error:?}");
    let DriverError::Refused(refusal) = DriverError::from(error) else {
        panic!("failure before the write is a refusal");
    };
    assert_eq!(refusal.code, RefusalCode::ProviderUnavailable);

    assert_eq!(
        *events.dropped.lock().expect("no test thread panicked"),
        ["the service ended"]
    );

    // A responder decision can finish after the connection's reader reports the close.
    late.await;
    let announced = held.notified();
    tokio::pin!(announced);
    assert!(poll!(announced.as_mut()).is_pending());
    let mut dropped = events
        .held_requests_dropped
        .lock()
        .expect("no test thread panicked");
    dropped.sort_by(|left, right| left.thread_id.cmp(&right.thread_id));
    assert_eq!(
        *dropped,
        [
            CodexForgottenRequest {
                request_id: first_delivery,
                ask_kind: CodexAskKind::Approval,
                thread_id: Some("thread-1".to_owned()),
            },
            CodexForgottenRequest {
                request_id: second_delivery,
                ask_kind: CodexAskKind::Approval,
                thread_id: Some("thread-2".to_owned()),
            },
        ]
    );
}

// No answer can be read as consent: an unknown method gets `-32601`, and a routed ask with no
// responder or a failing one its own refusal.
#[rstest]
#[case::outside_the_table(
    "currentTime/read",
    None,
    json!({ "jsonrpc": "2.0", "id": "ask-1", "error": compose_unrouted_request_error() })
)]
#[case::routed_without_a_responder(
    "item/fileChange/requestApproval",
    None,
    json!({ "jsonrpc": "2.0", "id": "ask-1", "result": { "decision": "decline" } })
)]
#[case::routed_to_a_failing_responder(
    "item/fileChange/requestApproval",
    Some(TestResponder::Fail),
    json!({ "jsonrpc": "2.0", "id": "ask-1", "result": { "decision": "decline" } })
)]
#[tokio::test]
async fn a_server_request_nothing_decides_is_refused(
    #[case] method: &str,
    #[case] responder: Option<TestResponder>,
    #[case] expected: Value,
) {
    let responder =
        responder.map(|responder| Arc::new(responder) as Arc<dyn CodexServerRequestResponder>);
    let (_connection, mut service, _events) = connect(usize::MAX, responder);

    service.send(&json!({
        "jsonrpc": "2.0",
        "id": "ask-1",
        "method": method,
        "params": { "threadId": "thread-1", "turnId": "turn-1" },
    }));

    assert_eq!(service.next_sent().await, expected);
}

// A person's close of a tool server's form goes to Codex as `decline` or `cancel` with no
// `content`, and that answer is the only frame written, so nothing interrupts the turn. Kills: a
// close composed as `accept`, a `content` member sent beside it, or the two actions swapped.
#[rstest]
#[case::declined(QuestionClose::Declined, "decline")]
#[case::canceled(QuestionClose::Canceled, "cancel")]
#[tokio::test]
async fn a_closed_tool_server_form_is_answered_with_its_action_alone(
    #[case] close: QuestionClose,
    #[case] action: &str,
) {
    let held = Arc::new(Notify::new());
    let (connection, mut service, _events) = connect(
        usize::MAX,
        Some(Arc::new(TestResponder::Hold(Arc::clone(&held)))),
    );
    service.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "mcpServer/elicitation/request",
        "params": {
            "threadId": "thread-1",
            "turnId": "turn-1",
            "serverName": "tracker",
            "mode": "form",
            "message": "Which board?",
            "requestedSchema": {
                "type": "object",
                "properties": { "board": { "type": "string" } },
                "required": ["board"],
            },
        },
    }));
    held.notified().await;

    let key = connection
        .shared
        .lock_state()
        .held
        .keys()
        .next()
        .unwrap()
        .clone();
    let reply = QuestionReply::Close(close);
    connection
        .answer_held_request(&key, &CodexServerRequestAnswer::Replied { reply })
        .await
        .expect("the close is sent");

    assert_eq!(
        service.next_sent().await,
        json!({ "jsonrpc": "2.0", "id": 7, "result": { "action": action } })
    );
    assert!(service.sent.try_recv().is_err(), "nothing else was sent");
}

#[tokio::test]
async fn an_answer_past_the_limit_is_refused_and_a_refusal_past_it_sends_nothing() {
    let responder = TestResponder::AcceptElicitation("x".repeat(400));
    let (connection, mut service, events) = connect(300, Some(Arc::new(responder)));
    let method = "mcpServer/elicitation/request";

    let params = json!({"_meta":{"codex_approval_kind":"mcp_tool_call"}});
    service.send(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }));
    assert_eq!(
        service.next_sent().await,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": CodexRoutedMethod::ElicitationRequest
                .compose_refused_result(CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON),
        })
    );

    let long_id = "i".repeat(300);
    service.send(&json!({ "jsonrpc": "2.0", "id": long_id, "method": method, "params": params }));
    connection.shared.retired.cancelled().await;
    assert!(
        connection.is_closed(),
        "Codex cannot be left waiting for that refusal"
    );
    assert_eq!(
        events.dropped.lock().expect("the drop was recorded").len(),
        1
    );
    assert!(service.sent.try_recv().is_err(), "nothing else was sent");
}

impl CodexConnectionEvents for RecordedEvents {
    fn notification(&self, _method: &str, _params: Box<RawValue>) {}

    fn dropped(&self, reason: &str) {
        self.dropped
            .lock()
            .expect("no test thread panicked")
            .push(reason.to_owned());
    }

    fn held_requests_dropped(&self, dropped: Vec<CodexForgottenRequest>) {
        self.held_requests_dropped
            .lock()
            .expect("no test thread panicked")
            .extend(dropped);
    }

    fn service_draining(&self, _message: &str) {}

    fn request_timed_out(&self, _silent_for: Duration) {}

    fn answered_after_timeout(&self) {}
}

impl CodexServerRequestResponder for TestResponder {
    fn answer(
        &self,
        _request: CodexInboundServerRequest,
    ) -> BoxFuture<'static, Result<CodexServerRequestDecision, DriverError>> {
        let decision = match self {
            Self::Hold(held) => {
                let held = Arc::clone(held);
                Ok(CodexServerRequestDecision::Held {
                    on_held: Some(Box::new(move || held.notify_one())),
                    on_sent: None,
                })
            }
            Self::AcceptElicitation(text) => {
                let payload: Map<String, Value> = serde_json::from_value(json!({ "answer": text }))
                    .expect("the payload is an object");
                Ok(CodexServerRequestDecision::Answer {
                    answer: CodexServerRequestAnswer::Allow {
                        is_for_session: false,
                        payload: Some(payload),
                    },
                    on_sent: None,
                })
            }
            Self::Fail => Err(DriverError::Internal("the responder failed".into())),
        };
        Box::pin(async move { decision })
    }
}

fn connect(
    limit: usize,
    responder: Option<Arc<dyn CodexServerRequestResponder>>,
) -> (
    CodexAppServerConnection,
    ScriptedService,
    Arc<RecordedEvents>,
) {
    let events = Arc::new(RecordedEvents::default());
    let (connection, service) = connect_scripted_service(
        limit,
        CodexConnectionHandlers {
            events: Arc::clone(&events) as Arc<dyn CodexConnectionEvents>,
            responder,
            token_refresher: None,
            raw_messages: Arc::new(PortRegistration::new("raw provider messages")),
        },
    );
    (connection, service, events)
}

fn assert_unanswered(error: CodexError, requested_method: &str, code: RefusalCode) {
    let CodexError::Unanswered { method, .. } = &error else {
        panic!("the request ended as {error:?}");
    };
    assert_eq!(method, requested_method);
    let DriverError::Unanswered(unanswered) = DriverError::from(error) else {
        panic!("the driver error is not unanswered");
    };
    assert_eq!(unanswered.refusal.code, code);
}
