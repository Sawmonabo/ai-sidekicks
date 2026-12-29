use std::collections::HashSet;
use std::fs;
use std::future::ready;
use std::path::{Path, PathBuf};

use serde_json::json;
use sidekicks_contracts::daemon::backup::BackupKeptDistributionPart;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_platforms::{make_folder_link, real_path, remove_link};
use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_store::backup_mirror::{MirrorCopySource, MirrorRoot};
use sidekicks_store::data_folder::lock::DataFolderLock;
use sidekicks_store::data_folder::{agent_memory_folder, data_folder};
use sidekicks_store::database::connection::writer_open::{
    DAEMON_DATABASE_FILE_NAME, SEARCH_INDEX_FOLDER_NAME, open_database,
};
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::schema::{DatabaseSchema, SchemaPart, SchemaParts};
use sidekicks_store::database::sibling_path;

use super::source::BackupChoice;
use super::{
    BACKUP_DATABASE_FILE_NAME, KeptPlace, RestoreAction, RestoreError, check_kept_places,
    restore_backup,
};
use crate::database_file::repair::{mark_staged_database_ready, replace_database_file};
use crate::database_file::{ROLLBACK_JOURNAL_SUFFIX, SHARED_MEMORY_SUFFIX, WRITE_AHEAD_LOG_SUFFIX};
use crate::stop_intent::{STOP_INTENT_SUFFIX, StopIntent, StopIntentFile};

