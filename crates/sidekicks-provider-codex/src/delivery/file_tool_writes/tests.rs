use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::port::file_tool_write::settle_queue::ClaimHold;
use sidekicks_provider::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOpened, FileToolWriteOutcome, FileToolWritePort,
    FileToolWriteSettled,
};
use sidekicks_std::mutex_lock::lock;

use crate::session::inbound::{CodexNotification, CodexSessionInbound};
use crate::session::test_fixture::messages::{turn_completed, turn_started};
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

const TURN: &str = "turn-1";
const ITEM: &str = "change-1";
const ADDED: &str = "/work/added.rs";
const MOVED_FROM: &str = "/work/old.rs";
const MOVED_TO: &str = "/work/moved.rs";
const MOVE_DIFF: &str = "@@ -1 +1 @@\n-old\n+new\n";

// The chat versions' intake, keeping each open and settle it is handed.
#[derive(Default)]
struct KeptFileToolWrites {
    opened: Mutex<Vec<FileToolWriteOpened>>,
    settled: Mutex<Vec<FileToolWriteSettled>>,
}

impl FileToolWritePort for KeptFileToolWrites {
    fn open_file_tool_write(
        &self,
        opened: FileToolWriteOpened,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.opened).push(opened);
        Box::pin(async { Ok(()) })
    }

    fn settle_file_tool_write(
        &self,
        settled: FileToolWriteSettled,
        _hold: Option<ClaimHold>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.settled).push(settled);
        Box::pin(async { Ok(()) })
    }
}

// A session on a live turn whose file changes reach `kept`.
fn start_session(kept: &Arc<KeptFileToolWrites>) -> impl Future<Output = TestCodexSession> {
    Box::pin(async move {
        let mut session = TestCodexSession::start().await;
        assert!(
            session
                .task
                .ports
                .file_tool_writes
                .register(Arc::clone(kept) as Arc<dyn FileToolWritePort>)
                .is_ok()
        );
        let binding_id = session.record_binding().await;
        session.daemon_turn_bindings.open_on(binding_id);
        session.scripted.script.send(&turn_started(TURN));
        session.task.handle_next().await;
        session
    })
}

// A `fileChange` item frame of `method` on the live turn, ending `status`: a file added and a
// file moved, its diff carrying the line Codex appends to name the move.
fn file_change_frame(method: &str, status: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": {
            "threadId": TEST_THREAD,
            "turnId": TURN,
            "item": {
                "type": "fileChange",
                "id": ITEM,
                "status": status,
                "changes": [
                    {"path": ADDED, "kind": {"type": "add"}, "diff": "fn added() {}\n"},
                    {
                        "path": MOVED_FROM,
                        "kind": {"type": "update", "move_path": MOVED_TO},
                        "diff": format!("{MOVE_DIFF}\n\nMoved to: {MOVED_TO}"),
                    },
                ],
            },
        },
    })
}

// Whether the change item's calls are still open on the session, none of them settled.
fn is_item_open(session: &TestCodexSession) -> bool {
    session
        .task
        .record
        .delivery
        .open_file_changes_by_item_id
        .contains_key(ITEM)
}

// What `kept` settled, by path, in the order handed.
fn settled_outcomes(kept: &KeptFileToolWrites) -> Vec<(PathBuf, FileToolWriteOutcome)> {
    lock(&kept.settled)
        .iter()
        .map(|settled| (settled.path.clone(), settled.outcome.clone()))
        .collect()
}

// Each change of a `fileChange` opens one call at its start, a move on the file it moves to, and
// settles at its end: an added file's whole content, a move's diff over the file it came from
// without the line naming the move, and no write for a declined item. Kills: the move opened on
// its source path; the move's suffix left on its diff; a declined item taken as written.
#[rstest]
#[case::completed("completed")]
#[case::declined("declined")]
#[tokio::test]
async fn a_codex_file_change_opens_each_change_and_settles_it_at_its_end(#[case] status: &str) {
    let kept = Arc::new(KeptFileToolWrites::default());
    let mut session = start_session(&kept).await;

    session
        .scripted
        .script
        .send(&file_change_frame("item/started", "inProgress"));
    session.task.handle_next().await;
    let opened: Vec<PathBuf> = lock(&kept.opened)
        .iter()
        .map(|opened| opened.path.clone())
        .collect();
    assert_eq!(opened, [PathBuf::from(ADDED), PathBuf::from(MOVED_TO)]);
    assert!(is_item_open(&session), "nothing settles at the start");

    session
        .scripted
        .script
        .send(&file_change_frame("item/completed", status));
    session.task.handle_next().await;
    let expected = if status == "declined" {
        vec![
            (PathBuf::from(ADDED), FileToolWriteOutcome::NotWritten),
            (PathBuf::from(MOVED_TO), FileToolWriteOutcome::NotWritten),
        ]
    } else {
        vec![
            (
                PathBuf::from(ADDED),
                FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(
                    "fn added() {}\n".to_owned(),
                )),
            ),
            (
                PathBuf::from(MOVED_TO),
                FileToolWriteOutcome::Claimed(FileToolWriteClaim::Patch {
                    base_path: Some(PathBuf::from(MOVED_FROM)),
                    unified_diff: MOVE_DIFF.to_owned(),
                    reconstruction_bytes: super::CODEX_FILE_CHANGE_CLAIM_BYTES_BUDGET,
                }),
            ),
        ]
    };
    let settled = poll_until(|| settled_outcomes(&kept), |settled| settled.len() >= 2).await;
    assert_eq!(settled, expected);
    let opened_ids: Vec<String> = lock(&kept.opened)
        .iter()
        .map(|opened| opened.call_id.clone())
        .collect();
    let settled_ids: Vec<String> = lock(&kept.settled)
        .iter()
        .map(|settled| settled.call_id.clone())
        .collect();
    assert_eq!(
        settled_ids, opened_ids,
        "each call settles under the id it opened"
    );
}

// A turn interrupted with a `fileChange` open settles each of its calls unread, and a progress
// diff of `item/fileChange/patchUpdated` settles none. Kills: the settle tied only to the item's
// end; a progress diff taken as the claim.
#[tokio::test]
async fn an_interrupted_codex_file_change_settles_unread_and_progress_settles_nothing() {
    let kept = Arc::new(KeptFileToolWrites::default());
    let mut session = start_session(&kept).await;

    session
        .scripted
        .script
        .send(&file_change_frame("item/started", "inProgress"));
    session.task.handle_next().await;
    let progress = json!({
        "threadId": TEST_THREAD,
        "turnId": TURN,
        "itemId": ITEM,
        "changes": [{"path": ADDED, "kind": {"type": "add"}, "diff": "fn progress() {}\n"}],
    });
    session
        .task
        .handle(CodexSessionInbound::Frame(
            CodexNotification::without_limit(
                "item/fileChange/patchUpdated".to_owned(),
                RawValue::from_string(progress.to_string()).expect("the params are JSON"),
            ),
        ))
        .await;
    assert!(is_item_open(&session), "a progress diff settles no call");

    session
        .scripted
        .script
        .send(&turn_completed(TEST_THREAD, TURN, "interrupted"));
    session.task.handle_next().await;
    let settled = poll_until(|| settled_outcomes(&kept), |settled| settled.len() >= 2).await;
    assert_eq!(
        settled,
        [
            (PathBuf::from(ADDED), FileToolWriteOutcome::Unread),
            (PathBuf::from(MOVED_TO), FileToolWriteOutcome::Unread),
        ]
    );
}
