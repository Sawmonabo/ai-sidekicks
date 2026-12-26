//! Flush the new branch while listing the worktree and its record. Copied
//! payloads and the checkout pointer were flushed before publication. Git
//! can still have rewritten the record, including its index, in the meantime.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::WalkBuilder;
use sidekicks_platforms::{DirectoryIdentity, FileFacts, entry_identity, flush_file, flush_folder};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use tokio::task::JoinError;

use super::objects::RestoredObjects;
use super::record::TakenRecord;
use crate::git::GIT_ENTRY_NAME;
use crate::git::worktree::flush::{DiskFlushError, DiskWrite, flush_to_disk};
use crate::git::worktree::kept_copy::folder_move::FolderPlacement;
use crate::git::worktree::kept_copy::original::compare_entry;
use crate::git::worktree::kept_copy::{KEPT_RECORD_ENTRY, is_watch_entry};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;

// A reftable repository keeps every ref in the tables under this folder, which no other ref store
// makes; the list names the tables in order.
const REFTABLE_FOLDER_NAME: &str = "reftable";
const TABLE_LIST_FILE_NAME: &str = "tables.list";
// The list changes between a pass's read and its check only when a ref write lands in that window,
// rare even twice.
const REF_TABLE_PASS_LIMIT: u32 = 3;
const PACKED_REFS_FILE_NAME: &str = "packed-refs";
const REFLOG_FOLDER_NAME: &str = "logs";
const REFS_FOLDER_NAME: &str = "refs";

/// One flush of what a put-back wrote that failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PutBackFlushError {
    /// The flush of files and folders failed.
    #[error(transparent)]
    Disk(#[from] SettleFailures<DiskFlushError>),
    /// A file or folder could not be read or flushed.
    #[error("{} could not be read or flushed", path.display())]
    File {
        /// The entry.
        path: PathBuf,
        /// The failure.
        #[source]
        source: io::Error,
    },
    /// A folder written could not be listed.
    #[error("{} could not be listed to flush it", folder.display())]
    List {
        /// The folder.
        folder: PathBuf,
        /// The walk's failure.
        #[source]
        source: ignore::Error,
    },
    /// The ref tables kept changing while they were flushed.
    #[error("the ref tables in {} kept changing while they were flushed", folder.display())]
    TablesChanging {
        /// The reftable folder.
        folder: PathBuf,
    },
    /// A blocking task ended before it finished.
    #[error("a put-back's flush ended before it finished")]
    Interrupted(#[source] JoinError),
}

enum Selection {
    Record(PathBuf),
    Tree(FolderPlacement, FileFacts),
}

/// What a put-back wrote, which it flushes before the caller records the tree.
pub(super) struct PutBackWrites<'a> {
    /// The source of the copied record, including any legitimate symlinks.
    pub(super) kept_folder: &'a Path,
    /// The folder the tree went to.
    pub(super) target_folder: &'a Path,
    /// The placed tree, before Git refreshed the index.
    pub(super) landed: DirectoryIdentity,
    /// The flushed and verified checkout pointer.
    pub(super) pointer: FileFacts,
    /// The record the put-back took.
    pub(super) record: &'a TakenRecord,
    /// The reserved record directory, independent of Git's edits inside it.
    pub(super) reserved_record: DirectoryIdentity,
    /// Whether the tree was renamed or copied into its folder.
    pub(super) placement: FolderPlacement,
    /// The objects copied into the repository.
    pub(super) restored: &'a RestoredObjects,
    /// The repository's git common folder.
    pub(super) common_folder: &'a Path,
    /// The branch the put-back made, if any.
    pub(super) new_branch: Option<&'a str>,
}

