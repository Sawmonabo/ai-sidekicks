//! A dropped link: an unkeyed call in flight settles unavailable at once, and a keyed one is sent
//! once more on the next link, under a new id, before the calls held meanwhile; a keyed call lost
//! a second time settles unavailable, and one whose caller went away is never sent again.

use std::pin::pin;
use std::time::Duration;

use serde_json::json;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::json_rpc::{CallScope, JsonRpcClient};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::session::directory::SessionCreate;
use sidekicks_contracts::session::methods::SessionRead;
use tokio_util::sync::CancellationToken;

use crate::helpers::{open_link, raw_request};

#[tokio::test(start_paused = true)]
async fn a_reconnect_replays_live_keyed_calls_once_before_held_work() {
    let client = JsonRpcClient::new();
    let (_first_link, mut daemon) = open_link(&client).await;
    let never = CancellationToken::new();
    let first_params = json!({ "clientIdempotencyKey": "key-1", "title": "kept" });
    let second_params = json!({ "clientIdempotencyKey": "key-2" });
    let mut first = pin!(client.call_raw(
        CallScope::Client,
        raw_request(&SessionCreate::DESCRIPTOR, &first_params),
        &never,
    ));
    let second = client.call_raw(
        CallScope::Client,
        raw_request(&SessionCreate::DESCRIPTOR, &second_params),
        &never,
    );
    let abandoned = client.call_raw(
        CallScope::Client,
        raw_request(
            &SessionCreate::DESCRIPTOR,
            &json!({ "clientIdempotencyKey": "abandoned" }),
        ),
        &never,
    );
    let unkeyed = client.call_raw(
        CallScope::Client,
        raw_request(&SessionRead::DESCRIPTOR, &json!({ "sessionId": "s" })),
        &never,
    );
    let first_send = daemon.next_message().await;
    assert_eq!(first_send["params"], first_params);
    let second_send = daemon.next_message().await;
    assert_eq!(second_send["params"], second_params);
    assert_eq!(
        daemon.next_message().await["params"]["clientIdempotencyKey"],
        "abandoned"
    );
    assert_eq!(daemon.next_message().await["method"], "session.read");

    drop(abandoned);
    drop(daemon);
    assert!(
        matches!(unkeyed.await, Err(ClientError::Unavailable { .. })),
        "an unkeyed call settles at the drop"
    );
    assert!(
        futures::poll!(&mut first).is_pending(),
        "a keyed call waits for the next link"
    );

    let held_params = json!({ "held": true });
    let held = client.call_raw(
        CallScope::Client,
        raw_request(&SessionRead::DESCRIPTOR, &held_params),
        &never,
    );
    let (_second_link, mut daemon) = open_link(&client).await;
    let first_replay = daemon.next_message().await;
    let second_replay = daemon.next_message().await;
    for (replayed, params, initial) in [
        (&first_replay, &first_params, &first_send),
        (&second_replay, &second_params, &second_send),
    ] {
        assert_eq!(replayed["method"], "session.create");
        assert_eq!(&replayed["params"], params);
        assert_ne!(
            replayed["id"], initial["id"],
            "a replay takes a new wire id"
        );
    }
    assert_eq!(daemon.next_message().await["params"], held_params);
    daemon
        .assert_no_message_within(Duration::from_secs(5))
        .await;

    daemon
        .answer(
            &first_replay["id"],
            json!({ "answeredBy": "the second link" }),
        )
        .await;
    let reply = first.await.expect("the first resent call is answered");
    assert_eq!(reply.json.get(), r#"{"answeredBy":"the second link"}"#);

    drop(daemon);
    assert!(matches!(held.await, Err(ClientError::Unavailable { .. })));
    assert!(
        matches!(second.await, Err(ClientError::Unavailable { .. })),
        "the second loss settles the remaining keyed call"
    );
    let (_third_link, mut daemon) = open_link(&client).await;
    daemon
        .assert_no_message_within(Duration::from_secs(5))
        .await;
}
