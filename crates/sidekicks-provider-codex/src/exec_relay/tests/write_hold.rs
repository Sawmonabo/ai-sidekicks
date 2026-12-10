//! A session conversation's file writes held until their copy is kept: the executor sees a write
//! only after its file's copy, a read of a held path waits behind it, and a copy past the bound
//! lets the write go on.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::port::edit_checkpoint::{EditCheckpoint, EditCheckpointRequest};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Semaphore;

use super::{
    ClientSocket, ListeningRelay, admitted_environment, admitted_socket, assert_executor_quiet,
    initialize, listening_relay, next_forwarded, send_text,
};
use crate::exec_relay::CodexExecRelay;
use crate::exec_relay::session_environments::{SessionEnvironment, SessionEnvironmentKind};
use crate::exec_relay::write_hold::WRITE_COPY_BOUND;

// An edit-copy port that records each path it keeps and answers only once the test lets it.
#[derive(Default)]
struct GatedEditCheckpoint {
    kept: Mutex<Vec<PathBuf>>,
    gate: Semaphore,
}

impl EditCheckpoint for GatedEditCheckpoint {
    fn keep_before_edit(&self, request: EditCheckpointRequest) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            lock(&self.kept).push(request.path);
            self.gate
                .acquire()
                .await
                .expect("the gate stays open")
                .forget();
        })
    }
}

// A relay for a session whose edit copies go through a gated port, and a connection of the
// session's conversation on it, initialized.
async fn conversation_socket(
    folder: &std::path::Path,
) -> (ListeningRelay, Arc<GatedEditCheckpoint>, ClientSocket) {
    let session_id: SessionId = new_session_id();
    let listening = listening_relay(session_id, folder).await;
    let edit_checkpoint = Arc::new(GatedEditCheckpoint::default());
    register_edit_checkpoint(&listening.relay, Arc::clone(&edit_checkpoint));
    let (url, presented) = admitted_environment(
        &listening.relay,
        Some(SessionEnvironment {
            session_id,
            kind: SessionEnvironmentKind::Conversation,
        }),
    );
    let mut socket = admitted_socket(&url, &presented).await;
    initialize(&mut socket).await;
    (listening, edit_checkpoint, socket)
}

fn register_edit_checkpoint(relay: &CodexExecRelay, edit_checkpoint: Arc<GatedEditCheckpoint>) {
    relay
        .dependencies
        .edit_checkpoint
        .register(edit_checkpoint)
        .expect("the edit copy registers once");
}

fn write_file(id: u64, path: &std::path::Path) -> Value {
    json!({ "id": id, "method": "fs/writeFile", "params": {
        "path": path.to_string_lossy(),
        "dataBase64": "bmV3",
        "sandbox": null,
    }})
}

fn read_file(id: u64, path: &std::path::Path) -> Value {
    json!({ "id": id, "method": "fs/readFile", "params": {
        "path": path.to_string_lossy(),
        "sandbox": null,
    }})
}

// A conversation's write waits for its file's copy: nothing reaches the executor while the copy is
// being kept, a read of the same path waits behind it, and once the copy is kept the write and
// then the read go on. Killed by forwarding the write first, and by a read that does not wait.
#[tokio::test]
async fn a_write_reaches_the_executor_only_after_its_copy_and_a_read_waits_behind_it() {
    let folder = tempfile::tempdir().expect("a test folder");
    let file = folder.path().join("notes.txt");
    std::fs::write(&file, "old").expect("the file is written");
    let (mut listening, edit_checkpoint, mut socket) = conversation_socket(folder.path()).await;

    send_text(&mut socket, &write_file(2, &file)).await;
    send_text(&mut socket, &read_file(3, &file)).await;
    assert_executor_quiet(&mut listening.fake).await;
    let canonical = std::fs::canonicalize(&file).expect("the file resolves");
    assert_eq!(*lock(&edit_checkpoint.kept), vec![canonical]);

    edit_checkpoint.gate.add_permits(1);
    let write = next_forwarded(&mut listening.fake).await;
    assert_eq!(write["method"], "fs/writeFile");
    let read = next_forwarded(&mut listening.fake).await;
    assert_eq!(read["method"], "fs/readFile");
}

// A read of a path no write holds goes on at once, while another path's write is still held.
// Killed by every read waiting on any held write.
#[tokio::test]
async fn a_read_of_another_path_passes_a_held_write() {
    let folder = tempfile::tempdir().expect("a test folder");
    let held = folder.path().join("held.txt");
    let other = folder.path().join("other.txt");
    std::fs::write(&held, "old").expect("the held file is written");
    std::fs::write(&other, "old").expect("the other file is written");
    let (mut listening, edit_checkpoint, mut socket) = conversation_socket(folder.path()).await;

    send_text(&mut socket, &write_file(2, &held)).await;
    send_text(&mut socket, &read_file(3, &other)).await;
    let read = next_forwarded(&mut listening.fake).await;
    assert_eq!(read["method"], "fs/readFile");
    edit_checkpoint.gate.add_permits(1);
    let write = next_forwarded(&mut listening.fake).await;
    assert_eq!(write["method"], "fs/writeFile");
}

// A copy that never answers lets its write go on once the bound has passed, on a paused clock.
// Killed by holding the write past the bound.
#[tokio::test(start_paused = true)]
async fn a_copy_past_its_bound_lets_the_write_go_on_uncovered() {
    let folder = tempfile::tempdir().expect("a test folder");
    let file = folder.path().join("notes.txt");
    std::fs::write(&file, "old").expect("the file is written");
    let (mut listening, _edit_checkpoint, mut socket) = conversation_socket(folder.path()).await;

    send_text(&mut socket, &write_file(2, &file)).await;
    assert_executor_quiet(&mut listening.fake).await;
    tokio::time::advance(WRITE_COPY_BOUND + Duration::from_millis(1)).await;
    let write = next_forwarded(&mut listening.fake).await;
    assert_eq!(write["method"], "fs/writeFile");
}
