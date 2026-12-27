//! The daemon's calls to main on main's own connection, and the page-host role they reach.

use std::sync::Arc;

use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_browser::page_link::{PageLink as _, PageLinkError};
use sidekicks_client::transport::json_rpc::{
    CallScope, HandshakeAnswer, JsonRpcClient, RawRequest,
};
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::jsonrpc::negotiation::{
    CONNECTION_INITIALIZE_METHOD, CURRENT_PROTOCOL_VERSION, ConnectionInitializeRequest,
    NegotiationText, ProtocolVersion,
};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::preview::page_host::{
    PreviewPageDebuggerMessageRequest, PreviewPageDebuggerReport, PreviewPageDebuggerSend,
    PreviewPageTargetReport, PreviewReceivedResponse,
};
use tokio_util::sync::CancellationToken;

use super::{Connection, SESSION_TOKEN, assert_refusal, call, harness, settle, within};

const TARGET_REPORT: &str = <PreviewPageTargetReport as Method>::DESCRIPTOR.method;
const DEBUGGER_REPORT: &str = <PreviewPageDebuggerReport as Method>::DESCRIPTOR.method;
const DEBUGGER_SEND: &str = <PreviewPageDebuggerSend as Method>::DESCRIPTOR.method;

#[tokio::test]
async fn a_stand_in_main_on_the_client_answers_a_daemon_request_and_the_daemon_reads_it() {
    let harness = harness();
    let client_side = harness.connect(1 << 20).client.frames.into_inner();
    let main = JsonRpcClient::new();
    main.answer_daemon_requests::<PreviewPageDebuggerSend, _, _>(
        |params: PreviewPageDebuggerMessageRequest| async move {
            assert_eq!(params.message, r#"{"id":1,"method":"Page.reload"}"#);
            Ok(received())
        },
    );
    let initialize = initialize_request();
    let (answer, _link) = within(main.open_link(client_side, &initialize))
        .await
        .expect("the handshake is answered");
    assert!(matches!(answer, HandshakeAnswer::Initialized(_)));
    let report = RawRequest {
        descriptor: const { &<PreviewPageTargetReport as Method>::DESCRIPTOR },
        params: Some(
            RawValue::from_string(r#"{"pageId":"page","targetId":"target"}"#.to_owned())
                .expect("the params are JSON"),
        ),
        attachments: Vec::new(),
    };
    within(main.call_raw(CallScope::Client, report, &CancellationToken::new()))
        .await
        .expect("the report makes the connection the page host");

    let answer = within(
        harness
            .services
            .page_host
            .call::<PreviewPageDebuggerSend>(&debugger_message()),
    )
    .await
    .expect("main answers the daemon's request");
    assert_eq!(answer, received());
}

#[tokio::test(start_paused = true)]
async fn a_close_fails_every_daemon_call_still_waiting_with_one_error() {
    let harness = harness();
    let mut connection = harness.connect(1 << 20);
    initialize(&mut connection).await;
    take_page_host(&mut connection).await;
    let waiting: Vec<_> = (0..3)
        .map(|_| {
            let services = Arc::clone(&harness.services);
            tokio::spawn(async move {
                services
                    .page_host
                    .call::<PreviewPageDebuggerSend>(&debugger_message())
                    .await
            })
        })
        .collect();
    for _ in 0..3 {
        let request = connection.client.answer().await;
        assert_eq!(request["method"], json!(DEBUGGER_SEND), "{request}");
    }

    connection.stop.cancel();
    within(connection.serving)
        .await
        .expect("the connection ends");
    for call in waiting {
        let outcome = within(call).await.expect("the call's task ends");
        assert!(
            matches!(outcome, Err(PageLinkError::ConnectionClosed)),
            "{outcome:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_reply_naming_no_daemon_call_is_refused_under_its_id() {
    let harness = harness();
    let mut connection = harness.connect(1 << 20);
    initialize(&mut connection).await;
    take_page_host(&mut connection).await;

    connection
        .client
        .send(&json!({ "jsonrpc": "2.0", "id": 7, "result": { "received": true } }))
        .await;
    let answer = connection.client.answer().await;
    assert_eq!(answer["id"], json!(7), "{answer}");
    assert!(answer.get("error").is_some(), "{answer}");
}

#[tokio::test(start_paused = true)]
async fn a_second_page_host_is_refused_while_the_first_holds_the_role_and_taken_once_it_closes() {
    let harness = harness();
    let mut first = harness.connect(1 << 20);
    initialize(&mut first).await;
    take_page_host(&mut first).await;
    let lifetime = harness
        .services
        .page_host
        .page_lifetime(Some(first.transport.0))
        .expect("the first connection holds the page host");
    assert!(!lifetime.is_cancelled());
    let mut second = harness.connect(1 << 20);
    initialize(&mut second).await;

    second
        .client
        .send(&call(1, TARGET_REPORT, &json!({})))
        .await;
    assert_refusal(
        &second.client.answer().await,
        &json!(1),
        -31000,
        "preview.pageHost.alreadyHeld",
        "failedPrecondition",
        None,
    );

    first.stop.cancel();
    within(first.serving)
        .await
        .expect("the first connection ends");
    assert!(lifetime.is_cancelled());
    settle().await;
    take_page_host(&mut second).await;
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_debugger_reports_takes_no_call_slot() {
    let harness = harness();
    let mut connection = harness.connect(1 << 20);
    // Every call slot is held, so a report that took one would be refused.
    let held: Vec<Value> = (1..=MAX_CALLS_IN_FLIGHT)
        .map(|id| call(id, "test.wait", &json!({})))
        .collect();
    connection.client.send_all(&held).await;
    settle().await;

    let mut id = 10_000_u64;
    for _batch in 0..20 {
        let reports: Vec<Value> = (0..50)
            .map(|_| {
                id += 1;
                call(
                    id,
                    DEBUGGER_REPORT,
                    &json!({ "pageId": "page", "message": "{}" }),
                )
            })
            .collect();
        connection.client.send_all(&reports).await;
        for _ in 0..50 {
            let answer = connection.client.answer().await;
            assert!(answer.get("error").is_none(), "{answer}");
        }
    }
}

fn initialize_request() -> ConnectionInitializeRequest {
    ConnectionInitializeRequest {
        protocol_version: ProtocolVersion::new(CURRENT_PROTOCOL_VERSION.to_owned())
            .expect("this build's version is a date"),
        supported_protocols: None,
        client_id: None,
        session_token: Some(
            NegotiationText::new(SESSION_TOKEN.to_owned()).expect("the test's token is a token"),
        ),
        capabilities: None,
    }
}

async fn initialize(connection: &mut Connection) {
    connection
        .client
        .send(&call(
            2,
            CONNECTION_INITIALIZE_METHOD,
            &json!(initialize_request()),
        ))
        .await;
    let answer = connection.client.answer().await;
    assert_eq!(answer["result"]["compatible"], json!(true), "{answer}");
}

/// Makes `connection` the page host with a page-target report, which is answered.
async fn take_page_host(connection: &mut Connection) {
    connection
        .client
        .send(&call(0, TARGET_REPORT, &json!({})))
        .await;
    let answer = connection.client.answer().await;
    assert!(answer.get("error").is_none(), "{answer}");
}

fn debugger_message() -> PreviewPageDebuggerMessageRequest {
    serde_json::from_value(json!({
        "pageId": "page",
        "message": r#"{"id":1,"method":"Page.reload"}"#,
    }))
    .expect("the message reads")
}

fn received() -> PreviewReceivedResponse {
    serde_json::from_value(json!({ "received": true })).expect("the answer reads")
}
