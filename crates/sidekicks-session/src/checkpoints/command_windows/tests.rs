use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::bare_opening;
use super::test_fixture::Fixture;
use crate::checkpoints::schema::{CheckpointVersionContent, NotKeptReason};
use crate::checkpoints::store::shadows::{
    Shadow, ShadowContent, ShadowId, insert_current_shadow_statement, link_window_shadow_statement,
};
use crate::checkpoints::store::{CommandWindowId, open_command_window_statement};
use rstest::rstest;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_provider::port::command_capture::{
    CommandCapture as _, CommandWindowEnd, CommandWindowId as PortWindowId, CommandWindowStart,
};
use sidekicks_workspace::git::process::test_git_runner;

/// The size a large file takes in these tests, past the 10 MiB bound.
const LARGE_FILE_BYTES: usize = 11 * 1024 * 1024;

// Writes `bytes` copies of `byte` to `path`, a large file's content.
fn write_large(path: &Path, byte: u8) {
    std::fs::write(path, vec![byte; LARGE_FILE_BYTES]).expect("the test writes a large file");
}

// Sets `path`'s modified time two seconds back, so a shadow taken now does not read the file the
// test just wrote as racy.
fn backdate(path: &Path) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("the file opens")
        .set_modified(SystemTime::now() - Duration::from_secs(2))
        .expect("the file's modified time is set");
}

// Killed by copying the stale index blob instead of the shadow, by taking no fresh shadow, and by
// recording a large file whose shadow is unchanged.
#[tokio::test]
async fn a_large_file_a_command_changes_keeps_its_shadow_and_takes_a_fresh_one() {
    let fixture = Fixture::with_repository(&[]).await;
    for (name, byte) in [("big.bin", b'a'), ("still.bin", b's')] {
        write_large(&fixture.checkout.join(name), byte);
        backdate(&fixture.checkout.join(name));
    }
    let window = fixture.open_window().await;
    let first = fixture.shadows_of("big.bin");
    assert_eq!(first.len(), 1, "the open shadows the large file: {first:?}");
    let (first_id, first_clone, _) = first[0].clone();
    write_large(&fixture.checkout.join("big.bin"), b'b');
    fixture.windows.command_began(&window, true).await;
    fixture
        .close(
            window,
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
            let CheckpointVersionContent::Shadow { shadow_id } = version.content else {
                panic!("the shadow is the copy, not {:?}", version.content);
            };
            assert_eq!(shadow_id.text().as_str(), first_id);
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