// A refused restore leaves the store and its log as they were. A successful one accepts
// alternate SQL formatting, rebuilds the search index on next start, and records the event.
#[tokio::test]
async fn a_restore_is_refused_while_held_and_records_itself_in_the_restored_store() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path().join("home");
    fs::create_dir_all(&home).expect("the home folder is made");
    let data_folder = data_folder(&home);
    let backups = scratch.path().join("backups");
    let schema = schema_parts().into_schema();
    let restore = |path: &Path| {
        restore_backup(
            &home,
            RestoreAction::Apply(BackupChoice::Folder {
                path: path.to_owned(),
                expected: None,
            }),
            &schema,
            false,
            NativeLocations,
            ClientUuid::new(mint_uuid_v7().to_string()).expect("a UUID"),
        )
    };
    let invalid_backup = backups.join("missing-projection-cursors");
    write_backup(&invalid_backup, &schema);
    let invalid_store = invalid_backup.join(BACKUP_DATABASE_FILE_NAME);
    rusqlite::Connection::open(&invalid_store)
        .expect("the incomplete store opens")
        .execute_batch("DROP TABLE projection_cursors")
        .expect("the store is missing a table the event writer uses");

    let formatted_schema = SchemaParts::default()
        .with_part(SchemaPart::new(
            "store",
            schema.sql().replacen(
                "CREATE TABLE session_events (",
                "CREATE TABLE session_events  (",
                1,
            ),
        ))
        .into_schema();
    let backup = backups.join("saved-store");
    write_backup(&backup, &formatted_schema);
    let original_copy = backup.join(BACKUP_DATABASE_FILE_NAME);
    let saved = rusqlite::Connection::open(&original_copy).expect("the backup opens");
    saved
        .execute_batch("CREATE INDEX archive_session_state ON sessions(state)")
        .expect("the backup has an extra index");
    let saved_session = "01934199-ccde-7a20-8000-000000000001";
    insert_session_row(&saved, saved_session, Some("Saved session"), None);
    saved.close().expect("the backup closes");
    let saved_bytes = fs::read(&original_copy).expect("the backup's bytes read");
    let source_permissions = fs::metadata(&original_copy)
        .expect("backup exists")
        .permissions();
    let mut read_only = source_permissions.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&original_copy, read_only).expect("the archive is read-only");
    fs::create_dir_all(backups.join("mirror/agent-memory")).expect("made");
    fs::write(backups.join("mirror/agent-memory/notes.md"), b"learned").expect("written");

    fs::create_dir_all(&data_folder).expect("the data folder is made");
    let store = data_folder.join(DAEMON_DATABASE_FILE_NAME);
    fs::write(&store, b"the store before the restore").expect("written");
    let wal = sibling_path(&store, WRITE_AHEAD_LOG_SUFFIX);
    fs::write(&wal, b"the store's pending log").expect("written");
    let refused = restore(&invalid_backup).await;
    assert!(
        matches!(refused, Err(RestoreError::BackupDatabase { .. })),
        "{refused:?}"
    );
    assert_eq!(
        fs::read(&store).expect("the store reads"),
        b"the store before the restore"
    );
    assert_eq!(
        fs::read(&wal).expect("the log reads"),
        b"the store's pending log"
    );
    assert!(!sibling_path(&store, STOP_INTENT_SUFFIX).exists());

    let index = data_folder.join(SEARCH_INDEX_FOLDER_NAME);
    fs::create_dir_all(&index).expect("the index folder is made");
    fs::write(index.join("segment"), b"rows of the store before").expect("written");
    let data_folder_name = data_folder.file_name().and_then(|name| name.to_str());
    write_mirror_list(
        &backups,
        &json!([{ "name": "agent-memory", "source": data_folder_name }]),
    );
    let refused = restore(&backup).await;
    assert!(matches!(refused, Err(RestoreError::MirrorList(_))));
    assert!(!sibling_path(&store, STOP_INTENT_SUFFIX).exists());
    let held = DataFolderLock::take(&data_folder).expect("the test holds the data folder");
    let refused = restore(&backup).await;
    assert!(matches!(refused, Err(RestoreError::Held(_))));
    drop(held);
    fs::write(home.join("blocked"), b"a file where a folder goes").expect("written");
    write_mirror_list(
        &backups,
        &json!([{ "name": "agent-memory", "source": "blocked/agent-memory" }]),
    );
    let refused = restore(&backup).await;
    assert!(
        matches!(refused, Err(RestoreError::MirrorList(_))),
        "{refused:?}"
    );
    assert_eq!(
        fs::read(&store).expect("the store reads"),
        b"the store before the restore"
    );
    assert!(index.join("segment").exists());

    write_mirror_list(
        &backups,
        &json!([{
            "name": "agent-memory",
            "source": format!("{}/agent-memory", data_folder_name.expect("data folder name"))
        }]),
    );
    let memory = agent_memory_folder(&data_folder);
    let project = home.join("project");
    fs::create_dir(&project).expect("the person's folder is made");
    fs::write(project.join("work.md"), b"unmanaged").expect("the work is saved");
    make_folder_link(&project, &memory).expect("a managed name leads to a project");
    let refused = restore(&backup).await;
    assert!(matches!(refused, Err(RestoreError::MirrorList(_))));
    assert_eq!(
        fs::read(project.join("work.md")).expect("project left alone"),
        b"unmanaged"
    );
    remove_link(&memory).expect("the fixture link is removed");
    fs::create_dir(&memory).expect("the live memory folder is made");
    fs::write(memory.join("current.md"), b"current").expect("the original is written");
    let stage = super::restore_staging_folder(&data_folder);
    fs::create_dir(&stage).expect("an unrelated folder occupies the restore path");
    let custom = stage.join("backup.db");
    fs::write(&custom, b"another backup").expect("the backup is saved");
    assert!(restore(&backup).await.is_err());
    assert_eq!(
        fs::read(&custom).expect("the backup survives"),
        b"another backup"
    );
    fs::remove_file(custom).expect("the fixture is removed");

    // Stop after publishing the first tree by withholding the staged stop intent.
    let held = super::HeldFolder::open(&stage).expect("the staging folder opens");
    super::mark_staging_folder(&stage, &held).expect("the restore owns this folder");
    drop(held);
    let next = super::native_copy(&stage, 0);
    fs::create_dir_all(&next).expect("the candidate folder is made");
    fs::write(next.join("notes.md"), b"candidate").expect("the candidate is written");
    let mut journal = super::Journal {
        accounts: Vec::new(),
        native: vec![
            MirrorRoot::under_home("agent-memory".to_owned(), &home, &memory)
                .expect("the memory folder is managed"),
        ],
        guests: Vec::new(),
    };
    let held = DataFolderLock::take(&data_folder).expect("the test holds the data folder");
    super::transaction::stage(
        &mut NativeLocations,
        &home,
        &stage.join(super::STAGED_DATABASE_FILE_NAME),
        &mut journal,
        super::selection::native_plans(&data_folder, std::iter::once(memory.as_path()))
            .expect("the native destinations are selected"),
    )
    .await
    .expect("the destinations are recorded");
    assert!(
        super::publish(&mut NativeLocations, &home, false, journal)
            .await
            .is_err()
    );
    assert_eq!(
        fs::read(memory.join("notes.md")).expect("the tree moved"),
        b"candidate"
    );
    assert!(super::check_restore_settled(&data_folder).is_err());
    super::settle_restore(&mut NativeLocations, &home, false)
        .await
        .expect("startup rolls back the interrupted publication");
    assert_eq!(
        fs::read(memory.join("current.md")).expect("the original is back"),
        b"current"
    );
    assert!(!memory.join("notes.md").exists());
    assert!(!stage.exists());
    assert_eq!(
        fs::read(&wal).expect("the live log remains"),
        b"the store's pending log"
    );
    drop(held);

    let prior_repair = scratch.path().join("prior-repair.db");
    fs::write(&prior_repair, b"an old replacement waiting to be installed").expect("written");
    mark_staged_database_ready(prior_repair, &store)
        .await
        .expect("an earlier repair was interrupted before publication");
    restore(&backup).await.expect("the restore runs");
    assert!(!index.exists());
    assert_eq!(
        StopIntentFile::new(&store).read().await,
        Some(StopIntent::Whole)
    );
    assert_eq!(
        fs::read(&original_copy).expect("the backup reads"),
        saved_bytes
    );
    assert!(!sibling_path(&original_copy, WRITE_AHEAD_LOG_SUFFIX).exists());
    assert!(!sibling_path(&original_copy, SHARED_MEMORY_SUFFIX).exists());
    fs::set_permissions(&original_copy, source_permissions).expect("the archive is writable");

    let restored = rusqlite::Connection::open(&store).expect("the restored store opens");
    let name: String = restored
        .query_row(
            "SELECT name FROM sessions WHERE id = ?1",
            [saved_session],
            |row| row.get(0),
        )
        .expect("the saved session is restored");
    assert_eq!(name, "Saved session");
    let recorded: String = restored
        .query_row(
            "SELECT payload FROM session_events WHERE session_id = ?1 AND type = ?2",
            [
                sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID
                    .text()
                    .as_str(),
                "daemon.backup.restored",
            ],
            |row| row.get(0),
        )
        .expect("the restored store holds the restore's record");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&recorded).expect("the payload reads"),
        json!({ "backupId": "restored-backup" })
    );
    assert_eq!(
        fs::read(agent_memory_folder(&data_folder).join("notes.md"))
            .expect("the kept file is back"),
        b"learned"
    );
}

