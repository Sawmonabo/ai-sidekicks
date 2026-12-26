//! Flush the new branch while listing the worktree and its record. Copied
//! payloads and the checkout pointer were flushed before publication. Git
//! can still have rewritten the record, including its index, in the meantime.

use std::collections::HashMap;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::WalkBuilder;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, entry_identity, file_facts_of,
};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use tokio::task::JoinError;

use super::objects::RestoredObjects;
use super::placement::Placement;
use super::record::TakenRecord;
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::GIT_OUTPUT_MAX_BYTES;
use crate::git::worktree::flush::{DiskFlushError, DiskWrite, flush_to_disk};
use crate::git::worktree::kept_copy::folder_move::FolderPlacement;
use crate::git::worktree::kept_copy::original::compare_entry;
use crate::git::worktree::kept_copy::{KEPT_RECORD_ENTRY, KEPT_REF_STORE_ENTRY, is_watch_entry};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
    common_folder_of_record,
};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::tree_records::ownership::REPOSITORY_CONFIG;

// Git's reftable backend lists its tables in order under this directory.
const REFTABLE_FOLDER_NAME: &str = "reftable";
const TABLE_LIST_FILE_NAME: &str = "tables.list";
// The list changes between a pass's read and its check only when a ref write lands in that window,
// rare even twice.
const REF_TABLE_PASS_LIMIT: u32 = 3;
const PACKED_REFS_FILE_NAME: &str = "packed-refs";
const REFLOG_FOLDER_NAME: &str = "logs";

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
    Refs(PathBuf),
    Tree(FolderPlacement, FileFacts),
}

/// What a put-back wrote, which it flushes before the caller records the tree.
pub(super) struct PutBackWrites<'a> {
    /// The source of the copied record, including any legitimate symlinks.
    pub(super) kept_folder: &'a Path,
    /// The folder the tree went to.
    pub(super) target_folder: &'a Path,
    /// The flushed and verified checkout pointer.
    pub(super) pointer: FileFacts,
    /// The record the put-back took.
    pub(super) record: &'a TakenRecord,
    /// The landed tree, its record and any separate refs before unlocking.
    pub(super) reserved: &'a Placement,
    /// The separate worktree refs, where Git uses a payload store.
    pub(super) refs: Option<&'a Path>,
    /// The new Git config when the repository enabled relative links.
    pub(super) config: Option<EntryIdentity>,
    /// The backend named by the common config, independent of leftover files.
    pub(super) reftable: bool,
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
    let (record, tree, refs) = settle_all(
        tokio::join!(
            list_folder_entries(
                &writes.record.record_folder,
                writes.reserved.record,
                Selection::Record(writes.kept_folder.join(KEPT_RECORD_ENTRY)),
            ),
            list_folder_entries(
                writes.target_folder,
                writes.reserved.tree,
                Selection::Tree(writes.placement, writes.pointer),
            ),
            flush_repository(&writes),
        ),
        "flushing the put-back",
    )?;
    // Object bytes were flushed on publication. Their directory entries
    // still need the same parents, including externally configured stores.
    flush_to_disk(
        record
            .into_iter()
            .chain(tree)
            .chain(refs)
            .chain(writes.restored.folders.entries())
            .chain(writes.record.parents.entries()),
    )
    .await
    .map_err(|failure| SettleFailures::One(PutBackFlushError::Disk(failure)))
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> PutBackFlushError {
    let path = path.to_path_buf();
    move |source| PutBackFlushError::File { path, source }
}