/// Flushes everything `writes` names, each file and the folder that names it. Fails with every
/// flush's failure once all have settled.
pub(super) async fn flush_put_back_writes(
    writes: PutBackWrites<'_>,
) -> Result<(), SettleFailures<PutBackFlushError>> {
    // The branch is flushed while the rest is listed, so a ref write elsewhere in the repository
    // has the least time to move it.
    let (record, tree, ()) = settle_all(
        tokio::join!(
            list_folder_entries(
                &writes.record.record_folder,
                writes.reserved_record,
                Selection::Record(writes.kept_folder.join(KEPT_RECORD_ENTRY)),
            ),
            list_folder_entries(
                writes.target_folder,
                writes.landed,
                Selection::Tree(writes.placement, writes.pointer),
            ),
            async {
                match writes.new_branch {
                    Some(branch) => flush_new_branch(writes.common_folder, branch).await,
                    None => Ok(()),
                }
            },
        ),
        "flushing the put-back",
    )?;
    // Object bytes were flushed on publication. Their directory entries
    // still need the same parents, including externally configured stores.
    let object_folders = writes
        .restored
        .folders
        .iter()
        .map(|(path, (root, identity))| {
            (path.clone(), DiskWrite::Folder(Arc::clone(root), *identity))
        });
    let folders = [
        writes.target_folder.parent().map(Path::to_path_buf),
        writes.record.record_folder.parent().map(Path::to_path_buf),
        writes
            .record
            .is_records_folder_made
            .then(|| writes.common_folder.to_path_buf()),
    ]
    .into_iter()
    .flatten();
    flush_to_disk(
        record.into_iter().chain(tree).chain(object_folders),
        folders,
    )
    .await
    .map_err(|failure| SettleFailures::One(PutBackFlushError::Disk(failure)))
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> PutBackFlushError {
    let path = path.to_path_buf();
    move |source| PutBackFlushError::File { path, source }
}

// Pin the expected root before listing. A renamed tree only needs its own
// directory flushed. A copied tree also needs each newly made directory.
async fn list_folder_entries(
    folder: &Path,
    expected: DirectoryIdentity,
    selection: Selection,
) -> Result<Vec<(PathBuf, DiskWrite)>, PutBackFlushError> {
    let folder = folder.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let root = Arc::new(CopyRoot::open(&folder).map_err(at(&folder))?);
        let selected = DirectoryIdentity::read(&folder).map_err(at(&folder))?;
        if selected != expected {
            return Err(at(&folder)(io::ErrorKind::InvalidData.into()));
        }
        let mut entries = vec![(
            folder.clone(),
            DiskWrite::Folder(Arc::clone(&root), selected),
        )];
        if let Selection::Tree(placement, pointer) = selection {
            let path = folder.join(GIT_ENTRY_NAME);
            let held = root.folder(&folder).map_err(at(&folder))?;
            let (_, current) = held
                .open_isolated_file(&folder, Path::new(GIT_ENTRY_NAME))
                .map_err(at(&path))?
                .ok_or_else(|| at(&path)(io::ErrorKind::NotFound.into()))?;
            if current != pointer {
                return Err(at(&path)(io::ErrorKind::InvalidData.into()));
            }
            if placement == FolderPlacement::Renamed {
                return Ok(entries);
            }
        }
        let saved = match &selection {
            Selection::Tree(..) => None,
            Selection::Record(kept) => Some((kept, CopyRoot::open(kept).map_err(at(kept))?)),
        };
        let records = saved.is_some();
        let walk = WalkBuilder::new(&folder)
            .standard_filters(false)
            .follow_links(false)
            .filter_entry(move |entry| {
                if !records || entry.depth() != 1 {
                    return true;
                }
                // The live watch socket and cookies belong to Git's watcher.
                let Some(parent) = entry.path().parent() else {
                    return true;
                };
                !matches!(is_watch_entry(parent, entry.file_name()), Ok(true))
            })
            .build();
        for entry in walk {
            let entry = entry.map_err(|source| PutBackFlushError::List {
                folder: folder.clone(),
                source,
            })?;
            if entry.depth() == 0 {
                continue;
            }
            let path = entry.path();
            let Some(kind) = entry.file_type() else {
                return Err(at(path)(io::ErrorKind::InvalidData.into()));
            };
            if let Some((kept, source)) = &saved {
                let live = entry_identity(path).map_err(at(path))?;
                if kind != live.metadata.file_type() {
                    return Err(at(path)(io::ErrorKind::InvalidData.into()));
                }
                if kind.is_file() {
                    // The index was flushed by identity before its final
                    // stamp was recorded. A second flush could change it.
                    if entry.depth() == 1 && entry.file_name() == INDEX_FILE_NAME {
                        continue;
                    }
                    let write = DiskWrite::File(Arc::clone(&root), live.identity);
                    entries.push((entry.into_path(), write));
                    continue;
                }
                let relative = path
                    .strip_prefix(&folder)
                    .expect("a record entry is under its root");
                check_nonfile(&folder, &root, kept, source, relative, live.is_folder)
                    .map_err(at(path))?;
            }
            if kind.is_dir() {
                let directory = DirectoryIdentity::read(path).map_err(at(path))?;
                entries.push((
                    entry.into_path(),
                    DiskWrite::Folder(Arc::clone(&root), directory),
                ));
            }
        }
        root.folder(&folder).map_err(at(&folder))?;
        Ok(entries)
    })
    .await
    .map_err(PutBackFlushError::Interrupted)?
}

