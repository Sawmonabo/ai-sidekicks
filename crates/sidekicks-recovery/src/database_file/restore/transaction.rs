//! The data lock excludes readers during publication. Before the commit rename, a retry undoes
//! every swap. After it, a retry finishes the database cleanup and discards the old files.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sidekicks_contracts::daemon::backup::BackupKeptDistributionPart;
use sidekicks_platforms::{
    EntryIdentity, check_no_nested_mounts, create_missing_private_folders, entry_identity,
    flush_folder, real_path, remove_tree, rename_replacing,
};
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::backup_mirror::MirrorRoot;
use sidekicks_store::data_folder::data_folder;
use sidekicks_store::database::connection::writer_open::{
    DAEMON_DATABASE_FILE_NAME, SEARCH_INDEX_FOLDER_NAME,
};
use sidekicks_store::database::sibling_path;

use super::{RESTORING_SUFFIX, RestoreLocations};
use crate::database_file::repair::{
    FRESH_FILE_SUFFIX, READY_MARKER_SUFFIX, finish_database_replacement,
};
use crate::stop_intent::STOP_INTENT_SUFFIX;

const OWNER: &str = "owner.json";
const STAGING: &str = "staging.json";
const PENDING: &str = "pending.json";
const COMMITTED: &str = "committed.json";
const ROLLED_BACK: &str = "rolled-back.json";

/// A distribution's actions after its files have been staged. Each recovery action can repeat.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum RestoreChange {
    /// Exchange the live tree for the staged tree, retaining the original.
    Publish,
    /// Undo any exchange that ran, including one interrupted between renames.
    Rollback,
    /// Remove private copies once the overall decision is durable.
    Discard,
}

/// The daemon owns the list of managed roots and the protocol for staged distribution files.
pub trait RestoreFiles {
    /// A durable reference to one distribution's staged tree.
    type Guest: Serialize + DeserializeOwned;

    /// Whether the name and relative location are exactly those written by the backup.
    fn permits(home: &Path, root: &MirrorRoot) -> bool;

    /// Plan distribution transfers and relocate paths in the private copy, leaving live files alone.
    fn prepare(
        &mut self,
        input: RestoreLocations<'_>,
        guests: &mut Vec<Self::Guest>,
    ) -> impl Future<Output = io::Result<Vec<BackupKeptDistributionPart>>>;

    /// Transfer into the private slots recorded in the journal.
    fn stage(&mut self, guests: &[Self::Guest]) -> impl Future<Output = io::Result<()>>;

    /// Apply the decision to every named tree. A failure keeps the journal for another attempt.
    fn change(
        &mut self,
        home: &Path,
        isolated: bool,
        guests: &[Self::Guest],
        change: RestoreChange,
    ) -> impl Future<Output = io::Result<()>>;

    /// Stop any distribution servers the restore opened.
    fn stop(&mut self) -> impl Future<Output = io::Result<()>>;
}

/// Refuses a path through a link or junction, including a dangling one. Only the home above the
/// managed data folder may itself be reached through a link.
pub fn check_restore_path(data: &Path, target: &Path) -> io::Result<()> {
    let relative = target.strip_prefix(data).map_err(io::Error::other)?;
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other("a restore path leaves the data folder"));
    }
    let mut path = data.to_owned();
    for part in std::iter::once(None).chain(relative.iter().map(Some)) {
        if let Some(part) = part {
            path.push(part);
        }
        if let Some(entry) = entry_identity(&path).none_if_missing()?
            && !entry.is_folder
            && (path == data || path != target || !entry.metadata.is_file())
        {
            return Err(io::Error::other(format!(
                "the restore path {} crosses a link or a non-directory",
                path.display()
            )));
        }
    }
    Ok(())
}

// Renaming a tree must never turn a mounted folder into a target for recursive cleanup.
pub(super) fn check_mounts(path: &Path) -> io::Result<()> {
    if entry_identity(path)
        .none_if_missing()?
        .is_some_and(|entry| entry.is_folder)
    {
        check_no_nested_mounts(&real_path(path)?)?;
    }
    Ok(())
}

/// A staged replacement and its original live on the destination's filesystem.
pub struct RestoreReplacement {
    data: PathBuf,
    target: PathBuf,
    next: Option<PathBuf>,
    previous: PathBuf,
}

// A retry may find a path newly occupied. Only put back the entries this swap actually moved.
#[derive(Serialize, Deserialize)]
struct Exchange {
    original: Option<EntryIdentity>,
    staged: Option<EntryIdentity>,
}