// Git writes a shared branch in its configured store. The per-tree
// record can have its own directory in that same store.
async fn flush_repository(
    writes: &PutBackWrites<'_>,
) -> Result<Vec<(PathBuf, DiskWrite)>, PutBackFlushError> {
    let common = writes.common_folder.to_owned();
    let parents = Arc::clone(&writes.record.parents);
    let refs = writes.refs.map(Path::to_owned);
    let expected = writes.reserved.refs;
    let config = writes.config;
    let branch = writes.new_branch.map(str::to_owned);
    let reftable = writes.reftable;
    tokio::task::spawn_blocking(move || {
        let selected = |folder: &Path| parents.selected(folder).map_err(at(folder));
        if let Some(identity) = config {
            let path = common.join(REPOSITORY_CONFIG);
            selected(&common)?
                .flush_regular_file(&common, Path::new(REPOSITORY_CONFIG), identity)
                .map_err(at(&path))?;
        }
        let store = match (refs.as_deref(), expected) {
            (Some(folder), Some(identity)) => {
                let parent = folder.parent().expect("a worktree refs folder has a name");
                if selected(parent)?.identity().map_err(at(parent))? != identity.parent {
                    return Err(at(parent)(io::ErrorKind::InvalidData.into()));
                }
                common_folder_of_record(folder).expect("a per-worktree store has a root")
            }
            (None, None) => &common,
            _ => return Err(at(&common)(io::ErrorKind::InvalidData.into())),
        };
        if let Some(branch) = branch {
            let root = CopyRoot::from_held(store, selected(store)?).map_err(at(store))?;
            if reftable {
                let tables = store.join(REFTABLE_FOLDER_NAME);
                let held = root.folder(&tables).map_err(at(&tables))?;
                flush_ref_tables(&tables, &held)?;
            } else {
                flush_loose_branch_ref(&root, store, &branch)?;
            }
            root.folder(store).map_err(at(store))?;
        }
        Ok(())
    })
    .await
    .map_err(PutBackFlushError::Interrupted)??;
    if let (Some(folder), Some(identity)) = (writes.refs, expected) {
        list_folder_entries(
            folder,
            identity.folder,
            Selection::Refs(writes.kept_folder.join(KEPT_REF_STORE_ENTRY)),
        )
        .await
    } else {
        Ok(Vec::new())
    }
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
            Selection::Record(kept) => Some((kept, Some(CopyRoot::open(kept).map_err(at(kept))?))),
            Selection::Refs(kept) => {
                Some((kept, CopyRoot::open_if_present(kept).map_err(at(kept))?))
            }
        };
        let records = matches!(&selection, Selection::Record(_));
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
                    if records && entry.depth() == 1 && entry.file_name() == INDEX_FILE_NAME {
                        continue;
                    }
                    let write = DiskWrite::File(Arc::clone(&root), live.identity);
                    entries.push((entry.into_path(), write));
                    continue;
                }
                let relative = path
                    .strip_prefix(&folder)
                    .expect("a record entry is under its root");
                check_nonfile(
                    &folder,
                    &root,
                    kept,
                    source.as_ref(),
                    relative,
                    live.is_folder,
                    records,
                )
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
    source: Option<&CopyRoot>,
    relative: &Path,
    directory: bool,
    records: bool,
) -> io::Result<()> {
    if records
        && matches!(
            relative.to_str(),
            Some(
                INDEX_FILE_NAME
                    | RECORD_GITDIR_FILE_NAME
                    | RECORD_COMMONDIR_FILE_NAME
                    | RECORD_LOCK_FILE_NAME
            )
        )
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let current = root.folder(&record.join(parent))?;
    let previous = source
        .map(|root| root.folder_if_present(&kept.join(parent)))
        .transpose()?
        .flatten();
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

// Flushes each table the list names, then the list, then reads the list again. A ref write
// elsewhere can compact the tables meanwhile into a new table that holds the branch, so a pass
// repeats while the list names a table not yet flushed, and the folder is flushed last.
fn flush_ref_tables(reftable_folder: &Path, held: &HeldFolder) -> Result<(), PutBackFlushError> {
    let table_list = reftable_folder.join(TABLE_LIST_FILE_NAME);
    let read_table_list = || -> io::Result<(Vec<String>, EntryIdentity)> {
        let (file, facts) = held
            .open_isolated_file(reftable_folder, Path::new(TABLE_LIST_FILE_NAME))?
            .ok_or(io::ErrorKind::NotFound)?;
        let mut contents = String::new();
        (&file)
            .take(GIT_OUTPUT_MAX_BYTES as u64 + 1)
            .read_to_string(&mut contents)?;
        if contents.len() > GIT_OUTPUT_MAX_BYTES || file_facts_of(&file)? != facts {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut tables = Vec::new();
        for name in contents.lines().filter(|name| !name.is_empty()) {
            if Path::new(name).file_name() != Some(name.as_ref()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            tables.push(name.to_owned());
        }
        Ok((tables, facts.identity))
    };
    let mut flushed_tables = HashMap::new();
    let (mut tables, mut list) = read_table_list().map_err(at(&table_list))?;
    for _ in 0..REF_TABLE_PASS_LIMIT {
        for table in &tables {
            if flushed_tables.contains_key(table) {
                continue;
            }
            // A table compacted away mid-flush is gone, and the list read after this pass no
            // longer names it.
            if let Some(identity) = flush_unless_gone(held, reftable_folder, Path::new(table))
                .map_err(at(&reftable_folder.join(table)))?
            {
                flushed_tables.insert(table.clone(), identity);
            }
        }
        let current =
            held.flush_regular_file(reftable_folder, Path::new(TABLE_LIST_FILE_NAME), list);
        let previous = list;
        (tables, list) = read_table_list().map_err(at(&table_list))?;
        if let Err(error) = current
            && (list == previous
                || !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ))
        {
            return Err(at(&table_list)(error));
        }
        if list == previous {
            for table in &tables {
                let current = held
                    .open_isolated_file(reftable_folder, Path::new(table))
                    .map_err(at(&reftable_folder.join(table)))?
                    .map(|(_, facts)| facts.identity);
                if current != flushed_tables.get(table).copied() {
                    flushed_tables.remove(table);
                }
            }
            if tables
                .iter()
                .all(|table| flushed_tables.contains_key(table))
            {
                return held.flush(reftable_folder).map_err(at(reftable_folder));
            }
        }
    }
    Err(PutBackFlushError::TablesChanging {
        folder: reftable_folder.to_path_buf(),
    })
}

// A missing loose ref may have been packed. Flush the alternate file
// in that case. Only Git's final ref lookup can confirm the branch.
fn flush_loose_branch_ref(
    root: &CopyRoot,
    store: &Path,
    branch: &str,
) -> Result<(), PutBackFlushError> {
    let branch_ref = format!("{BRANCH_REF_PREFIX}{branch}");
    let ref_file = store.join(&branch_ref);
    let reflog_file = store.join(REFLOG_FOLDER_NAME).join(&branch_ref);
    let flush = |path: &Path| -> io::Result<Option<EntryIdentity>> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let Some(held) = root.folder_if_present(parent)? else {
            return Ok(None);
        };
        let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let Some(identity) = flush_unless_gone(&held, parent, name)? else {
            return Ok(None);
        };
        for directory in folders_below(path, store) {
            root.folder(directory)?.flush(directory)?;
        }
        held.require_named_entry(parent)?;
        Ok(Some(identity))
    };
    let flushed = flush(&ref_file).map_err(at(&ref_file))?;
    let _log = flush(&reflog_file).map_err(at(&reflog_file))?;
    let parent = ref_file.parent().expect("a branch has a refs folder");
    let current = root
        .folder_if_present(parent)
        .map_err(at(parent))?
        .map(|held| {
            held.open_isolated_file(
                parent,
                Path::new(ref_file.file_name().expect("a branch has a name")),
            )
        })
        .transpose()
        .map_err(at(&ref_file))?
        .flatten();
    if let Some((_, facts)) = current {
        if Some(facts.identity) != flushed {
            return Err(at(&ref_file)(io::ErrorKind::InvalidData.into()));
        }
    } else {
        let packed_refs = store.join(PACKED_REFS_FILE_NAME);
        if flush(&packed_refs).map_err(at(&packed_refs))?.is_none() {
            return Err(at(&packed_refs)(io::ErrorKind::NotFound.into()));
        }
    }
    Ok(())
}

// A missing branch or table can have been compacted. Displacement and
// links always fail, including when another file occupies the same name.
fn flush_unless_gone(
    held: &HeldFolder,
    folder: &Path,
    name: &Path,
) -> io::Result<Option<EntryIdentity>> {
    let Some((_, facts)) = held.open_isolated_file(folder, name)? else {
        return Ok(None);
    };
    match held.flush_regular_file(folder, name, facts.identity) {
        Ok(()) => Ok(Some(facts.identity)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            held.require_named_entry(folder)?;
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

// The folders that hold `path`, from its own up to, not including, `top`.
fn folders_below<'a>(path: &'a Path, top: &'a Path) -> impl Iterator<Item = &'a Path> {
    path.ancestors()
        .skip(1)
        .take_while(move |folder| *folder != top && folder.starts_with(top))
}
