use std::ffi::OsString;
use std::future::ready;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::envelope::SourcePosition;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::turn_attribution::TURN_END_EVENT_TYPES;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::events::log_service::test_fixture::{TestLog, open_log};
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_workspace::git::process::test_repository::make_test_repository;
use sidekicks_workspace::git::process::{GitCall, GitRunner, test_git_runner};
use sidekicks_workspace::git::turn_snapshot::capture::GitFloorReports;
use sidekicks_workspace::git::turn_snapshot::diagnostics::CaptureStep;
use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use sidekicks_workspace::git::turn_snapshot::service::TurnSnapshotService;
use sidekicks_workspace::git::turn_snapshot::service::prune::TURN_SNAPSHOT_PRUNE_STATEMENT_CAPACITY;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutIdentity;
use sidekicks_workspace::git::worktree::test_rows::{RunContextRow, insert_worktree_rows};
use sidekicks_workspace::repo::mount::reattach::moved_captures::ProjectMove;
use sidekicks_workspace::test_rows::workspace_mount_id;
use tempfile::TempDir;

use super::{TURN_CAPTURE_STATEMENT_CAPACITY, TurnCapture, TurnCapturing};
use crate::checkpoints::schema::{UncapturedTurnCause, schema_parts};
use crate::checkpoints::store::newest_checkpoint;
use crate::checkpoints::store::relocation::CHECKPOINT_RELOCATION;
use crate::checkpoints::store::uncovered::{UncapturedTurnEnd, UncoveredWork, uncovered_work};
use crate::run::engine::RunEngine;
use crate::run::engine::test_fixture::{insert_run, test_engine};
use crate::run::engine::undo::RunCut;
use crate::run::state_change::RunWriteCompanions;

// Killed by a capture that numbers a turn by its turn number or by where the run stands when the
// end lands, rather than where the log stood just past the turn's own start, and by one that keeps
// the epoch in memory, which a capture built after the rollback does not hold: turn 2 ends after
// turn 3 started, so where the run stands at the end is epoch 1's second turn.
#[tokio::test]
async fn a_late_end_after_a_rollback_and_a_restart_lands_where_its_turn_started() {
    let fixture = Fixture::new().await;
    let capturing = fixture.capture().start(&fixture.log.followers, ready(()));
    fixture.start_turn(fixture.run_id).await;
    fixture.end_turn(fixture.run_id, 1).await;
    stop(capturing).await;
    let cut = RunCut {
        run_id: fixture.run_id,
        target_position: SourcePosition(SafeInt::ZERO),
    };
    let hold = SESSION_APPEND_LOCK.acquire(fixture.session_id).await;
    fixture
        .engine
        .roll_back(cut, Vec::new(), RunWriteCompanions::default(), &hold)
        .await
        .expect("the rollback is written");
    drop(hold);
    fixture.start_turn(fixture.run_id).await;
    fixture.start_turn(fixture.run_id).await;

    let capturing = fixture.capture().start(&fixture.log.followers, ready(()));
    fixture.end_turn(fixture.run_id, 2).await;
    stop(capturing).await;

    assert_eq!(
        fixture.snapshot_refs().await,
        vec![fixture.snapshot_ref(0, 1), fixture.snapshot_ref(1, 1)]
    );
}

