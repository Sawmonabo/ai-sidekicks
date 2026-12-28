//! A restore replaces an entry by renaming it in its parent. Check the parent
//! before probing for write access, and bind exchanges to the selected entries.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::machine::settings::{
    MACHINE_SETTINGS_FILE_PATH_SEGMENTS, RemoteControlApprovals, StoredMachineSettings,
    parse_machine_settings_file,
};
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, entry_identity, file_facts, flush_folder,
};
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::backup_mirror::MirrorCopySource;
use sidekicks_store::data_folder::WORKFLOWS_FOLDER_NAME;
use sidekicks_store::data_folder::transfer::MOVE_MARKER;
use sidekicks_store::database::connection::setup::open_database_reader;
use sidekicks_store::database::connection::writer_open::{
    DAEMON_DATABASE_FILE_NAME, SEARCH_INDEX_FOLDER_NAME, has_schema,
};
use sidekicks_store::database::damage::is_database_damage_error;
use sidekicks_store::database::sibling_path;

use super::transaction::{check_mounts, check_restore_path};
use super::{KeptPlace, RestoreError, RestoreFiles};
use crate::database_file::{ROLLBACK_JOURNAL_SUFFIX, SHARED_MEMORY_SUFFIX, WRITE_AHEAD_LOG_SUFFIX};

/// Name used for the settings file in both the mirror and the restore journal.
pub const MACHINE_SETTINGS_ROOT: &str = "machine-settings";

/// The destination's registrations and projects share one read transaction.
/// An unreadable registry gives different ownership evidence from a new store.
pub enum LiveDatabase {
    /// The destination has no database or no user tables yet.
    Empty,
    /// SQLite reported corruption or an invalid database.
    Damaged,
    /// A read-only snapshot under the data lock.
    Open(Connection),
}

impl LiveDatabase {
    /// The destination's reader when its schema was available.
    pub fn reader(&self) -> Option<&Connection> {
        match self {
            Self::Open(reader) => Some(reader),
            Self::Empty | Self::Damaged => None,
        }
    }

    pub(super) fn open(data: &Path, plans: &mut BTreeMap<PathBuf, Plan>) -> io::Result<Self> {
        let store = data.join(DAEMON_DATABASE_FILE_NAME);
        let database = *plans.get(&store).ok_or(io::ErrorKind::InvalidData)?;
        database.require(data, &store)?;
        // Even a read-only SQLite open can unlink the WAL of a zero-page
        // database. Leave every companion selected for the journaled swap.
        if matches!(
            database.original,
            None | Some(Selection::File { size: 0, .. })
        ) {
            return Ok(Self::Empty);
        }
        for suffix in [
            ROLLBACK_JOURNAL_SUFFIX,
            WRITE_AHEAD_LOG_SUFFIX,
            SHARED_MEMORY_SUFFIX,
        ] {
            let path = sibling_path(&store, suffix);
            plans
                .get(&path)
                .ok_or(io::ErrorKind::InvalidData)?
                .require(data, &path)?;
        }
        // Only the first live read can initialize the WAL index. Bind any
        // resulting files before inspecting directories or contacting guests.
        let open = || -> io::Result<_> {
            let reader = open_database_reader(&store, 1).map_err(io::Error::other)?;
            reader.execute_batch("BEGIN").map_err(io::Error::other)?;
            let initialized = has_schema(&reader).map_err(io::Error::other)?;
            let mode: String = reader
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .map_err(io::Error::other)?;
            let live = if initialized {
                Self::Open(reader)
            } else {
                Self::Empty
            };
            Ok((live, mode == "wal"))
        };
        let (live, check_wal) = match open() {
            Ok(opened) => opened,
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|source| is_database_damage_error(source)) =>
            {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "restoring without the damaged local registry"
                );
                // SQLite can initialize the WAL index before rejecting page one.
                (Self::Damaged, true)
            }
            Err(error) => return Err(error),
        };
        database.require(data, &store)?;
        if check_wal {
            for suffix in [WRITE_AHEAD_LOG_SUFFIX, SHARED_MEMORY_SUFFIX] {
                let path = sibling_path(&store, suffix);
                let plan = plans.get_mut(&path).ok_or(io::ErrorKind::InvalidData)?;
                *plan = plan.after_open(data, &path, suffix == SHARED_MEMORY_SUFFIX)?;
                // Without a WAL, SQLite had no index to initialize.
                if plan.original.is_none() {
                    break;
                }
            }
        }
        Ok(live)
    }
}

