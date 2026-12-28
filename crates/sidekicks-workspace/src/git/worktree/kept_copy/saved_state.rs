//! What git's record of a tree names, read and kept for its kept copy: HEAD and `ORIG_HEAD` as git
//! reads them in the tree, since either ref store may keep them; `MERGE_HEAD` and a rebase's `onto`
//! and `orig-head`, files in the record whichever ref store it uses; the objects the index names
//! that HEAD's tree lacks, packed; the LFS objects its staged pointers name; the commits its pins
//! keep; and, for a repository that keeps its refs apart (`extensions.refStorage =
//! <format>://<payload>`), the tree's own refs folder in that payload, kept and written back under
//! a put-back's record name.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::HeldFolder;
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use sidekicks_std::file::tree_copy::{TreeCopyError, TreeCopyPolicy, copy_tree, copy_tree_beneath};
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use tokio::task::JoinError;

use crate::git::GITLINK_MODE;
use crate::git::cat_file::{
    BlobRequest, CatFileAnswerError, LONGEST_BLOB_FRAME_BYTES, ObjectAnswer, ObjectType,
    object_lines, read_batch_check_answers, read_blob_batch, read_commit_refs,
};
use crate::git::index_objects::{frozen_object_read, read_stage_entry};
use crate::git::operations::MERGE_HEAD;
use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitRunner};
use crate::git::turn_snapshot::capture::INDEX_COPY_GUARDS;
use crate::git::turn_snapshot::capture_steps::DiffTreeReadError;
use crate::git::turn_snapshot::command_capture::{RawChange, TreeChange, read_raw_change};
use crate::git::worktree::flush::FolderWrites;
use crate::git::worktree::kept_copy::identity::ChildFolderIdentity;
use crate::git::worktree::kept_copy::pins::{KeptPin, KeptWorktreePins};
use crate::git::worktree::kept_copy::{KEPT_LFS_ENTRY, KEPT_REF_STORE_ENTRY};
use crate::git::worktree::reads::read_current_branch;

pub(in super::super) mod record;
pub(in super::super) mod settings;

pub(in super::super) use settings::{RefStore, RefStorePayload, RepositoryStoreSettings};

// A git LFS pointer is a small text blob; anything larger is never one.
pub(in crate::git) const LFS_POINTER_MAX_BYTES: usize = 1024;
// Even a batch of the largest possible pointers has to fit in one Git reply.
const LFS_POINTERS_PER_BATCH: usize =
    GIT_OUTPUT_MAX_BYTES / (LFS_POINTER_MAX_BYTES + LONGEST_BLOB_FRAME_BYTES);
const LFS_POINTER_VERSION_LINE: &str = "version https://git-lfs.github.com/spec/v1";
const LFS_POINTER_OID_PREFIX: &str = "oid sha256:";
const LFS_OBJECT_ID_LENGTH: usize = 64;

const CONFLICT_STAGE_UNEXPECTED: &str =
    "git ls-files answered a conflict stage in an unexpected form";

// The stubs git writes in a tree's record when its refs live in a payload, so the record still
// reads as a git folder: a HEAD naming no branch, and `refs/heads` saying where the refs are.
const REF_STORE_HEAD_STUB: &[u8] = b"ref: refs/heads/.invalid\n";

const HEAD_FILE_NAME: &str = "HEAD";
/// The refs that identify a checkout before its record is moved, read through either Git store.
pub(crate) const HEAD_REFS: [&str; 2] = [HEAD_FILE_NAME, "ORIG_HEAD"];

