//! One account writer and a bounded online copy. Offline recovery publishes only a
//! complete, checked copy with prior authority closed and never replaces a live database.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use sidekicks_platforms::BackupRequest;

use super::Result;
use super::volume::Volume;
use crate::account::recovery;
use crate::account_store::{open_account_file, open_file};
use crate::rate_limit::limiter::read_wall_clock;

const LIVE: &str = "account.sqlite";
const BACKUP: &str = "account-backup.sqlite";
const STAGE: &str = "account-restore.sqlite";

pub(super) fn open(volume: &Volume) -> Result<Connection> {
    if private_file(volume, LIVE)?.is_none() && private_file(volume, BACKUP)?.is_some() {
        return Err(
            "Only the account backup remains. Check it and run restore before starting.".into(),
        );
    }
    prepare_file(volume, LIVE)?;
    Ok(open_account_file(&volume.root.join(LIVE))?)
}

pub(super) async fn listen(volume: Arc<Volume>, mut requests: BackupRequest) -> Result<()> {
    while requests.requested().await.is_some() {
        let volume = Arc::clone(&volume);
        match tokio::task::spawn_blocking(move || backup(&volume)).await? {
            Ok(()) => tracing::info!(file = BACKUP, "Account backup complete"),
            Err(error) => tracing::error!(
                error = error.as_ref() as &(dyn std::error::Error + 'static),
                "Account backup failed"
            ),
        }
    }
    Err("The account backup listener stopped.".into())
}

fn backup(volume: &Volume) -> Result<()> {
    volume.folder.require_named_entry(&volume.root)?;
    let source = open_file(&volume.root.join(LIVE), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    validate(&source)?;
    prepare_file(volume, BACKUP)?;
    let mut destination = open_file(&volume.root.join(BACKUP), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    copy(&source, &mut destination)?;
    validate(&destination)?;
    destination.close().map_err(|(_db, error)| error)?;
    volume.folder.flush(&volume.root)?;
    Ok(())
}

fn prepare_file(volume: &Volume, name: &str) -> Result<()> {
    if private_file(volume, name)?.is_none() {
        refuse_orphaned_journals(volume, name)?;
        volume.write(name, &[], None)?;
    }
    Ok(())
}

fn private_file(volume: &Volume, name: &str) -> Result<Option<File>> {
    let Some((file, _)) = volume
        .folder
        .open_isolated_file(&volume.root, Path::new(name))?
    else {
        return Ok(None);
    };
    volume.folder.verify_private_file(&volume.root, &file)?;
    Ok(Some(file))
}

fn refuse_orphaned_journals(volume: &Volume, name: &str) -> Result<()> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let sidecar = volume.root.join(format!("{name}{suffix}"));
        match std::fs::symlink_metadata(&sidecar) {
            Ok(_) => {
                return Err(format!(
                    "Check the existing {} before continuing.",
                    sidecar.display()
                )
                .into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) fn restore(volume: &Volume) -> Result<()> {
    if private_file(volume, LIVE)?.is_some() {
        return Err(format!(
            "A restore cannot overwrite {}.",
            volume.root.join(LIVE).display()
        )
        .into());
    }
    refuse_orphaned_journals(volume, LIVE)?;
    let _file = private_file(volume, BACKUP)?.ok_or("No account backup found.")?;
    let source = open_file(&volume.root.join(BACKUP), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    validate(&source)?;
    refuse_orphaned_journals(volume, STAGE)?;
    volume.write(STAGE, &[], None)?;
    let stage = private_file(volume, STAGE)?.ok_or("Restore file disappeared.")?;
    let result = restore_to_stage(volume, &source, &stage);
    if result.is_err() {
        volume
            .folder
            .remove_regular_file_while(&volume.root, Path::new(STAGE), &stage, || Ok(true))?;
    }
    result?;
    volume.folder.flush(&volume.root)?;
    Ok(())
}

fn restore_to_stage(volume: &Volume, source: &Connection, stage: &File) -> Result<()> {
    let mut copy_to = open_file(&volume.root.join(STAGE), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    copy(source, &mut copy_to)?;
    recovery::close_access(&copy_to, read_wall_clock()?)?;
    validate(&copy_to)?;
    copy_to.close().map_err(|(_db, error)| error)?;
    refuse_orphaned_journals(volume, STAGE)?;
    volume.folder.rename_regular_file_while(
        &volume.root,
        Path::new(STAGE),
        stage,
        Path::new(LIVE),
        || volume.folder.verify_private_file(&volume.root, stage),
    )?;
    Ok(())
}

// SQLite rolls back the incomplete destination if the copy times out or fails.
fn copy(source: &Connection, destination: &mut Connection) -> Result<()> {
    let backup = Backup::new(source, destination)?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        match backup.step(128)? {
            StepResult::Done => return Ok(()),
            StepResult::Busy | StepResult::Locked => std::thread::sleep(Duration::from_millis(50)),
            StepResult::More => std::thread::yield_now(),
            _unknown => return Err("SQLite returned an unknown backup result.".into()),
        }
    }
    Err("The account database stayed busy. Request the backup again.".into())
}

fn validate(copy: &Connection) -> Result<()> {
    let integrity: String = copy.pragma_query_value(None, "quick_check", |row| row.get(0))?;
    if integrity != "ok" || copy.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("This account copy did not pass SQLite integrity checks.".into());
    }
    let expected = open_account_file(Path::new(":memory:"))?;
    let schema = |db: &Connection| -> rusqlite::Result<Vec<String>> {
        db.prepare("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name")?
            .query_map([], |row| row.get(0))?
            .collect()
    };
    if schema(copy)? != schema(&expected)? {
        return Err("This account copy has a different schema.".into());
    }
    Ok(())
}