impl RestoreReplacement {
    /// The two slots of a distribution tree. The caller creates its unique private folder.
    pub fn tree(data: &Path, target: PathBuf, folder: &Path) -> Self {
        Self {
            data: data.to_owned(),
            target,
            next: Some(folder.join("next")),
            previous: folder.join("previous"),
        }
    }

    /// The empty location to populate before publishing a tree.
    pub fn staged_tree(&self) -> &Path {
        self.next.as_deref().expect("a tree has a replacement")
    }

    /// Records ownership immediately after creating a private distribution folder.
    pub fn mark_staging_folder(&self) -> io::Result<()> {
        mark_staging_folder(self.previous.parent().expect("each slot has a parent"))
    }

    /// Before opening a lock file, distinguish an absent or emptied private slot from a live one.
    pub fn needs_discard(&self) -> io::Result<bool> {
        let folder = self.previous.parent().expect("each slot has a parent");
        check_restore_path(&self.data, folder)?;
        if owns_staging_folder(folder)? {
            return Ok(true);
        }
        // An interrupted first or last write may leave an empty directory with no marker.
        fs::remove_dir(folder).none_if_missing()?;
        Ok(false)
    }

    /// Performs one step under the data lock. Rollback also works when only the first move ran.
    pub fn change(&self, change: RestoreChange) -> io::Result<()> {
        let folder = self.previous.parent().expect("each slot has a parent");
        check_restore_path(&self.data, folder)?;
        if matches!(change, RestoreChange::Discard) {
            return discard_staging_folder(folder);
        }
        require_staging_folder(folder)?;
        let record = self.previous.with_extension("json");
        check_restore_path(&self.data, &record)?;
        if matches!(change, RestoreChange::Rollback) && !record.try_exists()? {
            return Ok(());
        }
        check_restore_path(&self.data, &self.previous)?;
        if let Some(next) = &self.next {
            check_restore_path(&self.data, next)?;
        }
        check_restore_path(&self.data, &self.target)?;
        let parent = self
            .target
            .parent()
            .expect("a managed destination has a parent");
        let relative = self
            .target
            .strip_prefix(&self.data)
            .map_err(io::Error::other)?;
        if let Some(first) = relative.iter().next() {
            check_mounts(&self.data.join(first))?;
        }
        create_missing_private_folders(parent)?;
        check_restore_path(&self.data, &self.target)?;
        let moving = |from: &Path, to: &Path, expected: Option<EntryIdentity>| -> io::Result<()> {
            if fs::symlink_metadata(to).none_if_missing()?.is_some()
                || Some(entry_identity(from)?.identity) != expected
            {
                return Err(io::Error::other(format!(
                    "{} changed during restore",
                    to.display()
                )));
            }
            rename_replacing(from, to)?;
            flush_folder(folder)?;
            flush_folder(parent)
        };
        match change {
            RestoreChange::Publish => {
                let live = entry_identity(&self.target).none_if_missing()?;
                let next = self.next.as_deref().map(entry_identity).transpose()?;
                if let Some(live) = &live
                    && live.is_folder != next.as_ref().is_some_and(|entry| entry.is_folder)
                {
                    return Err(io::Error::other(
                        "the restore destination has the wrong type",
                    ));
                }
                let exchange = Exchange {
                    original: live.map(|entry| entry.identity),
                    staged: next.map(|entry| entry.identity),
                };
                write_and_flush(&record, &serde_json::to_vec(&exchange)?, 0o600)
                    .map_err(io::Error::other)?;
                if exchange.original.is_some() {
                    moving(&self.target, &self.previous, exchange.original)?;
                }
                if let Some(next) = &self.next {
                    moving(next, &self.target, exchange.staged)?;
                }
            }
            RestoreChange::Rollback => {
                let exchange: Exchange = serde_json::from_slice(&fs::read(record)?)?;
                if let Some(next) = &self.next
                    && !next.try_exists()?
                {
                    moving(&self.target, next, exchange.staged)?;
                }
                if self.previous.try_exists()? {
                    moving(&self.previous, &self.target, exchange.original)?;
                }
                if entry_identity(&self.target)
                    .none_if_missing()?
                    .map(|entry| entry.identity)
                    != exchange.original
                {
                    return Err(io::Error::other("the original restore destination changed"));
                }
            }
            RestoreChange::Discard => unreachable!(),
        }
        Ok(())
    }
}

/// A durable list of all the replacements, including ones that have not started.
#[derive(Serialize, Deserialize)]
pub(super) struct Journal<G> {
    pub(super) native: Vec<MirrorRoot>,
    pub(super) guests: Vec<G>,
}

