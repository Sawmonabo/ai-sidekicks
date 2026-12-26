//! The pack and LFS objects a put-back copies from the kept copy back into the repository, and
//! their removal when the put-back is undone.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::{DirectoryIdentity, FileFacts, HeldFolder};
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};

use super::undo::PutBackUndoError;
use super::{PutBackStepError, at};
use crate::git::worktree::kept_copy::saved_state::{is_lfs_id, lfs_object_path};
use crate::git::worktree::kept_copy::{KEPT_LFS_ENTRY, KEPT_OBJECTS_ENTRY};

// The extension of a pack's index, the file whose presence makes git read the pack.
const PACK_INDEX_EXTENSION: &str = "idx";

/// A file actually published by this put-back. Never enroll a competing creation
/// in rollback, including a race lost after the source was opened.
#[derive(Debug)]
pub(super) struct RestoredObject {
    path: PathBuf,
    root: Arc<CopyRoot>,
    facts: FileFacts,
}

#[derive(Debug, Default)]
pub(super) struct RestoredObjects {
    pub(super) files: Vec<RestoredObject>,
    pub(super) folders: HashMap<PathBuf, (Arc<CopyRoot>, DirectoryIdentity)>,
}

impl RestoredObjects {
    // The same shard can receive several objects. Save its first selection
    // and refuse to continue if another folder replaces it between writes.
    fn remember(
        &mut self,
        root: &Arc<CopyRoot>,
        parent: &Path,
        held: &HeldFolder,
    ) -> Result<(), PutBackStepError> {
        let (_, identity) = self.folders.entry(parent.to_owned()).or_insert((
            Arc::clone(root),
            DirectoryIdentity::read(parent).map_err(at(parent))?,
        ));
        held.require_identity(parent, *identity).map_err(at(parent))
    }
}

// Remove indexes before their packs. An object already gone needs no removal.
pub(super) async fn remove_restored_objects(files: Vec<RestoredObject>) -> Vec<PutBackUndoError> {
    let Some(first) = files.first() else {
        return Vec::new();
    };
    let path = first.path.clone();
    tokio::task::spawn_blocking(move || {
        let mut failures = Vec::new();
        for object in files.into_iter().rev() {
            if let Err(source) = object.root.remove_copy(&object.path, object.facts) {
                failures.push(PutBackUndoError::File {
                    path: object.path,
                    source,
                });
            }
        }
        failures
    })
    .await
    .unwrap_or_else(|error| {
        vec![PutBackUndoError::File {
            path,
            source: io::Error::other(error),
        }]
    })
}

// Restore packs and LFS objects across volumes. A previous object stays where it is.
pub(super) async fn restore_objects(
    kept_folder: &Path,
    common_folder: &Path,
    lfs_store: &Path,
) -> (RestoredObjects, Result<(), PutBackStepError>) {
    let kept_folder = kept_folder.to_owned();
    let common_folder = common_folder.to_owned();
    let lfs_store = lfs_store.to_owned();
    let restoring = tokio::task::spawn_blocking(move || {
        let mut restored = RestoredObjects::default();
        let outcome = copy_kept_objects(&kept_folder, &common_folder, &lfs_store, &mut restored);
        (restored, outcome)
    })
    .await;
    match restoring {
        Ok(restored) => restored,
        Err(failure) => (
            RestoredObjects::default(),
            Err(PutBackStepError::Interrupted(failure)),
        ),
    }
}

