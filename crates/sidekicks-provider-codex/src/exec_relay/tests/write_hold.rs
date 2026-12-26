//! Conversation file writes reach the executor in order after the copy or its timeout.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{make_file_link, real_path};
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::port::edit_checkpoint::{
    AdmittedEdit, EditCapture, EditCheckpoint, EditCheckpointRequest, WRITE_COPY_BOUND,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use tokio::sync::{Notify, Semaphore, mpsc};
use url::Url;

use super::{
    FakeExecutor, LINE_WAIT, assert_executor_quiet, conversation, next_forwarded, relay_for,
};
use crate::exec_relay::CodexExecRelay;
use crate::exec_relay::executor::{CodexExecutor, RelayConnectionId};

struct GatedEditCheckpoint {
    kept: Mutex<Vec<PathBuf>>,
    uncovered: Mutex<Vec<EditCheckpointRequest>>,
    entered: Notify,
    gate: Semaphore,
}

struct FileRelay {
    relay: Arc<CodexExecRelay>,
    session_id: SessionId,
    executor: Arc<CodexExecutor>,
    connection: RelayConnectionId,
    fake: FakeExecutor,
    checkpoint: Arc<GatedEditCheckpoint>,
    _received: mpsc::Receiver<String>,
}

impl FileRelay {
    async fn new(folder: &Path) -> Self {
        let session_id = new_session_id();
        let relay = relay_for(session_id, folder);
        let checkpoint = Arc::new(GatedEditCheckpoint {
            kept: Mutex::new(Vec::new()),
            uncovered: Mutex::new(Vec::new()),
            entered: Notify::new(),
            gate: Semaphore::new(0),
        });
        relay
            .dependencies
            .edit_checkpoint
            .register(checkpoint.clone())
            .expect("the edit copy registers once");
        let (executor, connection, received, fake) = conversation(&relay, session_id).await;
        Self {
            relay,
            session_id,
            executor,
            connection,
            fake,
            checkpoint,
            _received: received,
        }
    }

    async fn send(&self, message: &Value) {
        self.relay
            .take_client_message(&self.executor, self.connection, message.to_string())
            .await;
    }
}

impl EditCheckpoint for GatedEditCheckpoint {
    fn admit(&self, request: EditCheckpointRequest) -> BoxFuture<'_, Option<AdmittedEdit<'_>>> {
        Box::pin(async move {
            Some(AdmittedEdit {
                source: Box::pin(std::future::ready(
                    request.path.parent().map(CheckoutSource::unbound_git),
                )),
                record: Box::new(move |capture| {
                    let request = request.clone();
                    Box::pin(async move {
                        match capture {
                            EditCapture::Keep { path, .. } => {
                                lock(&self.kept).push(path);
                                self.entered.notify_one();
                                self.gate
                                    .acquire()
                                    .await
                                    .expect("the gate stays open")
                                    .forget();
                            }
                            EditCapture::Uncovered => lock(&self.uncovered).push(request),
                        }
                        None
                    })
                }),
            })
        })
    }
}

fn file_uri(path: &Path) -> String {
    Url::from_file_path(path)
        .expect("an absolute test path")
        .to_string()
}

fn write_file(id: u64, path: &Path) -> Value {
    json!({ "id": id, "method": "fs/writeFile", "params": {
        "path": file_uri(path),
        "dataBase64": "bmV3",
        "sandbox": null,
    }})
}

fn read_file(id: u64, path: &Path) -> Value {
    json!({ "id": id, "method": "fs/readFile", "params": {
        "path": file_uri(path),
        "sandbox": null,
    }})
}

#[tokio::test]
async fn a_write_reaches_the_executor_only_after_its_copy_and_a_read_waits_behind_it() {
    let folder = tempfile::tempdir().expect("a test folder");
    let file = folder.path().join("notes here.txt");
    std::fs::write(&file, "old").expect("the file is written");
    let alias = folder.path().join("alias");
    make_file_link(&file, &alias).expect("the file has another name");
    let canonical = real_path(&file).expect("the file resolves");
    let mut held = FileRelay::new(folder.path()).await;

    // No yield to the copy task between the requests.
    held.send(&write_file(2, &alias)).await;
    held.send(&read_file(3, &file)).await;
    held.send(&json!({ "id": 4, "method": "fs/open", "params": {
        "mode": "replace", "handleId": "notes", "path": file_uri(&file),
    }}))
    .await;
    held.send(&json!({ "id": 5, "method": "fs/close", "params": { "handleId": "notes" } }))
        .await;
    held.send(&read_file(6, &alias)).await;
    held.send(
        &json!({ "id": 7, "method": "fs/getMetadataBatch", "params": {
            "paths": [file_uri(&file)],
        }}),
    )
    .await;

    assert_executor_quiet(&mut held.fake).await;
    assert_eq!(
        lock(&held.checkpoint.kept).as_slice(),
        std::slice::from_ref(&canonical)
    );
    held.checkpoint.gate.add_permits(1);
    assert_eq!(
        next_forwarded(&mut held.fake).await["method"],
        "fs/writeFile"
    );
    assert_eq!(
        next_forwarded(&mut held.fake).await["method"],
        "fs/readFile"
    );
    assert_executor_quiet(&mut held.fake).await;
    assert_eq!(*lock(&held.checkpoint.kept), [canonical.clone(), canonical]);

    held.checkpoint.gate.add_permits(1);
    for method in ["fs/open", "fs/close", "fs/readFile", "fs/getMetadataBatch"] {
        assert_eq!(next_forwarded(&mut held.fake).await["method"], method);
    }
}

#[tokio::test]
async fn a_read_of_another_path_passes_a_held_write() {
    let folder = tempfile::tempdir().expect("a test folder");
    let file = folder.path().join("held.txt");
    let other = folder.path().join("other.txt");
    let mut held = FileRelay::new(folder.path()).await;

    held.send(&write_file(2, &file)).await;
    held.send(&read_file(3, &file)).await;
    held.send(&read_file(4, &other)).await;
    let read = next_forwarded(&mut held.fake).await;
    assert_eq!(read["method"], "fs/readFile");
    assert_eq!(read["params"]["path"], file_uri(&other));

    held.relay.let_go(&held.executor, held.connection).await;
    held.checkpoint.gate.add_permits(1);
    assert_executor_quiet(&mut held.fake).await;
}

#[tokio::test]
async fn a_copy_past_its_bound_lets_the_write_go_on_uncovered() {
    let folder = tempfile::tempdir().expect("a test folder");
    let file = folder.path().join("notes.txt");
    std::fs::write(&file, "old").expect("the file is written");
    let mut held = FileRelay::new(folder.path()).await;
    let _change = held.relay.track_file_change(
        crate::exec_relay::session_environments::SessionEnvironment::conversation(
            held.session_id,
            None,
        ),
        ToolCallId::new("patch".to_owned()).expect("a file change id"),
        None,
        vec![file.clone()],
    );

    held.send(&write_file(2, &file)).await;
    tokio::time::timeout(LINE_WAIT, held.checkpoint.entered.notified())
        .await
        .expect("the copy starts");
    tokio::time::pause();
    assert_executor_quiet(&mut held.fake).await;
    tokio::time::advance(WRITE_COPY_BOUND + Duration::from_millis(1)).await;
    assert_eq!(
        next_forwarded(&mut held.fake).await["method"],
        "fs/writeFile"
    );
    let uncovered = lock(&held.checkpoint.uncovered);
    assert_eq!(uncovered.len(), 1);
    assert_eq!(
        uncovered[0].path,
        real_path(&file).expect("the file resolves")
    );
    assert_eq!(
        uncovered[0]
            .tool_call_id
            .as_ref()
            .expect("the tool call")
            .as_str(),
        "patch"
    );
}
