use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use serde_json::json;
use sidekicks_contracts::daemon::backup::{BackupLastRun, read_backup_manifest};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::stream::feed::{CreditGate, Feed as _};
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_platforms::{WallClockTimer, check_private_run_folder};
use sidekicks_std::file::manifest::manifest_reader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::{JobCondition, Scheduler};
use sidekicks_store::backup_mirror::MirrorRoot;
use sidekicks_store::data_folder::data_folder;
use sidekicks_store::data_folder::lock::DataFolderAccess;
use sidekicks_store::data_folder::transfer::MoveMarker;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::wal_truncation::WriteAheadLogTruncation;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::events::log_service::test_fixture::{TestLog, open_log};
use sidekicks_workspace::git::process::test_git_runner;
use sidekicks_workspace::git::turn_snapshot::capture::GitFloorReports;
use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use tempfile::TempDir;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{
    BACKUP_STATEMENT_CAPACITY, BackupDeps, BackupManifestFacts, BackupTrigger, Backups,
    MirrorRootsReader,
};
use crate::daemon::backup::git_folders::BackupGitFolders;
use crate::daemon::machine_settings::file::{MachineSettingsFile, machine_settings_file_path};
use crate::daemon::schema::schema_parts;

/// The service's backups over the test's `database` and `log`, under the home folder
/// `home_folder`, the mirror keeping what `read_mirror_roots` lists and copying git folders as the
/// daemon does over a packing of its own, on a computer named `Studio`.
pub(crate) fn test_backups(
    database: &TestDatabase,
    log: &TestLog,
    home_folder: PathBuf,
    read_mirror_roots: MirrorRootsReader,
) -> Arc<Backups> {
    database
        .reader()
        .execute(
            "INSERT INTO local_machine (singleton, machine_id, owner_user_id, name, minted_at)
             VALUES (1, ?1, ?2, 'Studio', '2026-01-01T00:00:00.000Z')",
            [mint_uuid_v7().to_string(), mint_uuid_v7().to_string()],
        )
        .expect("the test writes this machine's row");
    let data = data_folder(&home_folder);
    fs::create_dir_all(&data).expect("the test creates the data folder");
    Backups::new(BackupDeps {
        move_marker: MoveMarker::new(DataFolderAccess::for_test(&data)),
        spawner: test_git_runner().spawner().clone(),
        writer: Arc::clone(&log.writer),
        event_log: Arc::clone(&log.service),
        reads: Arc::new(DatabaseReadPool::new(
            database.path(),
            BACKUP_STATEMENT_CAPACITY,
        )),
        truncation: Arc::new(WriteAheadLogTruncation::new(Arc::clone(&log.writer))),
        settings: Arc::new(MachineSettingsFile::new(machine_settings_file_path(
            &home_folder,
        ))),
        home_folder,
        read_mirror_roots,
        git_folders: Arc::new(BackupGitFolders::new(
            Arc::new(CapturePacking::new(
                test_git_runner(),
                Arc::new(GitFloorReports::default()),
            )),
            test_git_runner(),
            Handle::current(),
        )),
        manifest_facts: BackupManifestFacts {
            app_version: serde_json::from_value(json!("0.1.0")).expect("a version reads"),
            service_version: serde_json::from_value(json!("0.1.0")).expect("a version reads"),
        },
    })
}