// Killed by a failed capture that records nothing, one recorded under no checkpoint the undo
// reaches or without its step, one that records a captured end too, a start that records no turn
// end the last run left with neither a snapshot nor a row, one that records a captured one, one
// that records nothing, or the turn end stopped, where git cannot open the capture folder, one
// that leaves an unchecked row once the ref is there, and one that moves no run's mark past the
// turn ends a row records: the first capture ends with no mark written, as a crash leaves it, and
// a start runs while a file stands where the capture folder was; with it back, the run's checkout
// stops being the top level of its tree, so turn 2's capture fails its first check, turn 3 ends
// while no capture follows, and the last start finds the run's mark gone, as a crash before its
// write leaves it.
#[tokio::test]
async fn a_turn_end_whose_capture_fails_is_named_by_the_dry_run_and_a_captured_one_is_not() {
    let fixture = Fixture::new().await;
    let capturing = fixture.capture().start(&fixture.log.followers, ready(()));
    fixture.start_turn(fixture.run_id).await;
    let point = newest_checkpoint(&fixture.database.reader(), fixture.session_id)
        .expect("the checkpoint reads")
        .expect("the turn's start kept a checkpoint")
        .checkpoint;
    let turn_end = |turn_number, cause, failed_step| {
        UncoveredWork::TurnEnd(UncapturedTurnEnd {
            run_id: fixture.run_id,
            turn_number: SafeInt::new(turn_number).expect("a turn number"),
            cause,
            failed_step,
            left_in: None,
        })
    };
    fixture.end_turn(fixture.run_id, 1).await;
    capturing.stop_capturing().await;
    drop(capturing);

    let capture_folder = fixture.capture_folder();
    let aside = session_storage_folder(&fixture.data_folder, &fixture.session_id).join("aside");
    std::fs::rename(&capture_folder, &aside).expect("the test moves the capture folder aside");
    std::fs::write(&capture_folder, "").expect("a file stands where the capture folder was");
    let capture = fixture.capture();
    let capturing = capture.start(&fixture.log.followers, ready(()));
    let last_run = capture
        .wait_for_last_run()
        .await
        .expect("the start lists the turn ends");
    stop(capturing).await;
    let reader = fixture.database.reader();
    assert_eq!(
        uncovered_work(&reader, last_run, fixture.session_id, &point, &[])
            .expect("the dry run reads"),
        vec![turn_end(1, UncapturedTurnCause::CaptureUnchecked, None)]
    );
    std::fs::remove_file(&capture_folder).expect("the test removes the file");
    std::fs::rename(&aside, &capture_folder).expect("the test moves the capture folder back");
    fixture
        .database
        .reader()
        .execute(
            "UPDATE run_execution_contexts SET checkout_root = execution_root WHERE run_id = ?1",
            [fixture.run_id.to_string()],
        )
        .expect("the test moves the recorded checkout to the nested folder");

    let capture = fixture.capture();
    let capturing = capture.start(&fixture.log.followers, ready(()));
    capture
        .wait_for_last_run()
        .await
        .expect("the start lists the turn ends");
    fixture.start_turn(fixture.run_id).await;
    fixture.end_turn(fixture.run_id, 2).await;
    stop(capturing).await;
    fixture.start_turn(fixture.run_id).await;
    fixture.end_turn(fixture.run_id, 3).await;
    let capture = fixture.capture();
    let capturing = capture.start(&fixture.log.followers, ready(()));
    capture
        .wait_for_last_run()
        .await
        .expect("the start lists the turn ends");
    stop(capturing).await;
    let settled_through = fixture.turn_end_mark();
    assert!(settled_through.is_some(), "the start wrote the run's mark");
    fixture
        .database
        .reader()
        .execute(
            "DELETE FROM checkpoint_turn_end_marks WHERE run_id = ?1",
            [fixture.run_id.to_string()],
        )
        .expect("the test drops the run's mark");
    let capture = fixture.capture();
    let capturing = capture.start(&fixture.log.followers, ready(()));
    let last_run = capture
        .wait_for_last_run()
        .await
        .expect("the start lists the turn ends");
    stop(capturing).await;
    assert_eq!(fixture.turn_end_mark(), settled_through);

    assert_eq!(
        fixture.snapshot_refs().await,
        vec![fixture.snapshot_ref(0, 1)]
    );
    let uncovered = uncovered_work(&reader, last_run, fixture.session_id, &point, &[])
        .expect("the dry run reads");
    assert_eq!(
        uncovered,
        vec![
            turn_end(
                2,
                UncapturedTurnCause::StepFailed,
                Some(CaptureStep::VerifyCheckoutRoot)
            ),
            turn_end(3, UncapturedTurnCause::ServiceStopped, None),
        ]
    );

    let old = fixture.root.path().join("repository");
    let moved = old.with_file_name("moved");
    for (from, to) in [(&old, Some(moved.as_path())), (&moved, None), (&old, None)] {
        fixture
            .log
            .writer
            .write((CHECKPOINT_RELOCATION.statements)(&ProjectMove {
                place: None,
                lineage_id: workspace_mount_id(),
                from,
                to,
                at: &WireInstant::now(),
                left_sessions: None,
            }))
            .await
            .expect("the move commits");
    }
    let mut expected = uncovered;
    expected.insert(
        0,
        UncoveredWork::TurnEnd(UncapturedTurnEnd {
            run_id: fixture.run_id,
            turn_number: SafeInt::new(1).expect("the first turn"),
            cause: UncapturedTurnCause::LeftBehind,
            failed_step: None,
            left_in: Some(FilesystemPath::new(utf8(&moved).to_owned()).expect("the path fits")),
        }),
    );
    assert_eq!(
        uncovered_work(&reader, last_run, fixture.session_id, &point, &[])
            .expect("the dry run reads"),
        expected,
        "the first failed move names the old folder only for the captured turn"
    );
}

