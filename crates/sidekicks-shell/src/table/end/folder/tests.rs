use std::collections::HashSet;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::terminal::{TerminalId, TerminalOpenRequest};
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{
    harness_test_name, list_user_process_ids, pass_through_start, pin_child_process,
};
use sidekicks_provider::driver::child_records::SPAWN_NONCE_ENVIRONMENT_NAME;
use sidekicks_workspace::folder::canonical_path::canonical_folder_path;
use tokio::sync::watch;

use super::{end_matching_processes, read_trees};
use crate::output::stream::ShellOutputEnd;
use crate::record::ShellRecord;
use crate::table::TableShared;
use crate::test_table::{session, table_fixture};

// Set on a stand-in's start, so the harness running ignored tests leaves the stand-in idle.
const STAND_IN_VARIABLE: &str = "SIDEKICKS_TEST_FOLDER_STAND_IN";
// The folder a stand-in starts a child stand-in working in.
const CHILD_FOLDER_VARIABLE: &str = "SIDEKICKS_TEST_FOLDER_STAND_IN_CHILD";
const READY_LINE: &str = "ready";
// What a stand-in prints once its child stand-in has ended.
const CHILD_ENDED_LINE: &str = "child ended";
// How long a test waits for a line a stand-in prints or for its end.
const LINE_WAIT: Duration = Duration::from_secs(30);

// A stand-in process working in a folder, which ends once its standard input closes; its
// output stays open until it has ended, so the harness's last lines have somewhere to go.
struct StandIn {
    child: Child,
    output: Option<BufReader<ChildStdout>>,
}

impl StandIn {
    // Starts this test program's stand-in working in `folder`, and its child in
    // `child_folder`, answering once both are ready.
    fn start(folder: &Path, child_folder: Option<&Path>) -> Self {
        Self::start_carrying(folder, child_folder, None)
    }

    // Starts a stand-in as [`Self::start`] does, carrying `nonce` in its environment as a
    // shell's processes carry their shell's.
    fn start_carrying(folder: &Path, child_folder: Option<&Path>, nonce: Option<&str>) -> Self {
        let program = pass_through_start(&harness_test_name(
            module_path!(),
            "folder_process_stand_in",
        ));
        let mut command = Command::new(program.program);
        command
            .args(program.arguments)
            .current_dir(folder)
            .env(STAND_IN_VARIABLE, "1")
            .env_remove(CHILD_FOLDER_VARIABLE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(child_folder) = child_folder {
            command.env(CHILD_FOLDER_VARIABLE, child_folder);
        }
        if let Some(nonce) = nonce {
            command.env(SPAWN_NONCE_ENVIRONMENT_NAME, nonce);
        }
        let mut child = command.spawn().expect("the stand-in starts");
        let mut output =
            BufReader::new(child.stdout.take().expect("the stand-in's output is piped"));
        // The harness writes its own lines around the test's.
        let is_ready = (&mut output)
            .lines()
            .any(|line| line.expect("the stand-in's output reads") == READY_LINE);
        assert!(is_ready, "the stand-in became ready");
        Self {
            child,
            output: Some(output),
        }
    }

    // Whether the stand-in still runs.
    fn is_running(&mut self) -> bool {
        self.child
            .try_wait()
            .expect("the stand-in's exit reads")
            .is_none()
    }

    // Whether the stand-in has ended within the wait; a killed process can still be exiting
    // once its kill's wait answers, so its end is read again until it lands.
    fn ends_within_wait(&mut self) -> bool {
        let deadline = Instant::now() + LINE_WAIT;
        while self.is_running() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    // Whether the stand-in prints `line` within the wait, its output read from here on.
    fn prints_line(&mut self, line: &str) -> bool {
        let output = self
            .output
            .take()
            .expect("the stand-in's output is read once");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            // The test may stop listening first; the rest is still read, so the stand-in's
            // last lines have somewhere to go.
            let mut is_listening = true;
            for printed in output.lines() {
                let printed = printed.expect("the stand-in's output reads");
                if is_listening {
                    is_listening = sender.send(printed).is_ok();
                }
            }
        });
        let deadline = Instant::now() + LINE_WAIT;
        while let Ok(printed) =
            lines.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if printed == line {
                return true;
            }
        }
        false
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        if let Err(error) = self.child.wait() {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "a stand-in could not be waited for"
            );
        }
    }
}

// Only systems with a nonce search can find a process outside the shell's job.
fn expected_nonces(nonce: &str) -> HashSet<String> {
    match list_user_process_ids() {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => HashSet::new(),
        listed => {
            listed.expect("this user's processes are listed");
            HashSet::from([nonce.to_owned()])
        }
    }
}