// A run whose mirror fails after the database is copied records why and keeps every backup there
// is, its own unfinished one removed; the next run writes a backup that passes SQLite's check,
// mirrors a place found under the home folder, prunes what no day or week keeps and a folder a
// cut-short run left, never a folder of the person's own, and records its completion as the last
// run; the backup's folder and the mirror's are owner-only, though the backups folder was made
// with the default mode. Its manifest names the computer as this machine's row names it at the run,
// renamed since the first. Killed by pruning before the run succeeds, by a failed run's folder
// left behind, by a manifest-less folder kept, by a folder pruned whatever its name, by the
// backup's folder or the mirror's made with the default mode, and by the name read once at start.
#[tokio::test]
async fn a_failed_run_prunes_nothing_and_the_next_one_prunes_after_it_succeeds() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = TempDir::new().expect("a scratch folder");
    let backups_folder = data_folder(home.path()).join("backups");
    // All of this sparse history is outside the daily and weekly windows.
    for day in 5..=13 {
        write_older_backup(&backups_folder, &format!("2020-10-{day:02}T12:00:00.000Z"));
    }
    let kept_file = home.path().join("agent-memory.md");
    fs::write(&kept_file, b"learned").expect("written");
    let is_mirror_readable = Arc::new(AtomicBool::new(false));
    let readable = Arc::clone(&is_mirror_readable);
    let read_mirror_roots: MirrorRootsReader = Arc::new(move |_| {
        let roots = if readable.load(Ordering::SeqCst) {
            Ok(vec![
                MirrorRoot::new("agent-memory".to_owned(), Path::new("agent-memory.md"))
                    .expect("a root"),
            ])
        } else {
            Err(io::Error::other("the kept files did not list"))
        };
        async move { roots }.boxed()
    });
    let backups = test_backups(
        &database,
        &log,
        home.path().to_path_buf(),
        read_mirror_roots,
    );
    // A run a crash cut short left a folder named as a run names one, with no manifest; a folder
    // of the person's own beside the backups is no backup.
    let unfinished = backups_folder.join("0192a4b0-7c3e-7d4f-8a5b-6c7d8e9f0a1b");
    super::publication::create_backup_folder(&unfinished).expect("the unfinished folder is made");
    let own_folder = backups_folder.join("0192a4b0-7c3e-7d4f-8a5b-6c7d8e9f0a1c");
    fs::create_dir_all(&own_folder).expect("the person's folder is made");
    let photo = own_folder.join("photo.jpg");
    fs::write(&photo, b"original").expect("the person's photo is saved");
    let older = backup_folders(&backups_folder);
    let stop = CancellationToken::new();

    backups
        .run(BackupTrigger::Now, &stop)
        .await
        .expect("the failed run is recorded");

    assert_eq!(backup_folders(&backups_folder), older);
    assert!(unfinished.exists());
    assert!(matches!(
        backups.read_last_run().await.expect("the last run reads"),
        Some(BackupLastRun::Failed { message, .. })
            if message.as_str().contains("could not be listed")
    ));

    is_mirror_readable.store(true, Ordering::SeqCst);
    database
        .reader()
        .execute("UPDATE local_machine SET name = 'Studio Mac'", [])
        .expect("the test renames this machine");
    backups
        .run(BackupTrigger::Now, &stop)
        .await
        .expect("the run is recorded");

    // No old snapshot survives just because an intervening week was empty.
    let remaining = backup_folders(&backups_folder);
    let written = remaining
        .iter()
        .find(|folder| !older.contains(folder))
        .expect("the run wrote a backup")
        .clone();
    let mut expected = vec![own_folder, written.clone()];
    expected.sort();
    assert_eq!(remaining, expected);
    assert_eq!(fs::read(photo).expect("the photo remains"), b"original");
    let copy = rusqlite::Connection::open(written.join("daemon.db")).expect("the copy opens");
    let check: String = copy
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("the copy is checked");
    assert_eq!(check, "ok");
    assert_eq!(
        fs::read(backups_folder.join("mirror/agent-memory")).expect("the kept file is mirrored"),
        b"learned"
    );
    let manifest = read_backup_manifest(&written, manifest_reader(None))
        .expect("the manifest reads")
        .expect("the backup has a manifest");
    assert_eq!(manifest.computer_name.as_str(), "Studio Mac");
    check_private_run_folder(&written).expect("the backup's folder is owner-only");
    check_private_run_folder(&backups_folder.join("mirror")).expect("the mirror is owner-only");
    assert!(matches!(
        backups.read_last_run().await.expect("the last run reads"),
        Some(BackupLastRun::Completed { backup_id, .. }) if backup_id == manifest.backup_id
    ));
}

// A run stopped while its copy waits on the writer ends only once the writer's thread answers,
// then removes its folder, so no backup's folder is left and nothing is recorded. Killed by the
// copy dropped at the stop, which ends the run while the thread may still step into its folder.
#[tokio::test]
async fn a_stopped_run_waits_for_its_copy_and_leaves_no_folder() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = TempDir::new().expect("a scratch folder");
    let backups_folder = data_folder(home.path()).join("backups");
    let read_mirror_roots: MirrorRootsReader = Arc::new(|_| async { Ok(Vec::new()) }.boxed());
    let backups = test_backups(
        &database,
        &log,
        home.path().to_path_buf(),
        read_mirror_roots,
    );
    let (held, is_held) = oneshot::channel();
    let (release, released) = oneshot::channel::<()>();
    let writer = Arc::clone(&log.writer);
    let hold = tokio::spawn(async move {
        writer
            .hold_while(|| async move {
                held.send(()).expect("the test waits for the hold");
                released.await.expect("the test lets the hold go");
            })
            .await;
    });
    is_held.await.expect("the writer holds its writes");
    let stop = CancellationToken::new();
    let mut run = Box::pin(backups.run(BackupTrigger::Now, &stop));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut run)
            .await
            .is_err(),
        "the copy waits out the hold"
    );

    stop.cancel();

    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut run)
            .await
            .is_err(),
        "the stopped run waits for its copy's answer"
    );
    release.send(()).expect("the hold waits");
    let ran = run.await.expect("the stopped run ends cleanly");
    assert!(ran.is_none());
    hold.await.expect("the hold ends");
    assert_eq!(backup_folders(&backups_folder), Vec::<PathBuf>::new());
    assert!(
        backups
            .read_last_run()
            .await
            .expect("the last run reads")
            .is_none()
    );
}