/// Select native occupants before copying the database. Workflow ownership
/// comes from the checked database and is resolved before copying any files.
pub(super) fn native_plans<'a>(
    data: &Path,
    mirrors: impl Iterator<Item = &'a Path>,
) -> Result<BTreeMap<PathBuf, Plan>, RestoreError> {
    let mut plans = BTreeMap::new();
    let index = data.join(SEARCH_INDEX_FOLDER_NAME);
    let workflows = data.join(WORKFLOWS_FOLDER_NAME);
    for target in mirrors
        .map(Path::to_owned)
        .chain([index, data.join(MOVE_MARKER)])
    {
        if target.starts_with(&workflows) {
            continue;
        }
        let plan = Plan::read(data, &target).map_err(RestoreError::MirrorList)?;
        plans.insert(target, plan);
    }
    let store = data.join(DAEMON_DATABASE_FILE_NAME);
    for target in crate::database_file::database_files(&store) {
        let plan = Plan::read(data, &target).map_err(|source| RestoreError::Destination {
            path: target.clone(),
            source,
        })?;
        plans.insert(target, plan);
    }
    Ok(plans)
}

/// A shared mirror may be newer than this database. Discard unowned roots
/// before inspecting their destinations or assigning journal slots.
pub(super) fn workflow_plans<F: RestoreFiles>(
    data: &Path,
    store: &Connection,
    kept: &mut Vec<KeptPlace>,
    plans: &mut BTreeMap<PathBuf, Plan>,
) -> io::Result<()> {
    let workflows = data.join(WORKFLOWS_FOLDER_NAME);
    let live = F::workflow_captures(data, store)?;
    kept.retain(|item| !item.place.starts_with(&workflows) || live.contains(&item.place));
    for item in kept
        .iter()
        .filter(|item| item.place.starts_with(&workflows))
    {
        plans.insert(item.place.clone(), Plan::read(data, &item.place)?);
    }
    Ok(())
}

/// A restore without a settings mirror keeps the local choices. Include a replacement
/// in the same journal only when the local file grants remote access. Fails if a file
/// cannot be safely selected, read or staged.
pub(super) fn local_settings(
    data: &Path,
    staging: &Path,
    kept: &mut Vec<KeptPlace>,
    plans: &mut BTreeMap<PathBuf, Plan>,
) -> io::Result<()> {
    let place = data.join(MACHINE_SETTINGS_FILE_PATH_SEGMENTS[1]);
    if plans.contains_key(&place) {
        return Ok(());
    }
    let plan = Plan::read(data, &place)?;
    if plan.original.is_none() {
        return Ok(());
    }
    let file = FileSnapshot::read(&place, MAX_MESSAGE_BYTES, |_| Ok(()))?;
    plan.require(data, &place)?;
    // Preserve malformed local files for the service's normal repair, which also resets access.
    let Ok(value) = serde_json::from_slice(&file.bytes) else {
        return Ok(());
    };
    let Ok(settings) = parse_machine_settings_file(value) else {
        return Ok(());
    };
    if settings.settings.remote_control
        || settings.remote_approvals != RemoteControlApprovals::default()
    {
        let copy = stage_settings(staging, settings)?;
        plans.insert(place.clone(), plan);
        kept.push(KeptPlace {
            place,
            copy,
            origin: MirrorCopySource::Place,
        });
    }
    Ok(())
}

/// Write the selected settings into the private staging directory with access disabled.
/// Fails if the sanitized copy cannot be written and flushed before publication.
pub fn stage_settings(staging: &Path, mut stored: StoredMachineSettings) -> io::Result<PathBuf> {
    stored.settings.remote_control = false;
    stored.remote_approvals = RemoteControlApprovals::default();
    let copy = staging.join(MACHINE_SETTINGS_ROOT);
    write_and_flush(&copy, &serde_json::to_vec_pretty(&stored)?, 0o600)
        .map_err(io::Error::other)?;
    Ok(copy)
}

/// A missing destination is a selection too. Bind it to the nearest
/// existing ancestor until publication can create the rest of its parent.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Plan {
    pub(super) original: Option<Selection>,
    parent: DirectoryIdentity,
    missing: usize,
}