/// The private restore directory under the service lock. Backups must live outside it.
pub fn restore_staging_folder(data: &Path) -> PathBuf {
    sibling_path(&data.join(DAEMON_DATABASE_FILE_NAME), RESTORING_SUFFIX)
}

// A chosen backup folder can have the same name. A directory name alone never grants ownership.
pub(super) fn mark_staging_folder(folder: &Path) -> io::Result<()> {
    let entry = entry_identity(folder)?;
    if !entry.is_folder {
        return Err(io::Error::other("the restore folder is not a directory"));
    }
    write_and_flush(
        &folder.join(OWNER),
        &serde_json::to_vec(&entry.identity)?,
        0o600,
    )
    .map_err(io::Error::other)?;
    flush_folder(folder.parent().expect("the restore folder has a parent"))
}

fn owns_staging_folder(folder: &Path) -> io::Result<bool> {
    let Some(entry) = entry_identity(folder).none_if_missing()? else {
        return Ok(false);
    };
    let owner = folder.join(OWNER);
    check_restore_path(folder, &owner)?;
    let Some(bytes) = fs::read(&owner).none_if_missing()? else {
        return Ok(false);
    };
    if serde_json::from_slice::<EntryIdentity>(&bytes)? != entry.identity {
        return Err(io::Error::other("the restore folder was replaced"));
    }
    check_mounts(folder)?;
    Ok(true)
}

fn require_staging_folder(folder: &Path) -> io::Result<()> {
    if owns_staging_folder(folder)? {
        Ok(())
    } else {
        Err(io::Error::other(
            "the restore folder has no ownership record",
        ))
    }
}

fn discard_idle_stage(folder: &Path) -> io::Result<()> {
    if owns_staging_folder(folder)? {
        remove_staging_files(folder)?;
    }
    Ok(())
}

fn discard_staging_folder(folder: &Path) -> io::Result<()> {
    require_staging_folder(folder)?;
    remove_staging_files(folder)
}

// Keep the proof of ownership until even the last private copy is gone.
fn remove_staging_files(folder: &Path) -> io::Result<()> {
    for child in fs::read_dir(folder)? {
        let child = child?;
        if child.file_name() != OWNER {
            remove_tree(&child.path())?;
        }
    }
    flush_folder(folder)?;
    fs::remove_file(folder.join(OWNER))?;
    fs::remove_dir(folder)?;
    flush_folder(folder.parent().expect("the restore folder has a parent"))
}

/// Under the service lock, refuse an unsettled restore and discard any abandoned private copy.
pub fn check_restore_settled(data: &Path) -> io::Result<()> {
    let folder = restore_staging_folder(data);
    check_restore_path(data, &folder)?;
    for name in [STAGING, PENDING, COMMITTED, ROLLED_BACK] {
        if fs::symlink_metadata(folder.join(name))
            .none_if_missing()?
            .is_some()
        {
            return Err(io::Error::other(
                "an interrupted backup restore must finish first",
            ));
        }
    }
    discard_idle_stage(&folder)
}

/// A private slot for the corresponding mirror entry.
pub(super) fn native_copy(folder: &Path, index: usize) -> PathBuf {
    folder.join(format!("copy-{index}"))
}

fn native_changes<F: RestoreFiles>(
    home: &Path,
    roots: &[MirrorRoot],
) -> io::Result<Vec<RestoreReplacement>> {
    let data = data_folder(home);
    let folder = restore_staging_folder(&data);
    let store = data.join(DAEMON_DATABASE_FILE_NAME);
    let staged = folder.join(DAEMON_DATABASE_FILE_NAME);
    let mut entries = Vec::new();
    let mut add = |target, next| {
        let previous = folder.join(format!("previous-{}", entries.len()));
        entries.push(RestoreReplacement {
            data: data.clone(),
            target,
            next,
            previous,
        });
    };
    for (index, root) in roots.iter().enumerate() {
        if !F::permits(home, root) {
            return Err(io::Error::other(
                "the restore names an unmanaged destination",
            ));
        }
        add(root.place(home), Some(native_copy(&folder, index)));
    }
    // Supersede a pending repair only as part of the same reversible exchange. The new
    // database is already in place when the normal ready-marker cleanup runs.
    add(sibling_path(&store, FRESH_FILE_SUFFIX), None);
    for suffix in [STOP_INTENT_SUFFIX, READY_MARKER_SUFFIX] {
        add(
            sibling_path(&store, suffix),
            Some(sibling_path(&staged, suffix)),
        );
    }
    add(store, Some(sibling_path(&staged, FRESH_FILE_SUFFIX)));
    Ok(entries)
}