// The stand-in reports when its child ends and exits when the harness closes its input.
#[test]
#[ignore = "a stand-in process the folder tests start"]
fn folder_process_stand_in() {
    if std::env::var_os(STAND_IN_VARIABLE).is_none() {
        return;
    }
    let child: Option<(Option<ChildStdin>, JoinHandle<()>)> =
        std::env::var_os(CHILD_FOLDER_VARIABLE).map(|folder| {
            let mut child = StandIn::start(Path::new(&folder), None);
            let input = child.child.stdin.take();
            let waiting = thread::spawn(move || {
                child
                    .child
                    .wait()
                    .expect("the child stand-in is waited for");
                writeln!(io::stdout().lock(), "{CHILD_ENDED_LINE}")
                    .expect("the stand-in writes its child's end");
            });
            (input, waiting)
        });
    {
        let mut output = io::stdout().lock();
        writeln!(output, "{READY_LINE}").expect("the stand-in writes its ready line");
        output.flush().expect("the ready line is flushed");
    }
    io::copy(&mut io::stdin().lock(), &mut io::sink()).expect("the stand-in reads its input");
    if let Some((input, waiting)) = child {
        drop(input);
        waiting.join().expect("the child's wait ends");
    }
}

// Closing a folder ends its descendants and escaped carriers that work inside. It keeps
// unrelated processes and parent shells working outside, including those in a sibling folder
// whose name starts with the same bytes.
#[tokio::test]
async fn a_folder_close_keeps_outside_shells_and_ends_inside_children_and_escaped_carriers() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let tree = scratch.path().join("tree");
    let outside = scratch.path().join("tree-next");
    for folder in [&tree, &outside] {
        std::fs::create_dir(folder).expect("a folder is made");
    }
    let inside_shell = StandIn::start(&tree, None);
    let nonce = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d10";
    let mut parent_shell = StandIn::start_carrying(&outside, Some(&tree), Some(nonce));
    let told_shell = StandIn::start(&outside, None);
    let mut escaped = StandIn::start_carrying(&tree, None, Some(nonce));
    let mut unrelated = StandIn::start(&tree, None);
    let tree_key = canonical_folder_path(&tree)
        .await
        .expect("the tree's folder resolves");

    let [inside, parent, told] = std::array::from_fn(|_| {
        TerminalId::new(mint_uuid_v7().to_string()).expect("a minted UUID is a terminal id")
    });
    let pin = |shell: &StandIn| pin_child_process(shell.child.id()).expect("the shell pins");
    let (trees, carried_nonces) = read_trees(
        vec![
            (inside.clone(), pin(&inside_shell), None),
            (parent, pin(&parent_shell), None),
            (told.clone(), pin(&told_shell), Some(tree)),
        ],
        &HashSet::from([nonce.to_owned()]),
    )
    .expect("the owned processes are pinned");
    let inside_shells = end_matching_processes(trees, &tree_key, super::FolderAction::Close)
        .await
        .expect("the processes inside are ended");

    assert_eq!(inside_shells, HashSet::from([inside, told]));
    assert!(
        parent_shell.prints_line(CHILD_ENDED_LINE),
        "the child working inside is ended"
    );
    assert!(parent_shell.is_running(), "the shell outside lives");
    assert!(unrelated.is_running(), "an unrelated process inside lives");
    let expected = expected_nonces(nonce);
    assert_eq!(carried_nonces, expected);
    if expected.is_empty() {
        assert!(
            escaped.is_running(),
            "the unrelated process outside the job lives"
        );
    } else {
        assert!(escaped.ends_within_wait(), "the escaped carrier is ended");
    }
}