// Killed by a start whose pass fails on one turn end that does not read, one that panics on an
// instant past the last one jiff holds, and one that moves the run's mark past either: turn 1's
// end lies past that instant, turn 2's is no instant at all, turn 3's reads, and none had a
// capture, so settling turn 3 would move the mark past the two damaged ones.
#[tokio::test]
async fn a_damaged_turn_end_fails_no_start_and_holds_its_runs_mark() {
    let fixture = Fixture::new().await;
    for turn_number in 1..=3 {
        fixture.start_turn(fixture.run_id).await;
        fixture.end_turn(fixture.run_id, turn_number).await;
    }
    let damage = format!(
        "UPDATE session_events SET occurred_at = ?1
          WHERE run_id = ?2 AND turn_number = ?3 AND type IN ({})",
        sql_list_of(TURN_END_EVENT_TYPES)
    );
    for (occurred_at, turn_number) in [("9999-12-31T00:00:00.000Z", 1), ("not an instant", 2)] {
        let changed = fixture
            .database
            .reader()
            .execute(
                &damage,
                rusqlite::params![occurred_at, fixture.run_id.to_string(), turn_number],
            )
            .expect("the test damages the turn end");
        assert_eq!(changed, 1, "turn {turn_number}'s end is damaged");
    }

    let capture = fixture.capture();
    let capturing = capture.start(&fixture.log.followers, ready(()));
    tokio::time::timeout(Duration::from_secs(60), capture.wait_for_last_run())
        .await
        .expect("the start's pass ends")
        .expect("the start lists the turn ends that read");
    stop(capturing).await;

    assert_eq!(fixture.turn_end_mark(), None);
}

// Stops `capturing` as the daemon's stop does: the captures first, then their cut and the runs'
// marks, then the follow as it is dropped.
async fn stop(capturing: TurnCapturing) {
    capturing.stop_capturing().await;
    capturing.finish().await.settle().await;
}

