//! Git's records of a tree the daemon made, found by the `.git` their `gitdir` names rather than
//! from inside the tree, so a tree git left without its `.git` file, or one already removed, still
//! has its records found; one an add left before naming its tree is found by its name instead. A
//! record naming any other tree is never touched. The daemon's own adds, its put-backs' records
//! and the cleanup's reads and removals of records and their refs take one hold per repository, so
//! none reads a record another is between writing. git's id for a tree is its record's name, read
//! from inside the tree.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use sidekicks_contracts::place::Place;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::missing_entry::is_missing_entry;
use tokio::io::AsyncReadExt as _;

use crate::git::process::GitRunner;
use crate::git::worktree::folder_names::read_folder_names;
use crate::git::worktree::reads::{
    INITIALIZING_LOCK, LINKED_RECORDS_FOLDER_NAME, LinkedTreeRecordError, RECORD_LOCK_FILE_NAME,
    read_linked_tree_record, read_record_git_file,
};
use crate::trust_envelope::is_contained_within;

/// git's id for the linked tree at `tree_folder`: the name of its record folder in the repository's
/// `worktrees/`, which `git worktree move` and a repair keep. It tells a tree apart only while git
/// keeps that record: once the record is pruned, git gives its name to the next tree added at a
/// folder of the same name. `None` wherever [`read_linked_tree_record`] names no record. Fails as
/// it does.
pub(crate) async fn read_tree_git_id(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
) -> Result<Option<String>, LinkedTreeRecordError> {
    Ok(read_linked_tree_record(git, place, tree_folder)
        .await?
        .and_then(|record| {
            record
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        }))
}

/// The file in a git folder holding its index, the staging area.
pub(crate) const INDEX_FILE_NAME: &str = "index";

// Git's index header: the signature, the format's version and the count of entries, each a 32-bit
// word in network byte order.
const INDEX_SIGNATURE: &[u8; 4] = b"DIRC";
const INDEX_HEADER_LENGTH: usize = 12;

// Held on a repository's resolved git common folder, however each caller spells it.
static RECORD_WRITES: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

/// Holds the records of the repository whose git common folder is `common_git_folder` until the
/// hold drops, against the daemon's other `worktree add`s and record scans there. Fails when the
/// folder cannot be resolved.
pub(crate) async fn hold_records(
    common_git_folder: &Path,
) -> io::Result<KeyHold<'static, PathBuf>> {
    let key = resolve_real_location(common_git_folder).await?;
    Ok(RECORD_WRITES.acquire(key).await)
}

/// A host-side reservation that distinguishes identical Linux paths in separate distributions.
pub(crate) async fn hold_records_in(
    git: &GitRunner,
    place: Option<&Place>,
    common: &Path,
) -> io::Result<KeyHold<'static, PathBuf>> {
    if let Some(Place::Wsl(_)) = place {
        let key = crate::folder::canonical_path::folder_key(git, place, common).await?;
        return Ok(RECORD_WRITES.acquire(key).await);
    }
    hold_records(common).await
}

/// Holds the records as [`hold_records`] does, at once: `None` while another holds or waits on
/// them. Fails when the folder cannot be resolved.
pub(crate) async fn try_hold_records_in(
    git: &GitRunner,
    place: Option<&Place>,
    common_git_folder: &Path,
) -> io::Result<Option<KeyHold<'static, PathBuf>>> {
    let key = if let Some(Place::Wsl(_)) = place {
        crate::folder::canonical_path::folder_key(git, place, common_git_folder).await?
    } else {
        resolve_real_location(common_git_folder).await?
    };
    Ok(RECORD_WRITES.try_acquire(key).ok())
}

/// The entries git's index in the tree's record folder `record_folder` lists, read from the index's
/// header: the files git tracks there, never untracked or ignored ones. A record with no index
/// lists none. Fails when the index cannot be read or its header is not an index's.
pub(crate) async fn read_index_entry_count(record_folder: &Path) -> io::Result<u64> {
    let mut index = match tokio::fs::File::open(record_folder.join(INDEX_FILE_NAME)).await {
        Ok(index) => index,
        Err(failure) if is_missing_entry(&failure) => return Ok(0),
        Err(failure) => return Err(failure),
    };
    let mut header = [0_u8; INDEX_HEADER_LENGTH];
    index.read_exact(&mut header).await?;
    let (signature, words) = header.split_at(INDEX_SIGNATURE.len());
    if signature != INDEX_SIGNATURE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the tree's index does not start with git's index signature",
        ));
    }
    let entry_count: [u8; 4] = words[4..].try_into().expect("the header holds three words");
    Ok(u64::from(u32::from_be_bytes(entry_count)))
}

