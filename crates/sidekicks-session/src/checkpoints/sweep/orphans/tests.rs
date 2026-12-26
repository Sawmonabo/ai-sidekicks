use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_platforms::{
    VolumeId, create_missing_private_folders, create_new_file, file_facts, read_volume, real_path,
    volume_user_folder_name,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::statement::WriteStatement;
use tokio_util::sync::CancellationToken;

use crate::checkpoints::command_windows::test_fixture::{Fixture, utf8};
use crate::checkpoints::copies::copies_folder;
use crate::checkpoints::schema::{CheckpointVersionContent, CheckpointVersionLeg};
use crate::checkpoints::shadows::large_folder;
use crate::checkpoints::store::shadows::{
    Shadow, ShadowContent, ShadowId, VolumeFolder, VolumeFolderId, insert_current_shadow_statement,
    insert_volume_folder_statement,
};
use crate::checkpoints::store::{CheckpointVersion, insert_version_statement};
use crate::checkpoints::sweep::tests::sweep_over;
use crate::checkpoints::sweep::{CheckpointSweep, CheckpointSweepCounts};
use crate::checkpoints::volume_folders::restored_clone_folder;

// Twice the age past which a file no row names is an orphan.
const TWO_HOURS: Duration = Duration::from_hours(2);

// Kills: a named file removed (a named copy or clone goes), the age ignored (the first walk removes
// one), a place not walked (its unnamed file stays), the temporary kept, and a too-young orphan not
// marked (the second walk, which this session's activity does not bring, keeps every orphan).
#[tokio::test]
async fn a_walk_removes_what_no_row_names_an_hour_on_and_keeps_the_rest() {
    let fixture = Fixture::with_repository(&[]).await;
    let owner = session_storage_folder(&fixture.data_folder, &fixture.session_id);
    let volume_root = tempfile::tempdir().expect("the test makes its folder");
    let volume_root = real_path(volume_root.path()).expect("the folder resolves");
    let volume_id = read_volume(&volume_root)
        .expect("the folder's volume reads")
        .id;
    let volume_folder = volume_root
        .join(volume_user_folder_name().expect("the user folder name reads"))
        .join(fixture.session_id.text().as_str());
    create_missing_private_folders(&volume_folder).expect("the volume folders are private");
    let copies = copies_folder(&owner);
    let large = large_folder(&owner);
    let folder_id = VolumeFolderId::mint();
    let restored = restored_clone_folder(
        &fixture.data_folder,
        &fixture.session_id,
        &volume_id,
        folder_id,
    );
    for folder in [&copies, &large, &restored] {
        create_missing_private_folders(folder).expect("the folder is made");
    }
    let [named_copy, unnamed_copy] = [copy_name('a'), copy_name('b')].map(|name| {
        let copy = copies.join(name);
        fs::write(&copy, "copy").expect("a copy is written");
        copy
    });
    // An interrupted directory stage can also reach a Windows host from a guest.
    let temporary = copies.join(".write-0123456789abcdef.tmp");
    create_missing_private_folders(&temporary).expect("the private stage is made");
    create_new_file(&temporary.join("contents"), 0o600).expect("the stage holds a copy");
    let (large_shadow, named_large) = cloned_shadow(&fixture, &large, "large.bin", None);
    let (volume_shadow, named_on_volume) = cloned_shadow(
        &fixture,
        &volume_folder,
        "volume.bin",
        Some(volume_id.clone()),
    );
    let named_restored = restored.join(volume_shadow.shadow_id.text().as_str());
    fs::write(&named_restored, "restored").expect("a restored clone is written");
    let orphans = [
        unnamed_copy,
        temporary,
        unnamed_clone(&large),
        unnamed_clone(&volume_folder),
        unnamed_clone(&restored),
    ];
    let named = [named_copy, named_large, named_on_volume, named_restored];
    fixture
        .log
        .writer
        .write(vec![
            copy_version(&fixture, &copy_name('a')),
            insert_volume_folder_statement(&VolumeFolder {
                folder_id,
                session_id: fixture.session_id,
                place: None,
                volume_id,
                folder: FilesystemPath::new(utf8(&volume_folder).to_owned())
                    .expect("a recorded folder"),
            }),
            insert_current_shadow_statement(&large_shadow),
            insert_current_shadow_statement(&volume_shadow),
        ])
        .await
        .expect("the rows are written");
    let (sweep, clock) = sweep_over(&fixture);

    let now = walk_at(&sweep, &clock, SystemTime::now()).await;

    assert_eq!(now.entries_removed, 0);
    for file in orphans.iter().chain(&named) {
        assert!(file.exists(), "{} stays within the hour", file.display());
    }
    assert!(
        lock(&sweep.orphan_walks.memory)
            .walk_again
            .contains(&fixture.session_id),
        "a session with a young orphan is walked again"
    );

    let later = walk_at(&sweep, &clock, SystemTime::now() + TWO_HOURS).await;

    for orphan in &orphans {
        assert!(!orphan.exists(), "{} goes an hour on", orphan.display());
    }
    for file in &named {
        assert!(file.exists(), "{} a row names stays", file.display());
    }
    assert_eq!(
        (later.sessions_walked, later.entries_removed),
        (1, 5),
        "the five orphans go"
    );
}

// Kills: the names not read again under the lock, which removes a copy an edit named between the
// walk's listing and its lock: a lost file version.
#[tokio::test]
async fn a_copy_named_between_the_listing_and_the_lock_is_kept() {
    let fixture = Fixture::with_repository(&[]).await;
    let copies = copies_folder(&session_storage_folder(
        &fixture.data_folder,
        &fixture.session_id,
    ));
    fs::create_dir_all(&copies).expect("the copies folder is made");
    let name = copy_name('e');
    let copy = copies.join(&name);
    fs::write(&copy, "copy").expect("the copy is written");
    let (sweep, clock) = sweep_over(&fixture);
    let paused = sweep.orphan_walks.lock_pause.arm();
    let named_meanwhile = async {
        paused.reached.await.expect("the walk reaches its lock");
        fixture
            .log
            .writer
            .write(vec![copy_version(&fixture, &name)])
            .await
            .expect("the copy's row is written");
        paused.release.send(()).expect("the walk waits at its lock");
    };

    let (counts, ()) = tokio::join!(
        walk_at(&sweep, &clock, SystemTime::now() + TWO_HOURS),
        named_meanwhile
    );

    assert!(copy.exists(), "the copy named while the walk waited stays");
    assert_eq!(counts.entries_removed, 0);
}

// One orphans walk with the sweep's clock at `now`.
async fn walk_at(
    sweep: &CheckpointSweep,
    clock: &TestWallClock,
    now: SystemTime,
) -> CheckpointSweepCounts {
    clock.set_now(now);
    let mut counts = CheckpointSweepCounts::default();
    sweep
        .walk_orphans(&CancellationToken::new(), &mut counts)
        .await
        .expect("the walk reads");
    counts
}

// A copy's name: 64 lowercase hex digits of `digit`.
fn copy_name(digit: char) -> String {
    digit.to_string().repeat(64)
}

// The edit version of the fixture's checkpoint that names the copy `name`.
fn copy_version(fixture: &Fixture, name: &str) -> WriteStatement {
    let checkout = real_path(&fixture.checkout).expect("the checkout's real path reads");
    insert_version_statement(
        &fixture.checkpoint_id,
        &CheckpointVersion {
            path: fixture.recorded(&format!("{name}.txt")),
            leg: CheckpointVersionLeg::Edit,
            content: CheckpointVersionContent::Copy {
                line_count: 1,
                hash: Sha256Hex::new(name.to_owned()).expect("a copy's hash"),
                mode: 0o644,
            },
            parent_real_path: FilesystemPath::new(utf8(&checkout).to_owned())
                .expect("a recorded folder"),
            window_id: None,
            tool_call_id: None,
        },
    )
}

// A shadow of the fixture's session whose clone, written into `folder`, a row of `relative` names.
fn cloned_shadow(
    fixture: &Fixture,
    folder: &Path,
    relative: &str,
    volume_id: Option<VolumeId>,
) -> (Shadow, PathBuf) {
    let shadow_id = ShadowId::mint();
    let clone = folder.join(shadow_id.text().as_str());
    fs::write(&clone, "clone").expect("a clone is written");
    let shadow = Shadow {
        shadow_id,
        session_id: fixture.session_id,
        path: fixture.recorded(relative),
        content: ShadowContent::Cloned {
            clone_path: FilesystemPath::new(utf8(&clone).to_owned()).expect("a clone path"),
            volume_id,
        },
        facts: Some(file_facts(&clone).expect("the clone's facts are read")),
        taken_at: jiff::Timestamp::now(),
        time_precision: Duration::from_secs(1),
    };
    (shadow, clone)
}

// A file in `folder` named as an unnamed clone.
fn unnamed_clone(folder: &Path) -> PathBuf {
    let clone = folder.join(ShadowId::mint().text().as_str());
    fs::write(&clone, "orphan").expect("an orphan is written");
    clone
}