/// A run of its own session in a repository whose execution root is a folder below its checkout,
/// with a top-level file and one in that folder, the engine that writes its turns and the
/// snapshot service a capture records through.
struct Fixture {
    database: TestDatabase,
    log: TestLog,
    engine: Arc<RunEngine>,
    git: GitRunner,
    snapshots: Arc<TurnSnapshotService>,
    session_id: SessionId,
    run_id: RunId,
    data_folder: PathBuf,
    root: TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("the test makes its folder");
        let database = TestDatabase::new(schema_parts());
        let log = open_log(&database, None).await;
        let engine = test_engine(&database, Arc::clone(&log.service), root.path());
        let git = test_git_runner();
        let repository = make_test_repository(&git, root.path(), "repository").await;
        std::fs::create_dir(repository.join("pkg")).expect("the test makes the nested folder");
        std::fs::write(repository.join("notes.txt"), "a note\n").expect("the file is written");
        std::fs::write(repository.join("pkg").join("main.rs"), "fn main() {}\n")
            .expect("the nested file is written");
        let session_id = minted_session_id();
        sidekicks_store::database::schema::session_directory::insert_session_row(
            &database.reader(),
            session_id.text().as_str(),
            None,
            None,
        );
        let run_id = minted_run_id();
        insert_run(&database, session_id, run_id, "running");
        let rows = database.reader();
        insert_worktree_rows(&rows);
        let run_key = run_id.to_string();
        let execution_root = repository.join("pkg");
        let git_common_dir = repository.join(".git");
        let identity = CheckoutIdentity::sample(
            &git,
            None,
            &execution_root,
            &repository,
            Some(&git_common_dir),
        )
        .await
        .expect("the checkout is observed");
        RunContextRow {
            checkout_identity: &identity.text(),
            run_id: &run_key,
            execution_root: utf8(&execution_root),
            checkout_root: Some(utf8(&repository)),
            git_common_dir: Some(utf8(&git_common_dir)),
            ..RunContextRow::BOUND_ROOT
        }
        .insert(&rows)
        .expect("the test stores the run's context");
        let floor_reports = Arc::new(GitFloorReports::default());
        let snapshots = Arc::new(TurnSnapshotService::new(
            git.clone(),
            Arc::new(DatabaseReadPool::new(
                database.path(),
                TURN_SNAPSHOT_PRUNE_STATEMENT_CAPACITY,
            )),
            Arc::new(KeyedLock::new()),
            Arc::new(CapturePacking::new(git.clone(), Arc::clone(&floor_reports))),
            floor_reports,
        ));
        Self {
            data_folder: root.path().join("data"),
            database,
            log,
            engine,
            git,
            snapshots,
            session_id,
            run_id,
            root,
        }
    }

    // A capture over the fixture's database, as a daemon's start builds one.
    fn capture(&self) -> Arc<TurnCapture> {
        Arc::new(TurnCapture::new(
            Arc::new(DatabaseReadPool::new(
                self.database.path(),
                TURN_CAPTURE_STATEMENT_CAPACITY + 1, // The session state, shared in the daemon.
            )),
            Arc::new(|_: &SessionId| None),
            Arc::clone(&self.snapshots),
            Arc::clone(&self.log.writer),
            self.data_folder.clone(),
        ))
    }

    async fn start_turn(&self, run_id: RunId) {
        self.engine
            .start_turn(run_id, None, None, None, None)
            .await
            .expect("the turn's start is written")
            .expect("the run is live");
    }

    async fn end_turn(&self, run_id: RunId, turn_number: u64) {
        let turn_number = SafeInt::new(turn_number).expect("the test's turns are safe integers");
        let written = self
            .engine
            .record_turn_end(
                run_id,
                ProviderTurnEnd {
                    turn_number,
                    outcome: TurnOutcome::Completed,
                },
            )
            .await
            .expect("the turn's end is written")
            .log_resend_failure(run_id);
        assert!(written, "the turn's end is no duplicate");
    }

    // The session's one capture folder, which a capture made.
    fn capture_folder(&self) -> PathBuf {
        let captures = session_storage_folder(&self.data_folder, &self.session_id).join("captures");
        let mut folders = std::fs::read_dir(&captures)
            .expect("a capture made the session's capture folder")
            .map(|entry| entry.expect("the entry reads").path())
            .collect::<Vec<_>>();
        assert_eq!(folders.len(), 1, "one repository was captured: {folders:?}");
        folders.remove(0)
    }

    // What git printed for `arguments` against the session's capture folder.
    async fn read_captures(&self, arguments: &[&str]) -> String {
        let call = GitCall::read(
            [OsString::from("--git-dir"), self.capture_folder().into()]
                .into_iter()
                .chain(arguments.iter().map(OsString::from)),
        );
        let output = self
            .git
            .run(None, call)
            .await
            .expect("git reads the captures");
        String::from_utf8(output.stdout).expect("git answers in UTF-8")
    }

    // The run's snapshot refs, in name order.
    async fn snapshot_refs(&self) -> Vec<String> {
        let prefix = format!("refs/sidekicks/runs/{}/", self.run_id);
        let listing = self
            .read_captures(&["for-each-ref", "--format=%(refname)", prefix.as_str()])
            .await;
        listing.lines().map(str::to_owned).collect()
    }

    fn snapshot_ref(&self, epoch: u64, turn: u64) -> String {
        format!(
            "refs/sidekicks/runs/{}/epoch-{epoch}/turn-{turn}",
            self.run_id
        )
    }

    // The sequence the run's turn ends are settled through, as its mark keeps it.
    fn turn_end_mark(&self) -> Option<i64> {
        self.database
            .reader()
            .query_row(
                "SELECT settled_through FROM checkpoint_turn_end_marks WHERE run_id = ?1",
                [self.run_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .expect("the run's mark reads")
    }
}

fn minted_session_id() -> SessionId {
    SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id")
}

fn minted_run_id() -> RunId {
    RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id")
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("the temporary folder's path is UTF-8")
}