/// A record, or the folder holding them, that could not be read or removed.
#[derive(Debug, thiserror::Error)]
#[error("git's worktree record {} could not be read or removed", path.display())]
pub struct TreeRecordRemovalError {
    /// The record, the records folder, or the tree whose path could not be resolved.
    pub path: PathBuf,
    /// The file system's failure.
    #[source]
    pub source: io::Error,
}

/// Removes every record in `common_git_folder` whose `gitdir` names a `.git` in `tree_folder`,
/// locked or not, since a `worktree add` ended mid-way leaves its record locked. Every record is
/// tried; the answer is every failure.
pub(crate) async fn remove_records_naming(
    common_git_folder: &Path,
    tree_folder: &Path,
) -> Vec<TreeRecordRemovalError> {
    let records_folder = common_git_folder.join(LINKED_RECORDS_FOLDER_NAME);
    let real_folder = match resolve_real_location(tree_folder).await {
        Ok(real_folder) => real_folder,
        Err(source) => {
            return vec![TreeRecordRemovalError {
                path: tree_folder.to_path_buf(),
                source,
            }];
        }
    };
    let names = match read_folder_names(&records_folder).await {
        Ok(names) => names,
        Err(source) => {
            return vec![TreeRecordRemovalError {
                path: records_folder,
                source,
            }];
        }
    };
    let mut failures = Vec::new();
    for name in names {
        let record_folder = records_folder.join(name);
        let is_tree_record = match read_record_git_file(&record_folder).await {
            Ok(Some(git_file)) => is_contained_within(&git_file, &real_folder),
            Ok(None) => false,
            Err(source) if source.kind() == io::ErrorKind::InvalidData => {
                skip_unreadable_record(&record_folder, &source);
                false
            }
            Err(source) => {
                failures.push(TreeRecordRemovalError {
                    path: record_folder,
                    source,
                });
                continue;
            }
        };
        if is_tree_record
            && let Err(source) = sidekicks_std::file::remove_tree_awaited(&record_folder).await
        {
            failures.push(TreeRecordRemovalError {
                path: record_folder,
                source,
            });
        }
    }
    failures
}