// Publish indexes last, so Git cannot read the new pack before it is complete.
fn copy_kept_objects(
    kept: &Path,
    common: &Path,
    lfs_store: &Path,
    restored: &mut RestoredObjects,
) -> Result<(), PutBackStepError> {
    let from = CopyRoot::open(kept).map_err(at(kept))?;
    let repository = Arc::new(CopyRoot::open(common).map_err(at(common))?);
    let kept_objects = kept.join(KEPT_OBJECTS_ENTRY);
    let pack_folder = common.join("objects").join("pack");
    if let Some((packs, mut pack_names)) = read_entry_names(&from, &kept_objects)? {
        pack_names
            .sort_by_key(|name| Path::new(name).extension() == Some(PACK_INDEX_EXTENSION.as_ref()));
        for name in pack_names {
            restore_object(
                &from,
                &packs,
                &kept_objects.join(&name),
                &repository,
                &pack_folder.join(&name),
                restored,
            )?;
        }
    }
    let kept_lfs = kept.join(KEPT_LFS_ENTRY);
    let Some((objects, names)) = read_entry_names(&from, &kept_lfs)? else {
        return Ok(());
    };
    if names.is_empty() {
        return Ok(());
    }
    // lfs.storage can explicitly designate a location outside the repository.
    let mut root = lfs_store;
    while !root.try_exists().map_err(at(root))? {
        root = root
            .parent()
            .ok_or_else(|| at(lfs_store)(io::ErrorKind::NotFound.into()))?;
    }
    let lfs = Arc::new(CopyRoot::open(root).map_err(at(root))?);
    for name in names {
        let id = name
            .to_str()
            .filter(|id| is_lfs_id(id))
            .ok_or_else(|| at(&kept_lfs)(io::ErrorKind::InvalidData.into()))?;
        restore_object(
            &from,
            &objects,
            &kept_lfs.join(&name),
            &lfs,
            &lfs_object_path(lfs_store, id),
            restored,
        )?;
    }
    Ok(())
}

// Listing consumes a handle. Keep the same directory selected through the
// last object, even when a replacement contains all the same names.
fn read_entry_names(
    root: &CopyRoot,
    folder: &Path,
) -> Result<Option<(CopyRoot, Vec<OsString>)>, PutBackStepError> {
    let Some(held) = root.folder_if_present(folder).map_err(at(folder))? else {
        return Ok(None);
    };
    let identity = DirectoryIdentity::read(folder).map_err(at(folder))?;
    held.require_identity(folder, identity)
        .map_err(at(folder))?;
    let listing = root.folder(folder).map_err(at(folder))?;
    listing
        .require_identity(folder, identity)
        .map_err(at(folder))?;
    let names = listing
        .entry_names()
        .map_err(at(folder))?
        .collect::<io::Result<_>>()
        .map_err(at(folder))?;
    root.folder(folder).map_err(at(folder))?;
    let selected = CopyRoot::from_held(folder, held).map_err(at(folder))?;
    Ok(Some((selected, names)))
}

// Never register a temporary name or a pre-existing object for undo.
fn restore_object(
    kept: &CopyRoot,
    from: &CopyRoot,
    source: &Path,
    to: &Arc<CopyRoot>,
    target: &Path,
    restored: &mut RestoredObjects,
) -> Result<(), PutBackStepError> {
    let source_folder = source.parent().expect("a kept object has a parent");
    kept.folder(source_folder).map_err(at(source_folder))?;
    let file = from.source(source).map_err(at(source))?;
    let parent = target.parent().expect("an object has a parent");
    let name = Path::new(target.file_name().expect("an object has a name"));
    make_missing_folders(to, target, restored)?;
    let held = to.folder(parent).map_err(at(parent))?;
    let existing = || {
        held.open_isolated_file(parent, name)
            .map(|opened| opened.is_some())
    };
    if existing().map_err(at(target))? {
        return Ok(());
    }
    restored.remember(to, parent, &held)?;
    match file.clone_or_copy(to, target, CopyPolicy::Create, || {
        held.require_named_entry(parent)?;
        kept.folder(source_folder).map(drop)
    }) {
        Ok(copy) => restored.files.push(RestoredObject {
            root: Arc::clone(to),
            path: target.to_owned(),
            facts: copy.into_readable_facts(to).map_err(at(target))?,
        }),
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && existing().map_err(at(target))? => {}
        Err(error) => return Err(at(target)(error)),
    }
    Ok(())
}

// Makes each missing folder above `target`, outermost first, naming each in `restored`.
fn make_missing_folders(
    root: &Arc<CopyRoot>,
    target: &Path,
    restored: &mut RestoredObjects,
) -> Result<(), PutBackStepError> {
    if let Some(folder) = target.parent() {
        let mut missing = Vec::new();
        for ancestor in folder.ancestors() {
            if ancestor.try_exists().map_err(at(ancestor))? {
                break;
            }
            missing.push(ancestor.to_path_buf());
        }
        for made in missing.into_iter().rev() {
            let parent = made.parent().expect("an object folder has a parent");
            let held = root.folder(parent).map_err(at(parent))?;
            match fs::create_dir(&made) {
                Ok(()) => restored.remember(root, parent, &held)?,
                Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {}
                Err(failure) => return Err(at(&made)(failure)),
            }
        }
    }
    Ok(())
}