/// Why a read or a keep of the saved state failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SavedStateError {
    /// A git call failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Two git reads run together failed.
    #[error(transparent)]
    GitReads(#[from] SettleFailures<GitError>),
    /// The LFS store git names is a path this system cannot name.
    #[error("the repository's LFS store is a path this system cannot name")]
    PathText(#[source] io::Error),
    /// The refs storage git names is not text.
    #[error("the repository's refs storage setting is not text")]
    RefStorageText(#[source] std::string::FromUtf8Error),
    /// git answered in a form these reads do not know.
    #[error("{0}")]
    Unexpected(&'static str),
    /// git's `cat-file` batch answer did not read.
    #[error(transparent)]
    CatFileAnswer(#[from] CatFileAnswerError),
    /// A change in the copied index did not read.
    #[error("git could not describe a staged change")]
    DiffIndex(#[from] DiffTreeReadError),
    /// A file or folder could not be read or written.
    #[error("{} could not be read or written", path.display())]
    File {
        /// The entry.
        path: PathBuf,
        /// The failure.
        #[source]
        source: io::Error,
    },
    /// A folder's copy failed.
    #[error(transparent)]
    Copy(#[from] TreeCopyError),
    /// The blocking task that copied ended before it finished.
    #[error("a copy of the saved state ended before it finished")]
    Interrupted(#[source] JoinError),
    /// The tree's branch moved while its record was copied, so the kept index may stand on either
    /// commit.
    #[error(
        "the worktree's branch moved from {} to {} while it was being kept",
        before.as_str(),
        after.as_str()
    )]
    HeadMoved {
        /// The commit the branch stood on before the copy.
        before: GitObjectId,
        /// The commit it stood on after.
        after: GitObjectId,
    },
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> SavedStateError {
    let path = path.to_path_buf();
    move |source| SavedStateError::File { path, source }
}

/// HEAD's commit and branch, and `ORIG_HEAD`, as git reads them in the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeadRefs {
    /// The commit HEAD names.
    pub(crate) commit: GitObjectId,
    /// The branch HEAD names, or `None` while it is detached.
    pub(crate) branch: Option<String>,
    /// The commit `ORIG_HEAD` names, when it names one.
    pub(crate) orig_head: Option<GitObjectId>,
}

/// Reads HEAD's commit and branch and `ORIG_HEAD` in `tree_folder`, two git reads side by side.
/// Fails on a Git error, a malformed reply or a missing HEAD.
pub(crate) async fn read_head_refs(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
) -> Result<HeadRefs, SavedStateError> {
    let objects = GitCall::read(frozen_object_read(
        tree_folder,
        &["cat-file", "--batch-check"],
    ))
    .with_input(format!("{}\n", HEAD_REFS.join("\n")).into_bytes());
    let (objects, branch) = settle_all(
        tokio::join!(
            git.run(place, objects),
            read_current_branch(git, place, tree_folder)
        ),
        "reading the tree's HEAD",
    )?;
    let [commit, orig_head] = read_commit_refs(&objects.stdout, HEAD_REFS)?;
    let commit = commit.ok_or(SavedStateError::Unexpected(
        "git names no commit for the tree's HEAD",
    ))?;
    Ok(HeadRefs {
        commit,
        branch,
        orig_head,
    })
}

/// Reads the copied index against the commit the copy pins. Collects each staged object and
/// every conflict stage, including resolve-undo entries, except gitlinks. Fails on a Git error,
/// malformed output or a conflict missing from either listing.
pub(crate) async fn list_index_objects_missing_from_head(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
    common_folder: &Path,
    kept_record: &Path,
    head: &GitObjectId,
) -> Result<Vec<GitObjectId>, SavedStateError> {
    // Git looks for a split index's shared file in its git directory first. Point the whole
    // per-worktree record at the copy, so the live shared file cannot hide an incomplete copy.
    let index_read = |arguments: &[&str]| {
        let mut call = frozen_object_read(tree_folder, &INDEX_COPY_GUARDS);
        call.extend(arguments.iter().map(OsString::from));
        GitCall::read(call)
            .with_environment("GIT_DIR", kept_record)
            .with_environment("GIT_COMMON_DIR", common_folder)
            .with_environment("GIT_WORK_TREE", tree_folder)
    };
    let changes = index_read(&[
        "diff-index",
        "--cached",
        "--no-renames",
        "--no-abbrev",
        "-z",
        head.as_str(),
        "--",
    ]);
    let stages = index_read(&["ls-files", "-u", "--resolve-undo", "-t", "-z"]);
    let (staged, stages) = settle_all(
        tokio::join!(git.run(place, changes), git.run(place, stages)),
        "reading the copied index",
    )?;
    let mut missing = BTreeSet::new();
    let mut conflicts = BTreeMap::new();
    let mut rest = staged.stdout.as_slice();
    while !rest.is_empty() {
        match read_raw_change(&mut rest, Some(head))? {
            RawChange::Tree(TreeChange::Deleted { .. }) => {}
            RawChange::Tree(
                TreeChange::Added { after, .. }
                | TreeChange::Modified { after, .. }
                | TreeChange::TypeChanged { after, .. },
            ) => {
                if !after.is_gitlink() {
                    missing.insert(after.object);
                }
            }
            RawChange::Unmerged(path) => {
                if conflicts.insert(path, 0_u8).is_some() {
                    return Err(SavedStateError::Unexpected(
                        "git reported the same unmerged path twice",
                    ));
                }
            }
        }
    }
    add_conflict_objects(&stages.stdout, head, conflicts, &mut missing)?;
    Ok(missing.into_iter().collect())
}

// Git tags current conflicts with M and resolve-undo stages with U. Only current conflicts
// must match the diff. Each path has distinct stages, even if every stage is a gitlink.
fn add_conflict_objects(
    output: &[u8],
    head: &GitObjectId,
    mut conflicts: BTreeMap<&[u8], u8>,
    objects: &mut BTreeSet<GitObjectId>,
) -> Result<(), SavedStateError> {
    let mut resolved = BTreeMap::new();
    for field in output.split_inclusive(|&byte| byte == 0) {
        let (tag, row) = field
            .strip_suffix(b"\0")
            .and_then(|field| field.split_at_checked(2))
            .ok_or(SavedStateError::Unexpected(CONFLICT_STAGE_UNEXPECTED))?;
        let entry = read_stage_entry(row)
            .filter(|entry| entry.stage != 0 && entry.object.as_str().len() == head.as_str().len())
            .ok_or(SavedStateError::Unexpected(CONFLICT_STAGE_UNEXPECTED))?;
        let stages = match tag {
            b"M " => conflicts
                .get_mut(entry.path)
                .ok_or(SavedStateError::Unexpected(CONFLICT_STAGE_UNEXPECTED))?,
            b"U " => resolved.entry(entry.path).or_insert(0_u8),
            _ => return Err(SavedStateError::Unexpected(CONFLICT_STAGE_UNEXPECTED)),
        };
        let stage = 1 << entry.stage;
        if *stages & stage != 0 {
            return Err(SavedStateError::Unexpected(CONFLICT_STAGE_UNEXPECTED));
        }
        *stages |= stage;
        if entry.mode != GITLINK_MODE {
            objects.insert(entry.object);
        }
    }
    if conflicts.values().any(|&stages| stages == 0) {
        return Err(SavedStateError::Unexpected(CONFLICT_STAGE_UNEXPECTED));
    }
    Ok(())
}

/// Packs `objects` from the repository of `tree_folder` into `objects_folder` as one pack named as
/// a repository's own `objects/pack/` names it, so a put-back moves it in as it is; nothing is made
/// for no objects. Fails with the folder's making or git's failure.
pub(crate) async fn pack_objects(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
    objects_folder: &Path,
    objects: &[GitObjectId],
) -> Result<(), SavedStateError> {
    if objects.is_empty() {
        return Ok(());
    }
    tokio::fs::create_dir_all(objects_folder)
        .await
        .map_err(at(objects_folder))?;
    // `pack-objects <base>` writes `<base>-<hash>.pack` and its index.
    let mut arguments = frozen_object_read(tree_folder, &["pack-objects", "-q"]);
    arguments.push(objects_folder.join("pack").into_os_string());
    git.run(
        place,
        GitCall::read(arguments).with_input(object_lines(objects)),
    )
    .await?;
    Ok(())
}

/// Copies the refs of the tree whose record is `record_folder` from `payload` into `kept_folder`,
/// returning the path and identity in the payload, or `None` without a refs folder. Fails on
/// non-text names, a changed source or a failed copy.
pub(super) async fn keep_ref_store(
    payload: &RefStorePayload,
    record_folder: &Path,
    kept_folder: &Path,
) -> Result<Option<(PathBuf, ChildFolderIdentity)>, SavedStateError> {
    let source = payload.tree_refs_folder(record_name_of(record_folder)?);
    let kept = kept_folder.join(KEPT_REF_STORE_ENTRY);
    on_blocking_thread(move || {
        let Some(identity) = ChildFolderIdentity::read(&source)
            .none_if_missing()
            .map_err(at(&source))?
        else {
            return Ok(None);
        };
        copy_tree(&source, &kept, TreeCopyPolicy::IntoEmpty, None)?;
        if identity != ChildFolderIdentity::read(&source).map_err(at(&source))? {
            return Err(SavedStateError::Unexpected(
                "git's worktree refs changed while copying them",
            ));
        }
        Ok(Some((source, identity)))
    })
    .await
}

/// Writes the kept refs in `kept_folder` back into `payload` under the name of the put-back's
/// record `record_folder`, a fresh folder where the copy kept none, then writes the record's stubs
/// as git writes them, its `HEAD` and `refs/heads` replacing the kept ones. Answers the refs folder
/// written, which the put-back's undo removes. Fails with `AlreadyExists` when that folder is
/// there, the record's name that is not text, or a write's failure.
pub(in super::super) async fn write_back_ref_store(
    payload: &RefStorePayload,
    kept_folder: &Path,
    record_folder: &Path,
    parents: Arc<FolderWrites>,
    stubs: record::Stubs,
    mut claim: impl FnMut(record::Claim) -> io::Result<()> + Send + 'static,
) -> Result<PathBuf, SavedStateError> {
    let record_name = record_name_of(record_folder)?;
    let destination = payload.tree_refs_folder(record_name);
    let heads_stub = payload.heads_stub(record_name);
    let record_folder = record_folder.to_owned();
    let kept_folder = kept_folder.to_path_buf();
    let kept = kept_folder.join(KEPT_REF_STORE_ENTRY);
    on_blocking_thread(move || {
        let parent = destination
            .parent()
            .expect("a refs folder has a record name");
        let root = parents.selected(parent).map_err(at(parent))?;
        let mut selected = None;
        let mut reserve = |folder: &HeldFolder| {
            let identity = ChildFolderIdentity::read(&destination)?;
            root.require_named_entry(parent)?;
            folder.require_named_entry(&destination)?;
            claim(record::Claim::Refs(identity))?;
            selected = Some(identity);
            Ok(())
        };
        if kept.try_exists().map_err(at(&kept))? {
            let source = HeldFolder::open_stored(&kept_folder, &kept).map_err(at(&kept))?;
            copy_tree_beneath(
                (&kept_folder, &kept),
                (parent, &destination),
                TreeCopyPolicy::IntoEmpty,
                None,
                Some(&mut reserve),
            )?;
            source.require_named_entry(&kept).map_err(at(&kept))?;
        } else {
            let held = root
                .create_held_copy_child(parent, destination.file_name().expect("a record name"))
                .map_err(at(&destination))?;
            reserve(&held).map_err(at(&destination))?;
        }
        if selected != Some(ChildFolderIdentity::read(&destination).map_err(at(&destination))?) {
            return Err(SavedStateError::Unexpected(
                "the restored refs folder changed",
            ));
        }
        root.require_named_entry(parent).map_err(at(parent))?;
        stubs
            .publish(heads_stub.as_bytes(), claim)
            .map_err(at(&record_folder))?;
        Ok(destination)
    })
    .await
}

fn record_name_of(record_folder: &Path) -> Result<&str, SavedStateError> {
    record_folder
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(SavedStateError::Unexpected(
            "a tree's record is named in no text",
        ))
}

/// Read the effective local LFS location before copying verified pointer contents.
/// Fails if the checkout or its stores cannot be identified.
pub(crate) async fn lfs_store(git: &GitRunner, tree: &Path) -> Result<PathBuf, SavedStateError> {
    let common = crate::git::process::read_git_common_folder(git, None, tree, None).await?;
    let record = crate::git::worktree::reads::read_tree_git_folder(git, None, tree).await?;
    Ok(
        RepositoryStoreSettings::read(git, None, tree, &common, &record)
            .await?
            .lfs,
    )
}

/// Inspect only pointer-sized blobs in a batch of original Git objects.
pub(in crate::git) async fn lfs_objects(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
    objects: &[GitObjectId],
) -> Result<BTreeSet<String>, SavedStateError> {
    if objects.is_empty() {
        return Ok(BTreeSet::new());
    }
    let check = GitCall::read(frozen_object_read(
        tree_folder,
        &["cat-file", "--batch-check"],
    ))
    .with_environment("GIT_ALLOW_PROTOCOL", "")
    .with_input(object_lines(objects));
    let checked = git.run(place, check).await?;
    let ids: Vec<_> = objects.iter().collect();
    let answers = read_batch_check_answers(&checked.stdout, &ids)?;
    drop(checked);
    let mut small_blobs = Vec::new();
    for (id, answer) in ids.into_iter().zip(answers) {
        if let ObjectAnswer::Found {
            object_type: ObjectType::Blob,
            size,
        } = answer
            && size <= LFS_POINTER_MAX_BYTES as u64
        {
            small_blobs.push(BlobRequest { id, size });
        }
    }
    let mut lfs_object_ids = BTreeSet::new();
    for batch in small_blobs.chunks(LFS_POINTERS_PER_BATCH) {
        let read = GitCall::read(frozen_object_read(tree_folder, &["cat-file", "--batch"]))
            .with_environment("GIT_ALLOW_PROTOCOL", "")
            .with_input(object_lines(batch.iter().map(|blob| blob.id)));
        let blobs = git.run(place, read).await?;
        for contents in read_blob_batch(&blobs.stdout, batch)? {
            let contents = contents.ok_or(SavedStateError::Unexpected(
                "git cat-file answered a blob it lacks",
            ))?;
            if let Some(lfs_object_id) = pointed_lfs_object(contents) {
                lfs_object_ids.insert(lfs_object_id);
            }
        }
    }
    Ok(lfs_object_ids)
}

/// Keeps in `kept_folder` the LFS object each staged pointer among `objects` names, from the
/// repository of `tree_folder`, whose store is `lfs_store`; an object the store lacks is an
/// alternate's to keep. Fails on a Git or copy error, an invalid reply or a blob lost after sizing.
pub(crate) async fn keep_lfs_objects(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
    lfs_store: &Path,
    kept_folder: &Path,
    objects: &[GitObjectId],
) -> Result<(), SavedStateError> {
    let lfs_object_ids = lfs_objects(git, place, tree_folder, objects).await?;
    if lfs_object_ids.is_empty() {
        return Ok(());
    }
    let (lfs_store, kept_folder) = (lfs_store.to_path_buf(), kept_folder.to_owned());
    on_blocking_thread(move || {
        let Some(from) = CopyRoot::open_if_present(&lfs_store).map_err(at(&lfs_store))? else {
            return Ok(());
        };
        let to = CopyRoot::open(&kept_folder).map_err(at(&kept_folder))?;
        let kept = kept_folder.join(KEPT_LFS_ENTRY);
        for lfs_object_id in lfs_object_ids {
            let source = lfs_object_path(&lfs_store, &lfs_object_id);
            let Some(file) = from.source_if_present(&source).map_err(at(&source))? else {
                continue;
            };
            to.folder(&kept_folder).map_err(at(&kept_folder))?;
            fs::create_dir_all(&kept).map_err(at(&kept))?;
            let destination = kept.join(&lfs_object_id);
            file.clone_or_copy(&to, &destination, CopyPolicy::Create, || Ok(()))
                .map_err(at(&destination))?;
        }
        Ok(())
    })
    .await
}

/// The LFS object a pointer blob names: a blob that starts with git-lfs's version line and holds
/// an `oid sha256:<64 hex>` line.
pub(crate) fn pointed_lfs_object(blob: &[u8]) -> Option<String> {
    if blob.len() > LFS_POINTER_MAX_BYTES {
        return None;
    }
    let text = std::str::from_utf8(blob).ok()?;
    if !text.starts_with(LFS_POINTER_VERSION_LINE) {
        return None;
    }
    text.lines()
        .filter_map(|line| line.strip_prefix(LFS_POINTER_OID_PREFIX))
        .find(|id| is_lfs_id(id))
        .map(str::to_owned)
}

/// The same object name must be valid both in a pointer and in a kept folder.
pub(crate) fn is_lfs_id(id: &str) -> bool {
    id.len() == LFS_OBJECT_ID_LENGTH
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Where the LFS store `lfs_store` keeps one object: `objects/<aa>/<bb>/<id>`.
pub(crate) fn lfs_object_path(lfs_store: &Path, lfs_object_id: &str) -> PathBuf {
    lfs_store
        .join("objects")
        .join(lfs_object_id.get(0..2).unwrap_or_default())
        .join(lfs_object_id.get(2..4).unwrap_or_default())
        .join(lfs_object_id)
}

/// HEAD's commit as the kept record `kept_record` names it, read once the record is copied, so the
/// pins and the row hold what is kept: the id a detached HEAD's file holds, else the commit HEAD
/// names in `tree_folder`, whose refs the record shares, a ref store keeping HEAD out of the file
/// included. That branch's commit must still be `before`, read before the copy. Fails with
/// `HeadMoved` when it is not, with the file's read or git's failure, or `Unexpected` when git
/// names no commit.
pub(crate) async fn read_kept_head_commit(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
    kept_record: &Path,
    before: &GitObjectId,
) -> Result<GitObjectId, SavedStateError> {
    if let Some(commit) = read_first_object_id(&kept_record.join(HEAD_FILE_NAME)).await? {
        return Ok(commit);
    }
    let after = read_tree_head_commit(git, place, tree_folder).await?;
    if after != *before {
        return Err(SavedStateError::HeadMoved {
            before: before.clone(),
            after,
        });
    }
    Ok(after)
}

/// The commit HEAD names in `tree_folder`, as git reads it there. Fails with git's failure, or
/// `Unexpected` when git names no commit.
pub(crate) async fn read_tree_head_commit(
    git: &GitRunner,
    place: Option<&Place>,
    tree_folder: &Path,
) -> Result<GitObjectId, SavedStateError> {
    let output = git
        .run(
            place,
            GitCall::read(frozen_object_read(
                tree_folder,
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            )),
        )
        .await?;
    String::from_utf8(output.stdout)
        .ok()
        .and_then(|commit| GitObjectId::new(commit.trim().to_owned()))
        .ok_or(SavedStateError::Unexpected(
            "git names no commit for the tree's HEAD",
        ))
}

/// The commits the saved state in the kept record `record_folder` names: HEAD's `head_commit`,
/// `ORIG_HEAD`'s `orig_head`, a merge's first `MERGE_HEAD`, and a rebase's `onto` and `orig-head`.
/// Fails with a file's read.
pub(crate) async fn read_state_pins(
    record_folder: &Path,
    head_commit: GitObjectId,
    orig_head: Option<GitObjectId>,
) -> Result<KeptWorktreePins, SavedStateError> {
    let mut pins = KeptWorktreePins::default();
    pins.set(KeptPin::Head, Some(head_commit));
    pins.set(KeptPin::OrigHead, orig_head);
    pins.set(
        KeptPin::MergeHead,
        read_first_object_id(&record_folder.join(MERGE_HEAD)).await?,
    );
    if let Some(rebase_folder) = read_rebase_folder(record_folder).await? {
        let rebase_folder = record_folder.join(rebase_folder);
        pins.set(
            KeptPin::RebaseOnto,
            read_first_object_id(&rebase_folder.join("onto")).await?,
        );
        pins.set(
            KeptPin::RebaseOrigHead,
            read_first_object_id(&rebase_folder.join("orig-head")).await?,
        );
    }
    Ok(pins)
}

// The object id a state file's first line names; none for a missing file or another first line.
async fn read_first_object_id(path: &Path) -> Result<Option<GitObjectId>, SavedStateError> {
    let Some(text) = read_optional_text(path).await? else {
        return Ok(None);
    };
    Ok(text
        .lines()
        .next()
        .and_then(|line| GitObjectId::new(line.trim().to_owned())))
}

async fn read_optional_text(path: &Path) -> Result<Option<String>, SavedStateError> {
    Ok(tokio::fs::read(path)
        .await
        .none_if_missing()
        .map_err(at(path))?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// The rebase folder of the record `record_folder`, `rebase-merge` or `rebase-apply`, or `None`
/// when no rebase runs. Fails with an entry's read other than its absence.
pub(crate) async fn read_rebase_folder(
    record_folder: &Path,
) -> Result<Option<&'static str>, SavedStateError> {
    let folder = record_folder.to_owned();
    on_blocking_thread(move || record::rebase_folder(&folder).map_err(at(&folder))).await
}

/// The branch the kept record `record_folder` was on: in a rebase the branch being rebased, from
/// the rebase's `head-name`, else `head_branch`. Fails with a file's read.
pub(crate) async fn read_kept_branch(
    record_folder: &Path,
    head_branch: Option<String>,
) -> Result<Option<String>, SavedStateError> {
    let Some(rebase_folder) = read_rebase_folder(record_folder).await? else {
        return Ok(head_branch);
    };
    let head_name =
        read_optional_text(&record_folder.join(rebase_folder).join("head-name")).await?;
    Ok(head_name.and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("refs/heads/"))
            .map(str::trim)
            .filter(|branch| !branch.is_empty())
            .map(str::to_owned)
    }))
}

async fn on_blocking_thread<Answer: Send + 'static>(
    work: impl FnOnce() -> Result<Answer, SavedStateError> + Send + 'static,
) -> Result<Answer, SavedStateError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(SavedStateError::Interrupted)?
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use sidekicks_contracts::repo::git_reads::GitObjectId;
    use sidekicks_platforms::real_path;
    use sidekicks_std::file::clone_or_copy::CopyRoot;
    use sidekicks_std::file::tree_copy::TreeCopyFollower as _;

    use super::record::{Copies, Stubs};
    use super::{
        FolderWrites, RefStorePayload, keep_ref_store, read_kept_head_commit, write_back_ref_store,
    };
    use crate::git::process::test_git_runner;
    use crate::git::process::test_repository::{commit_empty, git_in, make_test_repository};
    use crate::git::worktree::kept_copy::KEPT_REF_STORE_ENTRY;

    // A commit lands in the detached tree once its record is copied. Kills HEAD's commit read from
    // the live tree instead of the kept record, which would pin a commit the copy does not hold.
    #[tokio::test]
    async fn the_kept_head_is_the_copied_record_s_after_the_live_tree_moves() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let scratch_path = real_path(scratch.path()).expect("the scratch folder resolves");
        let git = test_git_runner();
        let repository = make_test_repository(&git, &scratch_path, "app").await;
        let tree = scratch_path.join("tree");
        git_in(
            &git,
            &repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &tree.to_string_lossy(),
            ],
        )
        .await;
        let kept_head = git_in(&git, &tree, &["rev-parse", "HEAD"]).await;
        let record = git_in(&git, &tree, &["rev-parse", "--absolute-git-dir"]).await;
        let kept_record = scratch_path.join("kept-record");
        fs::create_dir(&kept_record).expect("the kept record is made");
        fs::copy(
            std::path::Path::new(&record).join("HEAD"),
            kept_record.join("HEAD"),
        )
        .expect("the record's HEAD is copied");
        commit_empty(&git, &tree, "after the copy").await;

        let before = GitObjectId::new(kept_head.clone()).expect("git names a commit by its id");
        let head = read_kept_head_commit(&git, None, &tree, &kept_record, &before)
            .await
            .expect("the kept HEAD is read");

        assert_eq!(head.as_str(), kept_head);
    }

    // Kills a discard that keeps no payload refs, a write-back to the old record's name, and stubs
    // that name the resolved folder or miss git's newline.
    #[tokio::test]
    async fn a_tree_s_payload_refs_are_kept_and_written_back_under_the_new_record_name() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let common_folder = scratch.path().join("repo/.git");
        let payload = RefStorePayload::resolve("../refs-apart", &common_folder);
        let old_refs = payload.tree_refs_folder("fix");
        fs::create_dir_all(old_refs.join("refs/heads")).expect("the old refs folder is made");
        fs::write(old_refs.join("HEAD"), b"ref: refs/heads/fix\n").expect("HEAD is written");
        fs::write(old_refs.join("refs/heads/fix"), b"0123\n").expect("the branch is written");
        let old_record = common_folder.join("worktrees/fix");
        let kept_folder = scratch.path().join("kept");
        fs::create_dir_all(&kept_folder).expect("the kept folder is made");

        let kept = keep_ref_store(&payload, &old_record, &kept_folder)
            .await
            .expect("the refs are kept")
            .map(|(path, _)| path);

        assert_eq!(kept, Some(old_refs.clone()));
        assert_eq!(
            fs::read(kept_folder.join(KEPT_REF_STORE_ENTRY).join("HEAD")).expect("HEAD is kept"),
            b"ref: refs/heads/fix\n"
        );
        // A put-back takes the next record name while the old payload folder stays behind.
        let new_record = common_folder.join("worktrees/fix1");
        fs::create_dir_all(new_record.join("refs")).expect("the new record is made");
        fs::write(new_record.join("refs/heads"), b"stale stub\n").expect("the kept stub is there");

        let parent = old_refs.parent().expect("the payload worktrees folder");
        let mut parents = FolderWrites::default();
        let root = FolderWrites::existing_root(parent).expect("the payload root");
        parents
            .ensure(&root, parent)
            .expect("the payload parent is held");
        let record = Arc::new(CopyRoot::open(&new_record).expect("the new record is held"));
        let copies = Copies::new(&new_record, &|_| Ok(()));
        let heads = new_record.join("refs/heads");
        let stub = fs::File::open(&heads).expect("the stub opens");
        copies
            .file_began(&heads, &stub)
            .expect("the stub is selected");
        copies.file_copied(stub.metadata().expect("the stub has a size").len());
        drop(stub);
        let stubs = Stubs::select(&new_record, &new_record, &record, &copies, |_| Ok(()))
            .expect("the stubs are selected");
        let written = write_back_ref_store(
            &payload,
            &kept_folder,
            &new_record,
            Arc::new(parents),
            stubs,
            |_| Ok(()),
        )
        .await
        .expect("the refs are written back");

        assert_eq!(written, payload.tree_refs_folder("fix1"));
        assert_eq!(
            fs::read(written.join("refs/heads/fix")).expect("the branch is written back"),
            b"0123\n"
        );
        assert_eq!(
            fs::read(new_record.join("HEAD")).expect("the HEAD stub is written"),
            b"ref: refs/heads/.invalid\n"
        );
        assert_eq!(
            fs::read_to_string(new_record.join("refs/heads")).expect("the heads stub is written"),
            "this worktree stores references in ../refs-apart/worktrees/fix1\n"
        );
    }
}