// With automatic backups off and the scheduler busy, a manual request still
// makes the queued daily run copy once and release its pending slot.
#[tokio::test]
async fn a_back_up_now_that_joins_a_daily_run_makes_it_copy() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = TempDir::new().expect("a scratch folder");
    let backups_folder = data_folder(home.path()).join("backups");
    let read_mirror_roots: MirrorRootsReader = Arc::new(|_| async { Ok(Vec::new()) }.boxed());
    let backups = test_backups(
        &database,
        &log,
        home.path().to_path_buf(),
        read_mirror_roots,
    );
    let (_busy_owner, busy) = tokio::sync::watch::channel(1);
    let scheduler = Arc::new(Scheduler::start(
        Arc::new(WallClockTimer::new().expect("the test arms a wall clock")),
        None,
        busy,
    ));
    let mut runs = LatestValueFeed::open(|outlet| std::future::ready(Ok(backups.follow(outlet))))
        .await
        .expect("the backup feed opens");
    let gate = CreditGate::with_credit(1);
    runs.next(&gate)
        .await
        .expect("the feed attaches")
        .expect("initial value");
    let now = SystemTime::now();
    backups.arm_daily(&scheduler, now, now + Duration::from_hours(1));
    backups
        .request(&scheduler, BackupTrigger::Daily)
        .expect("daily run queued");
    // A second zero-delay timer runs after the due backup has been parked.
    let (taken, parked) = oneshot::channel();
    let mut taken = Some(taken);
    scheduler
        .schedule(
            "wait for parking",
            JobCondition::Always,
            Duration::ZERO,
            move |_| {
                taken
                    .take()
                    .expect("one timer")
                    .send(())
                    .expect("the test waits");
                async { Ok(()) }.boxed()
            },
        )
        .expect("the timer is scheduled");
    parked.await.expect("the first job was taken");
    assert!(lock(&backups.requests).pending.is_some());
    backups
        .request(&scheduler, BackupTrigger::Now)
        .expect("the press joins the daily run");
    tokio::time::timeout(Duration::from_secs(10), runs.next(&gate))
        .await
        .expect("the manual backup bypasses the idle wait")
        .expect("the backup feed remains open")
        .expect("the run is recorded");
    scheduler
        .stop(tokio::time::Instant::now() + Duration::from_secs(10))
        .await
        .expect("the backup job finishes");

    assert_eq!(backup_folders(&backups_folder).len(), 1);
    assert!(lock(&backups.requests).pending.is_none());
    let completed: u64 = database
        .reader()
        .query_row(
            "SELECT COUNT(*) FROM session_events WHERE type = ?1",
            [SessionEventType::DaemonBackupCompleted.as_str()],
            |row| row.get(0),
        )
        .expect("completed runs read");
    assert_eq!(completed, 1);
}

// Writes an older backup taken at `taken_at` into `folder`.
fn write_older_backup(folder: &Path, taken_at: &str) {
    let id = mint_uuid_v7().to_string();
    let backup = folder.join(&id);
    fs::create_dir_all(folder).expect("the backups folder is made");
    super::publication::create_backup_folder(&backup).expect("the backup's folder is made");
    fs::write(backup.join("daemon.db"), b"an older copy").expect("written");
    fs::write(
        backup.join("home.json"),
        serde_json::to_vec(folder).expect("the home path serializes"),
    )
    .expect("the original home is recorded");
    let manifest = json!({
        "backupId": id,
        "takenAt": taken_at,
        "appVersion": "0.1.0",
        "serviceVersion": "0.1.0",
        "totalBytes": 13,
        "computerName": "Studio",
    });
    fs::write(
        backup.join("manifest.json"),
        serde_json::to_vec(&manifest).expect("a manifest writes"),
    )
    .expect("written");
}

fn backup_folders(folder: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = fs::read_dir(folder)
        .expect("the backups folder lists")
        .map(|entry| entry.expect("an entry lists").path())
        .filter(|path| path.is_dir() && path.file_name().is_some_and(|name| name != "mirror"))
        .collect();
    folders.sort();
    folders
}
