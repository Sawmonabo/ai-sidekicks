use std::path::Path;
use std::time::Duration;

use rstest::rstest;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::restore::SessionRestoreSkipReason;
use sidekicks_platforms::{FILE_CHANGE_TIMES_MAY_MISS_WRITES, real_path};
use sidekicks_provider::port::command_capture::{
    CommandCapture as _, CommandWindowEnd, CommandWindowId as PortWindowId, CommandWindowStart,
};
use sidekicks_std::file::time_precision::COARSEST_TIME_PRECISION;
use sidekicks_workspace::git::process::test_git_runner;

use super::bare_opening;
use super::test_fixture::Fixture;
use crate::checkpoints::restore_cuts::FilesPutBack;
use crate::checkpoints::schema::{CheckpointVersionContent, NotKeptReason};
use crate::checkpoints::shadows::CaptureRoot;
use crate::checkpoints::store::files::read_file_plan;
use crate::checkpoints::store::kept::read_kept_checkpoint;
use crate::checkpoints::store::shadows::{
    Shadow, ShadowContent, ShadowId, insert_current_shadow_statement, link_window_shadow_statement,
};
use crate::checkpoints::store::{CommandWindowId, open_command_window_statement};

/// The size a large file takes in these tests, past the 10 MiB bound.
const LARGE_FILE_BYTES: usize = 11 * 1024 * 1024;

// Killed by copying the stale index blob instead of the shadow, by taking no fresh shadow, and by
// recording a large file whose shadow is unchanged.
#[tokio::test]
async fn a_large_file_a_command_changes_keeps_its_shadow_and_takes_a_fresh_one() {
    let fixture =
        Fixture::with_repository(&[("small.txt", "before"), ("linked.txt", "original")]).await;
    for (name, byte) in [("big.bin", b'a'), ("still.bin", b's')] {
        write_large(&fixture.checkout.join(name), byte);
    }
    // Changing mtime also refreshes ctime. Let both timestamps age past the shadow's precision.
    tokio::time::sleep(COARSEST_TIME_PRECISION).await;
    let window = fixture.open_window().await;
    let first = fixture.shadows_of("big.bin");
    assert_eq!(first.len(), 1, "the open shadows the large file: {first:?}");
    let (first_id, first_clone, _) = first[0].clone();
    write_large(&fixture.checkout.join("big.bin"), b'b');
    std::fs::write(fixture.checkout.join("small.txt"), b"after")
        .expect("the command also changes a small file");
    let linked = fixture.checkout.join("linked.txt");
    let created = fixture.checkout.join("created.txt");
    std::fs::write(&linked, b"changed").expect("the command edits another file");
    std::fs::write(&created, b"created").expect("the command creates a file");
    fixture.windows.command_began(&window, true).await;
    fixture
        .close(
            window.clone(),
            CommandWindowEnd::Exited {
                exit_code: Some(0),
                signal: None,
            },
        )
        .await;

    let version = fixture
        .version_of("big.bin")
        .expect("the change is recorded");
    match &first_clone {
        Some(clone) => {
            let CheckpointVersionContent::Shadow {
                shadow_id,
                line_count,
            } = version.content
            else {
                panic!("the shadow is the copy, not {:?}", version.content);
            };
            assert_eq!(shadow_id.text().as_str(), first_id);
            assert_eq!(line_count, Some(1));
            let kept = std::fs::read(clone).expect("the clone reads");
            assert!(
                kept.iter().all(|&byte| byte == b'a'),
                "the clone keeps the old bytes"
            );
        }
        None => assert_eq!(
            version.content,
            CheckpointVersionContent::NotKept {
                reason: NotKeptReason::TooLarge
            }
        ),
    }
    let shadows = fixture.shadows_of("big.bin");
    let current: Vec<_> = shadows
        .iter()
        .filter(|(_, _, is_current)| *is_current)
        .collect();
    assert_eq!(current.len(), 1, "one fresh shadow: {shadows:?}");
    assert_ne!(current[0].0, first_id);
    if first_clone.is_some() {
        assert!(
            shadows
                .iter()
                .any(|(id, _, is_current)| *id == first_id && !is_current),
            "the first shadow is retired: {shadows:?}"
        );
    }
    assert_eq!(fixture.version_of("still.bin"), None);
    let stable = fixture.shadows_of("still.bin");
    if FILE_CHANGE_TIMES_MAY_MISS_WRITES && stable[0].1.is_none() {
        assert_eq!(fixture.covered(&window), Some(0));
        let next = fixture.open_window().await;
        write_large(&fixture.checkout.join("still.bin"), b't');
        fixture.windows.command_began(&next, true).await;
        fixture
            .close(
                next,
                CommandWindowEnd::Exited {
                    exit_code: Some(0),
                    signal: None,
                },
            )
            .await;
        assert!(matches!(
            fixture
                .version_of("still.bin")
                .map(|version| version.content),
            Some(CheckpointVersionContent::NotKept {
                reason: NotKeptReason::TooLarge
            })
        ));
    }
    let small = fixture
        .version_of("small.txt")
        .expect("the known edit is recorded");
    assert!(matches!(
        small.content,
        CheckpointVersionContent::Copy { .. }
    ));
    let reader = fixture.database.reader();
    let point = read_kept_checkpoint(&reader, fixture.session_id, &fixture.checkpoint_id)
        .expect("the checkpoint reads")
        .expect("a checkpoint");
    let mut plan = read_file_plan(&reader, &point.checkpoint, None).expect("the undo's files read");
    std::fs::hard_link(&linked, fixture.checkout.join("second-link")).expect("a new hard link");
    let checkout = real_path(&fixture.checkout).expect("a real checkout");
    let git = fixture.packing.git().clone();
    let work = fixture.packing.folder_work();
    let data = CaptureRoot::Native(fixture.windows.storage().clone());
    let mut batch = plan
        .clone()
        .preflight(&git, data.clone(), work)
        .await
        .expect("the changed files can be inspected");
    plan.verify_pending(&git, &batch, work)
        .await
        .expect("the checkout is still registered");
    let restored = work
        .run_blocking(move || {
            let failures = plan
                .publish(&git, &data, None, &mut batch, None)
                .expect("the files can be restored");
            batch.outcome(&plan, failures)
        })
        .await
        .expect("the restore worker finishes");
    let FilesPutBack::Restored(outcome) = &restored else {
        panic!("the file restore failed {restored:?}");
    };
    assert!(
        outcome
            .skipped
            .iter()
            .any(|file| file.path == fixture.recorded("linked.txt")
                && file.reason == SessionRestoreSkipReason::HardLink)
    );
    assert_eq!(std::fs::read(&linked).expect("the link reads"), b"changed");
    assert_eq!(
        std::fs::read(checkout.join("small.txt")).expect("the copy reads"),
        b"before"
    );
    assert!(
        !created
            .try_exists()
            .expect("the created path can be checked")
    );
    if first_clone.is_some() {
        assert!(
            std::fs::read(checkout.join("big.bin"))
                .expect("the restored clone reads")
                .iter()
                .all(|&byte| byte == b'a')
        );
    }
}