// A restore writes the stop intent whole before it replaces the store, so the next start ends
// the restored runs as a Stop does; where the intent cannot be written, here a folder standing
// at its path, the restore refuses and the store is left as it was. Killed by the intent
// written after the store is replaced, and by the write's failure dropped.
#[tokio::test]
async fn a_restore_writes_the_stop_intent_before_it_replaces_the_store() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path().join("home");
    let data_folder = data_folder(&home);
    fs::create_dir_all(&data_folder).expect("the data folder is made");
    let backup = scratch.path().join("backups/saved-store");
    let schema = schema_parts().into_schema();
    let restore = |path: &Path| {
        restore_backup(
            &home,
            RestoreAction::Apply(BackupChoice::Folder {
                path: path.to_owned(),
                expected: None,
            }),
            &schema,
            false,
            NativeLocations,
            ClientUuid::new(mint_uuid_v7().to_string()).expect("a UUID"),
        )
    };
    write_backup(&backup, &schema);
    let store = data_folder.join(DAEMON_DATABASE_FILE_NAME);
    fs::write(&store, b"the store before the restore").expect("written");
    let intent_path = sibling_path(&store, STOP_INTENT_SUFFIX);
    fs::create_dir_all(&intent_path).expect("a folder stands at the intent's path");
    fs::write(intent_path.join("held"), b"a file in the way").expect("written");

    let refused = restore(&backup).await;
    assert!(
        matches!(refused, Err(RestoreError::Destination { .. })),
        "{refused:?}"
    );
    assert_eq!(
        fs::read(&store).expect("the store reads"),
        b"the store before the restore"
    );

    fs::remove_dir_all(&intent_path).expect("the folder in the way is removed");
    // A directory at the store path refuses the file replacement on every platform.
    fs::remove_file(&store).expect("the fixture file is removed");
    fs::create_dir(&store).expect("a folder stands at the store's path");
    let wal = sibling_path(&store, WRITE_AHEAD_LOG_SUFFIX);
    let shm = sibling_path(&store, SHARED_MEMORY_SUFFIX);
    let journal = sibling_path(&store, ROLLBACK_JOURNAL_SUFFIX);
    fs::write(&wal, b"committed pages").expect("the log is present");
    fs::write(&shm, b"shared memory").expect("the shared-memory file is present");
    fs::write(&journal, b"rollback journal").expect("the rollback journal is present");
    let refused = restore(&backup).await;
    assert!(
        matches!(refused, Err(RestoreError::Destination { .. })),
        "{refused:?}"
    );
    assert!(!intent_path.exists());

    let staged = scratch.path().join("ready.db");
    fs::copy(backup.join(BACKUP_DATABASE_FILE_NAME), &staged).expect("the candidate is staged");
    mark_staged_database_ready(staged, &store)
        .await
        .expect("the candidate is marked ready");
    let search_index = data_folder.join(SEARCH_INDEX_FOLDER_NAME);
    assert!(replace_database_file(&store, &search_index).await.is_err());
    assert_eq!(
        fs::read(&wal).expect("the old log is back"),
        b"committed pages"
    );
    assert_eq!(
        fs::read(&shm).expect("the companion is back"),
        b"shared memory"
    );
    assert_eq!(
        fs::read(&journal).expect("the old journal is intact"),
        b"rollback journal"
    );

    fs::remove_dir(&store).expect("the folder in the way is removed");
    replace_database_file(&store, &search_index)
        .await
        .expect("startup can finish the ready replacement");
    assert!(!wal.exists());
    assert!(!shm.exists());
    assert!(!journal.exists());
    assert_ne!(
        fs::read(&store).expect("the store reads"),
        b"the store before the restore"
    );
}