/// Records every guest before the first upload and commits after the last native rename.
pub(super) async fn publish<F: RestoreFiles>(
    files: &mut F,
    home: &Path,
    isolated: bool,
    journal: &Journal<F::Guest>,
) -> io::Result<()> {
    let folder = restore_staging_folder(&data_folder(home));
    let changes = native_changes::<F>(home, &journal.native)?;
    let bytes = serde_json::to_vec(journal)?;
    let stage = folder.clone();
    tokio::task::spawn_blocking(move || {
        require_staging_folder(&stage)?;
        write_and_flush(&stage.join(STAGING), &bytes, 0o600).map_err(io::Error::other)?;
        flush_folder(stage.parent().expect("the stage is inside the data folder"))
    })
    .await??;
    files.stage(&journal.guests).await?;
    let stage = folder.clone();
    tokio::task::spawn_blocking(move || {
        rename_replacing(&stage.join(STAGING), &stage.join(PENDING))?;
        flush_folder(&stage)
    })
    .await??;
    files
        .change(home, isolated, &journal.guests, RestoreChange::Publish)
        .await?;
    tokio::task::spawn_blocking(move || {
        for entry in &changes {
            entry.change(RestoreChange::Publish)?;
        }
        rename_replacing(&folder.join(PENDING), &folder.join(COMMITTED))?;
        flush_folder(&folder)
    })
    .await?
}

/// Resolves a restore interrupted under the data lock. An unavailable guest or a failed rollback
/// keeps the journal and prevents the service from opening a mixture of two generations.
pub async fn settle_restore<F: RestoreFiles>(
    files: &mut F,
    home: &Path,
    isolated: bool,
) -> io::Result<()> {
    let data = data_folder(home);
    let folder = restore_staging_folder(&data);
    let stage = folder.clone();
    let read = tokio::task::spawn_blocking(move || {
        check_restore_path(&data, &stage)?;
        if !stage.try_exists()? {
            return Ok(None);
        }
        for name in [COMMITTED, PENDING, ROLLED_BACK, STAGING] {
            let path = stage.join(name);
            check_restore_path(&data, &path)?;
            if path.try_exists()? {
                require_staging_folder(&stage)?;
                let bytes = fs::read(&path)?;
                return Ok::<_, io::Error>(Some((name, bytes)));
            }
        }
        discard_idle_stage(&stage)?;
        Ok(None)
    })
    .await??;
    let Some((mut name, bytes)) = read else {
        return Ok(());
    };
    let journal: Journal<F::Guest> = serde_json::from_slice(&bytes)?;
    if name == PENDING {
        let changes = native_changes::<F>(home, &journal.native)?;
        tokio::task::spawn_blocking(move || {
            for entry in changes.iter().rev() {
                entry.change(RestoreChange::Rollback)?;
            }
            Ok::<_, io::Error>(())
        })
        .await??;
        files
            .change(home, isolated, &journal.guests, RestoreChange::Rollback)
            .await?;
        // Discard can stop between two guests. Never ask one whose old files are already
        // gone to repeat rollback, even if the host crashes during cleanup.
        let stage = folder.clone();
        tokio::task::spawn_blocking(move || {
            rename_replacing(&stage.join(PENDING), &stage.join(ROLLED_BACK))?;
            flush_folder(&stage)
        })
        .await??;
        name = ROLLED_BACK;
    } else if name == COMMITTED {
        let data = data_folder(home);
        let store = data.join(DAEMON_DATABASE_FILE_NAME);
        let index = data.join(SEARCH_INDEX_FOLDER_NAME);
        let checked_store = store.clone();
        let checked_index = index.clone();
        tokio::task::spawn_blocking(move || {
            check_restore_path(&data, &checked_store)?;
            if !fs::symlink_metadata(&checked_store)?.is_file() {
                return Err(io::Error::other("the restored database is missing"));
            }
            check_restore_path(&data, &checked_index)?;
            check_mounts(&checked_index)
        })
        .await??;
        finish_database_replacement(&store, &index)
            .await
            .map_err(io::Error::other)?;
    }
    files
        .change(home, isolated, &journal.guests, RestoreChange::Discard)
        .await?;
    tokio::task::spawn_blocking(move || {
        require_staging_folder(&folder)?;
        fs::remove_file(folder.join(name))?;
        flush_folder(&folder)?;
        remove_staging_files(&folder)
    })
    .await?
}