// Killed by skipping the settle, or by settling a window as covered.
#[tokio::test]
async fn windows_a_stop_left_open_are_settled_uncovered_at_start() {
    let fixture = Fixture::with_repository(&[]).await;
    let window_id = CommandWindowId::mint();
    let shadow = Shadow {
        shadow_id: ShadowId::mint(),
        session_id: fixture.session_id,
        path: fixture.recorded("big.bin"),
        content: ShadowContent::NotKept {
            reason: NotKeptReason::TooLarge,
        },
        facts: None,
        taken_at: jiff::Timestamp::now(),
        time_precision: Duration::from_secs(1),
    };
    fixture
        .log
        .writer
        .write(vec![
            open_command_window_statement(&bare_opening(
                window_id,
                fixture.checkpoint_id.clone(),
                fixture.start(),
            )),
            insert_current_shadow_statement(&shadow),
            link_window_shadow_statement(window_id, shadow.shadow_id),
        ])
        .await
        .expect("the open window is written");

    let settled = fixture
        .windows
        .settle_open_windows()
        .await
        .expect("the open windows settle");

    assert_eq!(settled, 1);
    let window = PortWindowId::new(window_id.text().as_str().to_owned());
    assert_eq!(fixture.covered(&window), Some(0));
    let links: i64 = fixture
        .database
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM checkpoint_window_shadows WHERE window_id = ?1",
            [window.as_str()],
            |row| row.get(0),
        )
        .expect("the links count");
    assert_eq!(links, 0);
}

// Killed by no row, by the tool call dropped, by the window left open, and by a row written with no
// checkpoint.
#[rstest]
#[case::under_the_checkpoint(true)]
#[case::no_checkpoint(false)]
#[tokio::test]
async fn a_command_no_window_covered_is_recorded_uncovered(#[case] has_checkpoint: bool) {
    let fixture = if has_checkpoint {
        Fixture::with_repository(&[]).await
    } else {
        let root = tempfile::tempdir().expect("the test makes its folder");
        let checkout = root.path().join("checkout");
        Fixture::open(root, test_git_runner(), checkout).await
    };
    let tool_call_id = ToolCallId::new("toolu_1".to_owned()).expect("a call id");

    fixture
        .windows
        .record_uncovered_command(CommandWindowStart {
            tool_call_id: Some(tool_call_id.clone()),
            ..fixture.start()
        })
        .await;
    fixture.windows.stop().await;

    let rows: i64 = fixture
        .database
        .reader()
        .query_row("SELECT COUNT(*) FROM checkpoint_commands", [], |row| {
            row.get(0)
        })
        .expect("the windows count");
    assert_eq!(rows, i64::from(has_checkpoint));
    let uncovered = fixture.uncovered();
    let named: Vec<_> = uncovered
        .iter()
        .map(|command| (command.command.as_str(), command.tool_call_id.as_ref()))
        .collect();
    let expected = if has_checkpoint {
        vec![("npm test", Some(&tool_call_id))]
    } else {
        Vec::new()
    };
    assert_eq!(named, expected);
    for command in &uncovered {
        let window = PortWindowId::new(command.window_id.text().as_str().to_owned());
        assert_eq!(fixture.covered(&window), Some(0));
    }
}

// Writes `bytes` copies of `byte` to `path`, a large file's content.
fn write_large(path: &Path, byte: u8) {
    std::fs::write(path, vec![byte; LARGE_FILE_BYTES]).expect("the test writes a large file");
}