impl Plan {
    pub(super) fn read(data: &Path, target: &Path) -> io::Result<Self> {
        check_restore_path(data, target)?;
        if target == data {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut missing = 0;
        while parent != data && fs::symlink_metadata(parent).none_if_missing()?.is_none() {
            parent = parent.parent().ok_or(io::ErrorKind::InvalidInput)?;
            missing += 1;
        }
        let parent = DirectoryIdentity::read(parent)?;
        if parent.is_ambiguous() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(Self {
            original: Selection::read(target)?,
            parent,
            missing,
        })
    }

    fn ancestor(self, target: &Path) -> io::Result<&Path> {
        target
            .parent()
            .and_then(|parent| parent.ancestors().nth(self.missing))
            .ok_or_else(|| io::ErrorKind::InvalidInput.into())
    }

    pub(super) fn require(self, data: &Path, target: &Path) -> io::Result<()> {
        if Self::read(data, target)? != self {
            return Err(io::Error::other(
                "the restore destination or its parent changed",
            ));
        }
        Ok(())
    }

    fn after_open(self, data: &Path, target: &Path, shared_memory: bool) -> io::Result<Self> {
        let current = Self::read(data, target)?;
        if current == self {
            return Ok(self);
        }
        let sqlite = match (self.original, current.original) {
            (None, Some(Selection::File { size, .. })) => {
                if shared_memory {
                    size > 0
                } else {
                    size == 0
                }
            }
            (
                Some(Selection::File {
                    identity: before, ..
                }),
                Some(Selection::File {
                    identity: after, ..
                }),
            ) => shared_memory && before == after,
            _ => false,
        };
        if sqlite && self.parent == current.parent && self.missing == 0 {
            return Ok(current);
        }
        Err(io::Error::other(
            "the restore destination changed during preflight",
        ))
    }

    // A guest profile is still in a separate slot during its children's uploads.
    pub(super) fn under_profile(mut self, profile: DirectoryIdentity) -> io::Result<Self> {
        if self.missing != 1 || self.original.is_some() || profile.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.missing = 0;
        self.parent = profile;
        Ok(self)
    }

    pub(super) fn require_parent(self, target: &Path) -> io::Result<()> {
        if self.missing != 0 || DirectoryIdentity::read(self.ancestor(target)?)? != self.parent {
            return Err(io::Error::other("the restore destination's parent changed"));
        }
        Ok(())
    }

    /// Create a missing branch once. A later sibling may use only the
    /// parent created by this restore, never one that appeared independently.
    pub(super) fn prepare_parent(
        self,
        data: &Path,
        target: &Path,
        created: &mut BTreeMap<PathBuf, DirectoryIdentity>,
    ) -> io::Result<Option<Self>> {
        if self.missing == 0 {
            return Ok(None);
        }
        check_restore_path(data, target)?;
        if DirectoryIdentity::read(self.ancestor(target)?)? != self.parent
            || Selection::read(target)? != self.original
        {
            return Err(io::Error::other("the destination changed while staging"));
        }
        let mut parent = self.ancestor(target)?.to_owned();
        let mut expected = self.parent;
        let branch = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        for part in branch.strip_prefix(&parent).map_err(io::Error::other)? {
            let held = HeldFolder::open(&parent)?;
            if DirectoryIdentity::read(&parent)? != expected {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let child = parent.join(part);
            expected = if let Some(identity) = created.get(&child) {
                *identity
            } else {
                held.create_private_child(&parent, part)?;
                flush_folder(&parent)?;
                let identity = DirectoryIdentity::read(&child)?;
                created.insert(child.clone(), identity);
                identity
            };
            held.require_named_entry(&parent)?;
            parent = child;
        }
        let complete = Self {
            original: self.original,
            parent: expected,
            missing: 0,
        };
        complete.require(data, target)?;
        Ok(Some(complete))
    }
}

/// Validate both the type and the actual parent in which a replacement will be published.
/// Probe the nearest existing parent without creating any missing branch.
pub fn check_restore_destination(data: &Path, target: &Path, directory: bool) -> io::Result<()> {
    let selected = Plan::read(data, target)?;
    let first = target
        .strip_prefix(data)
        .map_err(io::Error::other)?
        .iter()
        .next()
        .ok_or(io::ErrorKind::InvalidInput)?;
    check_mounts(&data.join(first))?;
    if let Some(entry) = selected.original
        && matches!(entry, Selection::Folder(_)) != directory
    {
        return Err(io::Error::other(
            "the restore destination has the wrong type",
        ));
    }
    let parent = selected.ancestor(target)?;
    let held = HeldFolder::open(parent)?;
    held.require_named_entry(parent)?;
    tempfile::NamedTempFile::new_in(parent)?.close()?;
    held.require_named_entry(parent)?;
    selected.require(data, target)
}

/// A rename changes a file's metadata change time. Its identity, size and write
/// time must agree across the move, including when a restart resumes a rollback.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Selection {
    Folder(DirectoryIdentity),
    File {
        identity: EntryIdentity,
        size: u64,
        modified: i128,
    },
}

impl Selection {
    pub(super) fn read(path: &Path) -> io::Result<Option<Self>> {
        let Some(entry) = entry_identity(path).none_if_missing()? else {
            return Ok(None);
        };
        if entry.is_folder {
            let identity = entry.directory_identity(path)?;
            if identity.is_ambiguous() {
                return Err(io::ErrorKind::Unsupported.into());
            }
            return Ok(Some(Self::Folder(identity)));
        }
        if !entry.metadata.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let facts = file_facts(path)?;
        if entry.identity != facts.identity || facts.link_count != 1 {
            return Err(io::Error::other("the restore file has another owner"));
        }
        Ok(Some(Self::File {
            identity: facts.identity,
            size: facts.size,
            modified: facts.modified,
        }))
    }

    pub(super) fn require(self, path: &Path) -> io::Result<()> {
        if Self::read(path)? != Some(self) {
            return Err(io::Error::other("a selected restore entry changed"));
        }
        Ok(())
    }
}