#[tokio::test]
async fn an_isolated_restore_refuses_a_mirror_place_outside_its_home() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let root = real_path(scratch.path()).expect("its path resolves");
    let home = root.join("home");
    let data_folder = data_folder(&home);
    let backup = root.join("backups/saved");
    let copy = root.join("backups/mirror/agent-memory");
    let place = root.join("other-home/agent-memory");
    for folder in [&data_folder, &backup, &copy, &place] {
        fs::create_dir_all(folder).expect("the fixture folder is made");
    }
    let refused = check_kept_places(
        vec![KeptPlace {
            copy,
            place,
            origin: MirrorCopySource::Place,
        }],
        &data_folder,
        &backup,
        Some(&home),
    )
    .await;
    let Err(RestoreError::MirrorList(error)) = refused else {
        panic!("the out-of-home mirror place was not refused");
    };
    assert!(error.to_string().contains("outside the isolated home"));
}

fn write_backup(backup: &Path, schema: &DatabaseSchema) {
    fs::create_dir_all(backup).expect("the backup's folder is made");
    let connection =
        open_database(&backup.join(BACKUP_DATABASE_FILE_NAME), schema).expect("the store opens");
    connection
        .close()
        .map_err(|(_connection, failure)| failure)
        .expect("the store closes");
    let manifest = json!({
        "backupId": "restored-backup",
        "takenAt": "2026-10-20T03:00:00.000Z",
        "appVersion": env!("CARGO_PKG_VERSION"),
        "serviceVersion": env!("CARGO_PKG_VERSION"),
        "totalBytes": 4096,
        "computerName": "Studio",
    });
    fs::write(
        backup.join("manifest.json"),
        serde_json::to_vec(&manifest).expect("a manifest writes"),
    )
    .expect("the manifest is written");
}

// Writes the mirror's list naming `roots`.
fn write_mirror_list(backups: &Path, roots: &serde_json::Value) {
    fs::write(
        backups.join("mirror/roots.json"),
        serde_json::to_vec(roots).expect("the list writes"),
    )
    .expect("written");
}

struct NativeLocations;

impl super::RestoreFiles for NativeLocations {
    type Guest = ();

    const PROVIDERS: &'static [&'static sidekicks_provider::driver::ProviderDescriptor] =
        sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;

    fn permits(home: &Path, root: &MirrorRoot) -> bool {
        root.name() == "agent-memory" && root.place(home) == agent_memory_folder(&data_folder(home))
    }

    fn workflow_captures(_: &Path, _: &rusqlite::Connection) -> std::io::Result<HashSet<PathBuf>> {
        Ok(HashSet::default())
    }

    fn check_contents(data: &Path, target: &Path) -> std::io::Result<()> {
        super::check_restore_path(data, target)
    }

    fn prepare(
        &mut self,
        locations: super::RestoreLocations<'_>,
        _: &mut Vec<()>,
    ) -> impl Future<Output = std::io::Result<Vec<BackupKeptDistributionPart>>> {
        assert!(locations.manifest.distribution_parts.is_none());
        ready(Ok(Vec::new()))
    }

    fn stage(&mut self, _: &Path, guests: &mut [()]) -> impl Future<Output = std::io::Result<()>> {
        assert_eq!(guests, []);
        ready(Ok(()))
    }

    fn change(
        &mut self,
        _: &Path,
        _: bool,
        guests: &[()],
        _: super::RestoreChange,
    ) -> impl Future<Output = std::io::Result<()>> {
        assert_eq!(guests, []);
        ready(Ok(()))
    }

    fn stop(&mut self) -> impl Future<Output = std::io::Result<()>> {
        ready(Ok(()))
    }
}