/// Whether a record in `common_git_folder` names a `.git` in `tree_folder`, as one a crash left
/// for a tree whose folder is gone does. Fails with a listing's or a record's read.
pub(crate) async fn has_record_naming(
    common_git_folder: &Path,
    tree_folder: &Path,
) -> io::Result<bool> {
    let records_folder = common_git_folder.join(LINKED_RECORDS_FOLDER_NAME);
    let real_folder = resolve_real_location(tree_folder).await?;
    for name in read_folder_names(&records_folder).await? {
        let record_folder = records_folder.join(name);
        let git_file = match read_record_git_file(&record_folder).await {
            Ok(git_file) => git_file,
            Err(source) if source.kind() == io::ErrorKind::InvalidData => {
                skip_unreadable_record(&record_folder, &source);
                None
            }
            Err(source) => return Err(source),
        };
        if git_file.is_some_and(|git_file| is_contained_within(&git_file, &real_folder)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a look for the record a `worktree add` of a folder left before it named its tree found.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum RecordBeingAdded {
    /// No such record.
    Absent,
    /// The one record that can be the add's.
    Found(PathBuf),
    /// More than one record can be the add's, so none is known to be.
    Several,
}

/// The record a `worktree add` of `tree_folder` left in `common_git_folder` before it named the
/// tree, holding only git's `initializing` lock: [`RecordBeingAdded::Several`] where more than one
/// record can be it. git names it for the folder's last part as its `sanitize_refname_component`
/// spells it, with a counter from 1 after it while the names before are taken, and writes that
/// lock, then makes the tree's folder, then the `gitdir`, so an add killed before the `gitdir`
/// leaves this record, and maybe the folder, which no other record names. Fails with a listing's
/// or a record's read.
pub(crate) async fn find_record_being_added(
    common_git_folder: &Path,
    tree_folder: &Path,
) -> Result<RecordBeingAdded, TreeRecordRemovalError> {
    let Some(folder_name) = tree_folder.file_name() else {
        return Ok(RecordBeingAdded::Absent);
    };
    let record_name = git_record_name(folder_name.as_encoded_bytes());
    let records_folder = common_git_folder.join(LINKED_RECORDS_FOLDER_NAME);
    let names =
        read_folder_names(&records_folder)
            .await
            .map_err(|source| TreeRecordRemovalError {
                path: records_folder.clone(),
                source,
            })?;
    // The counter git put after the record's name: 0 for the name alone.
    let counter_of = |name: &[u8]| -> Option<u64> {
        match name.strip_prefix(record_name.as_slice())? {
            [] => Some(0),
            [b'0', ..] => None,
            digits if digits.iter().all(u8::is_ascii_digit) => {
                std::str::from_utf8(digits).ok()?.parse().ok()
            }
            _ => None,
        }
    };
    let taken: HashSet<u64> = names
        .iter()
        .filter_map(|name| counter_of(name.as_encoded_bytes()))
        .collect();
    let mut found = Vec::new();
    for name in &names {
        let Some(counter) = counter_of(name.as_encoded_bytes()) else {
            continue;
        };
        // git tries `<name>`, then `<name>1`, `<name>2` and so on, so the record at a counter is
        // the add's only while every name before it is taken.
        if !(0..counter).all(|before| taken.contains(&before)) {
            continue;
        }
        let record_folder = records_folder.join(name);
        if is_lone_initializing_lock(&record_folder).await? {
            found.push(record_folder);
        }
    }
    Ok(match <[PathBuf; 1]>::try_from(found) {
        Ok([record_folder]) => RecordBeingAdded::Found(record_folder),
        Err(found) if found.is_empty() => RecordBeingAdded::Absent,
        Err(_) => RecordBeingAdded::Several,
    })
}

// The suffix git strips from a record's name, as a ref's lock file carries it.
const LOCK_SUFFIX: &[u8] = b".lock";

// The name git gives the record of a tree whose folder's last part is `folder_name`, as its
// `sanitize_refname_component` makes it: a control byte, space, `:`, `?`, `[`, `\\`, `^`, `~`, DEL
// or `*` becomes `-`, as does the `{` of `@{` and a leading `.`; `..` becomes `.`; and every
// trailing `.lock` goes.
fn git_record_name(folder_name: &[u8]) -> Vec<u8> {
    let mut record_name = Vec::with_capacity(folder_name.len());
    let mut last = 0_u8;
    for &byte in folder_name {
        match byte {
            b'.' if last == b'.' => {}
            b'{' if last == b'@' => record_name.push(b'-'),
            0x00..=0x20 | 0x7f | b':' | b'?' | b'[' | b'\\' | b'^' | b'~' | b'*' => {
                record_name.push(b'-');
            }
            _ => record_name.push(byte),
        }
        last = byte;
    }
    if let Some(first) = record_name.first_mut()
        && *first == b'.'
    {
        *first = b'-';
    }
    if folder_name.ends_with(LOCK_SUFFIX) {
        while record_name.ends_with(LOCK_SUFFIX) {
            record_name.truncate(record_name.len() - LOCK_SUFFIX.len());
        }
    }
    record_name
}

/// Whether `record` is a folder whose one entry is a lock holding git's `initializing` line, as a
/// `worktree add` or a put-back leaves it before it names its tree. A record gone before it is
/// read is none. Fails with the folder's listing or the lock's read, naming what failed.
pub(crate) async fn is_lone_initializing_lock(
    record: &Path,
) -> Result<bool, TreeRecordRemovalError> {
    let at = |path: &Path| {
        let path = path.to_path_buf();
        move |source| TreeRecordRemovalError { path, source }
    };
    let mut entries = match tokio::fs::read_dir(record).await {
        Ok(entries) => entries,
        Err(failure)
            if matches!(
                failure.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(failure) => return Err(at(record)(failure)),
    };
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(at(record))? {
        names.push(entry.file_name());
    }
    if names != [RECORD_LOCK_FILE_NAME] {
        return Ok(false);
    }
    let lock_path = record.join(RECORD_LOCK_FILE_NAME);
    let lock = match tokio::fs::read(&lock_path).await {
        Ok(lock) => lock,
        Err(failure) if is_missing_entry(&failure) => return Ok(false),
        Err(failure) => return Err(at(lock_path.as_path())(failure)),
    };
    Ok(lock.trim_ascii() == INITIALIZING_LOCK.trim_ascii())
}

// A record whose `gitdir` cannot be resolved names no tree the daemon made, since the daemon's
// trees have paths it can resolve, so it is left as the person's and passed over.
fn skip_unreadable_record(record_folder: &Path, source: &io::Error) {
    tracing::debug!(
        record = %record_folder.display(),
        error = source as &(dyn std::error::Error + 'static),
        "a worktree record whose gitdir cannot be resolved is passed over"
    );
}