// Git can add folders. It cannot replace a regular record with a folder
// or a special entry. Only an unchanged symlink from the saved record is
// carried through, without opening its target.
fn check_nonfile(
    record: &Path,
    root: &CopyRoot,
    kept: &Path,
    source: &CopyRoot,
    relative: &Path,
    directory: bool,
) -> io::Result<()> {
    if matches!(
        relative.to_str(),
        Some(
            INDEX_FILE_NAME
                | RECORD_GITDIR_FILE_NAME
                | RECORD_COMMONDIR_FILE_NAME
                | RECORD_LOCK_FILE_NAME
        )
    ) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let current = root.folder(&record.join(parent))?;
    let previous = source.folder_if_present(&kept.join(parent))?;
    if directory {
        if previous.is_some()
            && entry_identity(&kept.join(relative))
                .none_if_missing()?
                .is_some_and(|entry| !entry.is_folder)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
    } else {
        let held = previous.ok_or(io::ErrorKind::InvalidData)?;
        compare_entry(record, kept, relative)?;
        held.require_named_entry(&kept.join(parent))?;
    }
    current.require_named_entry(&record.join(parent))
}

// Flushes where git wrote the new branch: the ref tables of a reftable repository, else the
// branch's own ref file.
async fn flush_new_branch(common_folder: &Path, branch: &str) -> Result<(), PutBackFlushError> {
    let (common_folder, branch) = (common_folder.to_path_buf(), branch.to_owned());
    tokio::task::spawn_blocking(move || {
        let reftable_folder = common_folder.join(REFTABLE_FOLDER_NAME);
        if reftable_folder.try_exists().map_err(at(&reftable_folder))? {
            flush_ref_tables(&reftable_folder)
        } else {
            flush_loose_branch_ref(&common_folder, &branch)
        }
    })
    .await
    .map_err(PutBackFlushError::Interrupted)?
}

// Flushes each table the list names, then the list, then reads the list again. A ref write
// elsewhere can compact the tables meanwhile into a new table that holds the branch, so a pass
// repeats while the list names a table not yet flushed, and the folder is flushed last.
fn flush_ref_tables(reftable_folder: &Path) -> Result<(), PutBackFlushError> {
    let table_list = reftable_folder.join(TABLE_LIST_FILE_NAME);
    let read_table_list = || -> Result<Vec<String>, PutBackFlushError> {
        Ok(fs::read_to_string(&table_list)
            .map_err(at(&table_list))?
            .lines()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    };
    let mut flushed_tables = Vec::new();
    let mut tables = read_table_list()?;
    for _ in 0..REF_TABLE_PASS_LIMIT {
        let unflushed_tables = tables
            .iter()
            .filter(|table| !flushed_tables.contains(*table))
            .cloned()
            .collect::<Vec<_>>();
        for table in unflushed_tables {
            // A table compacted away mid-flush is gone, and the list read after this pass no
            // longer names it.
            if flush_unless_gone(&reftable_folder.join(&table))? {
                flushed_tables.push(table);
            }
        }
        flush_file(&table_list).map_err(at(&table_list))?;
        tables = read_table_list()?;
        if tables.iter().all(|table| flushed_tables.contains(table)) {
            return flush_folder(reftable_folder).map_err(at(reftable_folder));
        }
    }
    Err(PutBackFlushError::TablesChanging {
        folder: reftable_folder.to_path_buf(),
    })
}

// Flushes the branch's ref file and, when git keeps one, its reflog, each with its folders. A ref
// file gone, before its flush or after it, was packed into `packed-refs` since git wrote it (`git
// gc --auto` packs refs), so that file and the folder that names it are flushed as well.
fn flush_loose_branch_ref(common_folder: &Path, branch: &str) -> Result<(), PutBackFlushError> {
    let branch_ref = format!("{BRANCH_REF_PREFIX}{branch}");
    let ref_file = common_folder.join(&branch_ref);
    let reflog_file = common_folder.join(REFLOG_FOLDER_NAME).join(&branch_ref);
    let refs_folder = common_folder.join(REFS_FOLDER_NAME);
    let is_ref_flushed = flush_unless_gone(&ref_file)?;
    let mut folders = Vec::new();
    if is_ref_flushed {
        folders.extend(folders_below(&ref_file, &refs_folder));
    }
    if flush_unless_gone(&reflog_file)? {
        folders.extend(folders_below(&reflog_file, common_folder));
    }
    for folder in folders {
        flush_folder(folder).map_err(at(folder))?;
    }
    if !is_ref_flushed || !ref_file.try_exists().map_err(at(&ref_file))? {
        let packed_refs = common_folder.join(PACKED_REFS_FILE_NAME);
        flush_file(&packed_refs).map_err(at(&packed_refs))?;
        flush_folder(common_folder).map_err(at(common_folder))?;
    }
    Ok(())
}

// Flushes the file at `path`, answering `false` when it is gone.
fn flush_unless_gone(path: &Path) -> Result<bool, PutBackFlushError> {
    Ok(flush_file(path)
        .none_if_missing()
        .map_err(at(path))?
        .is_some())
}

// The folders that hold `path`, from its own up to, not including, `top`.
fn folders_below<'a>(path: &'a Path, top: &'a Path) -> impl Iterator<Item = &'a Path> {
    path.ancestors()
        .skip(1)
        .take_while(move |folder| *folder != top && folder.starts_with(top))
}