// Kills dropping the held open's wake on the session's deletion: a deletion begun while a
// folder hold keeps an open waiting settles with the hold still in force, and the open is
// refused as the session's other opens are.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_deleted_while_its_open_waits_on_a_folder_hold_refuses_the_open() {
    let (_gate, gate_reader) = watch::channel(true);
    let fixture = table_fixture(gate_reader).await;
    let request = TerminalOpenRequest {
        ended_on_arrival: None,
        resume_binding_id: None,
        session_id: session(),
        client_idempotency_key: ClientUuid::new("0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0002".to_owned())
            .expect("a client UUID"),
    };

    let hold = fixture
        .table
        .close_shells_in_folder(&fixture.working_folder, super::FolderAction::Close)
        .await
        .expect("the folder's shells close");
    let mut opening = tokio::spawn({
        let table = Arc::clone(&fixture.table);
        async move { table.open(request).await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut opening)
            .await
            .is_err(),
        "the open waits while the hold lasts"
    );
    assert!(
        fixture
            .table
            .shared
            .lock_sessions()
            .get(&session())
            .is_none_or(|session| session.shells.is_empty()),
        "no shell starts while the hold lasts"
    );
    let deleted =
        tokio::time::timeout(LINE_WAIT, fixture.table.close_session_shells(&session())).await;
    drop(hold);
    let opened = opening.await.expect("the open's task ends");

    drop(
        deleted
            .expect("the deletion settles while the folder's hold lasts")
            .expect("the deletion ends every shell"),
    );
    let refusal = match opened.expect_err("the held open is refused") {
        HandlerError::Refused(refusal) => refusal.code,
        other @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
            panic!("a refusal, not {other:?}")
        }
    };
    assert_eq!(refusal, RefusalCode::SessionNotFound);
}

// A record of the fixture's session carrying `spawn_nonce`, as a started shell's does.
fn record_carrying(shared: &Arc<TableShared>, spawn_nonce: &str) -> Arc<ShellRecord> {
    let list = shared
        .session_of(&mut shared.lock_sessions(), &session())
        .list
        .clone();
    let record = ShellRecord::new(
        session(),
        TerminalId::new(spawn_nonce.to_owned()).expect("a UUID is a terminal id"),
        crate::record::ShellOpenKey {
            resume_binding_id: None,
            client_idempotency_key: ClientUuid::new(spawn_nonce.to_owned()).expect("a client UUID"),
            sandbox: None,
        },
        "sh".to_owned(),
        crate::record::ShellOrigin {
            folder: std::env::temp_dir(),
            place: None,
            size: crate::start::INITIAL_SHELL_SIZE,
            restored_tab_id: None,
        },
        Arc::clone(&shared.record_deps),
        list,
    );
    record.set_spawn_nonce(spawn_nonce);
    record
}

// Kills a shell's end that lets its nonce go before keeping it among the ended, an end with no
// scan for its carriers, and a close that keeps a nonce whose carrier ended: an ended shell's
// nonce joins the ended ones before its record lets it go, goes at once when nothing carries
// it, and stays while its carrier lives, until a close finds the carrier ended.
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_shell_s_nonce_is_kept_only_while_a_process_carries_it() {
    let (_gate, gate_reader) = watch::channel(true);
    let fixture = table_fixture(gate_reader).await;
    let shared = Arc::clone(&fixture.table.shared);
    let outside = tempfile::tempdir().expect("a scratch folder");
    let uncarried = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0003";
    let carried = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0004";
    let carrier = StandIn::start_carrying(outside.path(), None, Some(carried));
    let uncarried_shell = record_carrying(&shared, uncarried);
    let carried_shell = record_carrying(&shared, carried);

    let ended_held = shared.lock_ended_nonces();
    let ending = thread::spawn({
        let shared = Arc::clone(&shared);
        let shell = Arc::clone(&uncarried_shell);
        move || {
            shared.record_shell_end(&shell, ShellOutputEnd::Closed, true);
        }
    });
    thread::sleep(Duration::from_millis(200));
    let is_kept_while_waiting = uncarried_shell.spawn_nonce().is_some();
    drop(ended_held);
    ending.join().expect("the end is recorded");
    let is_kept_at_end = shared.lock_ended_nonces().contains(uncarried);
    shared.record_shell_end(&carried_shell, ShellOutputEnd::Closed, true);
    shared
        .forget_uncarried_nonces(HashSet::from([uncarried.to_owned(), carried.to_owned()]))
        .await;
    let after_end = shared.lock_ended_nonces().clone();
    let live_close = fixture
        .table
        .close_shells_in_folder(&fixture.working_folder, super::FolderAction::Close)
        .await
        .expect("the close ends nothing");
    drop(live_close);
    let after_live_close = shared.lock_ended_nonces().clone();
    drop(carrier);
    let ended_close = fixture
        .table
        .close_shells_in_folder(&fixture.working_folder, super::FolderAction::Close)
        .await
        .expect("the close ends nothing");
    drop(ended_close);

    assert!(
        is_kept_while_waiting,
        "the record keeps its nonce until it is among the ended"
    );
    assert!(is_kept_at_end, "the ended shell's nonce is among the ended");
    let expected = expected_nonces(carried);
    assert_eq!(after_end, expected);
    assert_eq!(after_live_close, expected);
    assert!(
        shared.lock_ended_nonces().is_empty(),
        "the ended carrier's nonce is kept"
    );
}
