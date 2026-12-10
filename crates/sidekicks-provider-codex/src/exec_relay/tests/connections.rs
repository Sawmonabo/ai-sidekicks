//! Many connections onto the relay's one executor: each answered apart under its own ids, a
//! closed one's answers reaching no one, and every one answered by the executor's end and kept
//! open.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    ListeningRelay, admitted_socket, assert_quiet, initialize, initialized_executor,
    listening_relay, next_forwarded, next_line, next_text, relay_for, send_text,
};
use crate::exec_relay::CODEX_RELAY_ENVIRONMENT_ID;
use crate::exec_relay::executor::{QUEUE_STALL_BOUND, RelayConnectionId};

// The first of two connections sends a request and closes; the executor answers it after the
// close. The second's next request, under the same id, is answered, and the second never receives
// the first's answer, which the executor wrote ahead of the second's. Killed by a detach that
// removes every connection, by an answer with no connection handed to another one, and by a relay
// that refuses a method its table does not name.
#[tokio::test]
async fn a_closed_connections_answer_reaches_no_one_and_the_other_goes_on() {
    let folder = tempfile::tempdir().expect("a test folder");
    let ListeningRelay {
        relay,
        mut fake,
        url,
        presented,
    } = listening_relay(new_session_id(), folder.path()).await;
    let mut closing = admitted_socket(&url, &presented).await;
    let mut staying = admitted_socket(&url, &presented).await;
    initialize(&mut closing).await;
    initialize(&mut staying).await;
    let connections = || {
        lock(&relay.executor)
            .as_ref()
            .map_or(0, |executor| executor.connection_count())
    };
    assert_eq!(connections(), 2);

    send_text(&mut closing, &metadata_batch_request(2, "file:///closed")).await;
    let orphan = next_forwarded(&mut fake).await;
    closing.close(None).await.expect("the client closes");
    poll_until(connections, |open| *open == 1).await;
    fake.write(&json!({ "id": orphan["id"], "result": metadata_batch(1) }))
        .await;

    send_text(&mut staying, &metadata_batch_request(2, "file:///staying")).await;
    let request = next_forwarded(&mut fake).await;
    assert_eq!(request["params"]["paths"][0], "file:///staying");
    assert_ne!(request["id"], orphan["id"]);
    fake.write(&json!({ "id": request["id"], "result": metadata_batch(2) }))
        .await;
    assert_eq!(
        next_text(&mut staying).await,
        json!({ "id": 2, "result": metadata_batch(2) }),
        "the closed connection's answer reached the other"
    );
    assert_quiet(&mut staying).await;
}

// A connection whose writer stops taking lines holds up none of the executor's lines for another
// connection. A burst past its queue waits in order and reaches it once it reads again, the
// connection kept, and a queue its writer then takes nothing from for the stall bound lets it go,
// its socket told to close. Killed by the reader waiting on a full queue (the third answer never
// comes), by a full queue letting its connection go at once (the burst's check) and by a stall
// that never lets it go (the last wait).
#[tokio::test(start_paused = true)]
async fn a_connection_that_stops_reading_holds_up_no_other_and_goes_only_past_its_bound() {
    let folder = tempfile::tempdir().expect("a test folder");
    let relay = relay_for(new_session_id(), folder.path());
    let (executor, mut fake) = initialized_executor().await;
    relay.take_executor(Arc::clone(&executor));
    let (stalled_client, mut stalled_received) = mpsc::channel(1);
    let stalled_closed = CancellationToken::new();
    let (executor, stalled) = relay
        .attach_client(
            stalled_client,
            stalled_closed.clone(),
            CODEX_RELAY_ENVIRONMENT_ID.into(),
            None,
        )
        .expect("an executor runs");
    let (client, mut received) = mpsc::channel(16);
    let (_, reading) = relay
        .attach_client(
            client,
            CancellationToken::new(),
            CODEX_RELAY_ENVIRONMENT_ID.into(),
            None,
        )
        .expect("an executor runs");
    let start = |id: u64, process: &str| {
        json!({ "id": id, "method": "process/start", "params": {
            "processId": process,
            "argv": ["/bin/true"],
            "cwd": "file:///tmp",
            "env": {},
            "tty": false,
            "arg0": null,
        }})
        .to_string()
    };
    let mut answer_start = async |connection: RelayConnectionId, id: u64, process: &str| {
        relay
            .take_client_message(&executor, connection, start(id, process))
            .await;
        let sent = fake.next_sent().await;
        let relay_process = sent["params"]["processId"].clone();
        fake.write(&json!({ "id": sent["id"], "result": { "processId": relay_process } }))
            .await;
    };

    answer_start(stalled, 1, "first").await;
    answer_start(stalled, 2, "second").await;
    answer_start(reading, 3, "third").await;
    assert_eq!(next_line(&mut received).await["id"], 3);
    assert!(
        !stalled_closed.is_cancelled(),
        "a burst keeps its connection"
    );
    for id in [1, 2] {
        assert_eq!(next_line(&mut stalled_received).await["id"], id);
    }

    answer_start(stalled, 4, "fourth").await;
    answer_start(stalled, 5, "fifth").await;
    tokio::time::timeout(QUEUE_STALL_BOUND * 2, stalled_closed.cancelled())
        .await
        .expect("a queue its writer takes nothing from past the bound lets the connection go");
}

// A client's `fs/getMetadataBatch` of the one `path` under `id`.
fn metadata_batch_request(id: u64, path: &str) -> Value {
    json!({
        "id": id,
        "method": "fs/getMetadataBatch",
        "params": { "paths": [path], "sandbox": null },
    })
}

// An `fs/getMetadataBatch` result of one file, told apart by `modified_at_ms`.
fn metadata_batch(modified_at_ms: i64) -> Value {
    json!({ "results": [{ "Ok": {
        "isDirectory": false,
        "isFile": true,
        "isSymlink": false,
        "size": 1,
        "createdAtMs": 0,
        "modifiedAtMs": modified_at_ms,
    }}] })
}
