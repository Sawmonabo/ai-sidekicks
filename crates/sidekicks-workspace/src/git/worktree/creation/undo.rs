//! Rolling back a creation. A verified registration identifies a single record
//! and checkout. Neither a matching name nor an initializing lock grants ownership.

use std::error::Error;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::{
    HeldFolder, LeftoverSweep, create_file_atomically, remove_regular_file,
    rename_without_replacing,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::{resolve_real_location, resolve_real_path};

use super::disk::{self, Task};
use super::ownership::MadeTree;
use super::rebuild::{find_listed_tree, is_rebuild_leftover};
use crate::git::GIT_ENTRY_NAME;
use crate::git::index_objects::frozen_object_read;
use crate::git::process::{GitCall, GitRunner, in_folder, read_git_common_folder};
use crate::git::turn_snapshot::capture_steps::INDEX_LOCK_SUFFIX;
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, LinkedTreeRecordError, RECORD_LOCK_FILE_NAME, UpstreamDistanceRead,
    read_record_git_file, read_record_named_by, read_ref_heads,
};
use crate::git::worktree::rows::{AttachedMountRow, CreationBase};
use crate::git::worktree::tree_records::ownership::{
    RegisteredWorktree, RegistrationRead, TreeRegistration, link_facts, read_registration,
};
use crate::git::worktree::tree_records::{INDEX_FILE_NAME, hold_records_in};
use crate::git::worktree::uncommitted::{IgnoredFiles, read_uncommitted_paths};
use crate::wsl::{EntryKind, entry_kind};

/// An incomplete rebuild can contain work written after the original stop.
/// Preserve that checkout before asking Git to remove the stale record.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Rollback {
    /// Only the original branch and commit of this add may be removed.
    Add {
        /// Branch that must still be checked out at the original commit.
        branch: String,
        /// Starting commit and whether the add created the branch or skipped checkout.
        base: CreationBase,
        /// Recovery after a stop cannot recreate a missing checkout pointer.
        interrupted: bool,
        /// Local proof of directory identity on filesystems without birth times.
        #[serde(skip)]
        held: Option<Arc<HeldFolder>>,
    },
    /// Remove a stale record only while its checkout is absent.
    Missing {
        /// Branch the stale record must still name.
        branch: String,
        /// Commit expected in the record and used to check its index.
        base: String,
    },
    /// An uncommitted rebuild with its expected HEAD.
    Rebuild {
        /// Temporary unborn branch, or none while HEAD is detached.
        branch: Option<String>,
        /// Commit used to verify the index and any detached HEAD.
        base: String,
    },
}

impl Rollback {
    async fn check_head(&self, git: &GitRunner, repository: &Path, tree: &Path) -> io::Result<()> {
        let listed = find_listed_tree(git, None, repository, tree)
            .await
            .map_err(io::Error::other)?
            .ok_or_else(changed)?;
        let valid = match self {
            Self::Add { branch, base, .. } => {
                listed.branch_name.as_deref() == Some(branch.as_str())
                    && listed.head_commit.as_deref() == Some(base.commit.as_str())
            }
            Self::Missing { branch, base } => {
                listed.is_prunable
                    && listed.branch_name.as_ref() == Some(branch)
                    && listed.head_commit.as_ref() == Some(base)
            }
            Self::Rebuild { branch, base } => {
                is_rebuild_leftover(&listed)
                    && &listed.branch_name == branch
                    && listed.head_commit.as_ref() == branch.is_none().then_some(base)
            }
        };
        if !valid || listed.is_locked {
            return Err(changed());
        }
        Ok(())
    }
}

/// Undoes the tree just added and its new branch, if still at its base. Reports
/// every failure. An add that could not prove its registration leaves the folder.
pub(super) async fn undo_unrecorded_tree(
    git: &GitRunner,
    mount: &AttachedMountRow,
    tree: &MadeTree,
) -> Vec<Box<dyn Error + Send + Sync>> {
    let MadeTree {
        claim, name, base, ..
    } = tree;
    remove_added_tree(
        git,
        mount,
        &name.folder_path,
        &claim.registration,
        Rollback::Add {
            branch: name.branch_name.clone(),
            base: base.clone(),
            interrupted: false,
            held: claim.held.clone(),
        },
    )
    .await
}

/// Removes one creation under the repository hold. Leaves its branch on any
/// failure or when checked out elsewhere. Returns the failures to the caller.
pub(super) async fn remove_added_tree(
    git: &GitRunner,
    mount: &AttachedMountRow,
    folder: &Path,
    registration: &TreeRegistration,
    rollback: Rollback,
) -> Vec<Box<dyn Error + Send + Sync>> {
    let place = mount.place.as_ref();
    let repository = Path::new(mount.canonical_root.as_str());
    let common = match read_git_common_folder(git, place, repository, None).await {
        Ok(common) => common,
        Err(error) => return vec![error.into()],
    };
    let _hold = match hold_records_in(git, place, &common).await {
        Ok(hold) => hold,
        Err(error) => return vec![error.into()],
    };
    if let Err(error) = super::require_repository(git, mount).await {
        return vec![error.into()];
    }
    if let Err(error) = remove_registered(
        git,
        place,
        repository,
        folder,
        registration,
        rollback.clone(),
    )
    .await
    {
        return vec![error.into()];
    }
    if let Rollback::Add { branch, base, .. } = rollback
        && base.created_branch
    {
        return delete_branch_left_at_base(git, mount, registration, &branch, &base.commit).await;
    }
    Vec::new()
}

/// Removes an identified tree under the caller's record hold, checking the
/// registration on the owning filesystem. Fails on a new occupant or Git refusal.
pub(super) async fn remove_registered(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
    registration: &TreeRegistration,
    rollback: Rollback,
) -> io::Result<()> {
    if let Some(Place::Wsl(distribution)) = place {
        let task = Task::Remove(
            repository.into(),
            folder.into(),
            Box::new(registration.clone()),
            rollback,
        );
        return disk::request(git, distribution, task).await;
    }
    remove_here(git, repository, folder, registration, rollback).await
}

/// Checks an exact record and its backlink even when its checkout is gone.
/// Fails on an unknown or replaced record.
pub(super) async fn require_backlink(
    common: &Path,
    folder: &Path,
    registration: &TreeRegistration,
) -> io::Result<std::path::PathBuf> {
    let registered = RegisteredWorktree {
        common: resolve_real_path(common).await?,
        registration: registration.clone(),
    };
    let record = registration.record_path(&registered.common)?;
    registered.require_record(&record).await?;
    let pointer = folder.join(GIT_ENTRY_NAME);
    let back = read_record_git_file(&record).await?.ok_or_else(changed)?;
    if resolve_real_location(&back).await? != resolve_real_location(&pointer).await? {
        return Err(changed());
    }
    Ok(record)
}

/// A conclusive change, distinct from an unanswered filesystem or Git read.
#[derive(Debug, thiserror::Error)]
#[error("the added worktree or its record changed")]
pub(super) struct AddChanged;

fn changed() -> io::Error {
    io::Error::other(AddChanged)
}

/// Runs on the owning disk under the caller's record hold. Checks the checkout,
/// both links and any new lock before allowing Git to remove this one worktree.
/// A changed registration, a locked record or a failed read leaves it in place.
pub(super) async fn remove_here(
    git: &GitRunner,
    repository: &Path,
    folder: &Path,
    registration: &TreeRegistration,
    rollback: Rollback,
) -> io::Result<()> {
    let common = read_git_common_folder(git, None, repository, None)
        .await
        .map_err(io::Error::other)?;
    let record = require_backlink(&common, folder, registration).await?;
    let lock = record.join(RECORD_LOCK_FILE_NAME);
    let present = match entry_kind(git, None, folder).await? {
        Some(EntryKind::Folder) => true,
        Some(_) => return Err(changed()),
        None => false,
    };
    // A transfer never checked out its base. The transfer owner already removed the
    // exact files it wrote. Preserve any other files just like an interrupted rebuild.
    let keep_leftovers = matches!(
        rollback,
        Rollback::Rebuild { .. }
            | Rollback::Add {
                base: CreationBase { transfer: true, .. },
                ..
            }
    );
    let mut checkout = None;
    if present {
        if matches!(rollback, Rollback::Missing { .. })
            || entry_kind(git, None, &lock).await?.is_some()
        {
            return Err(changed());
        }
        let pointer = folder.join(GIT_ENTRY_NAME);
        let restored = if let Rollback::Add {
            held,
            interrupted: false,
            ..
        } = &rollback
            && entry_kind(git, None, &pointer).await?.is_none()
        {
            rollback.check_head(git, repository, folder).await?;
            restore_missing_pointer(folder, &record, registration, held.clone()).await?;
            true
        } else {
            false
        };
        let current = read_registration(git, None, folder, RegistrationRead::Check)
            .await
            .map_err(|error| match error {
                LinkedTreeRecordError::Resolve(error) => error,
                LinkedTreeRecordError::Git(error) => io::Error::other(error),
            })?
            .ok_or_else(changed)?;
        if &current != registration && !(restored && registration.same_moved_tree(&current)) {
            return Err(changed());
        }
        if !keep_leftovers
            && !read_uncommitted_paths(git, None, folder, IgnoredFiles::Listed)
                .await
                .map_err(io::Error::other)?
                .is_empty()
        {
            return Err(changed());
        }
        checkout = Some(current);
    }
    let index = check_index(&rollback, git, repository, &common, &record).await?;
    if keep_leftovers {
        rollback.check_head(git, repository, folder).await?;
        keep_partial_checkout(
            git,
            repository,
            folder,
            &record,
            registration,
            &rollback,
            present,
        )
        .await?;
        checkout = None;
    }
    rollback.check_head(git, repository, folder).await?;
    if require_backlink(&common, folder, registration).await? != record {
        return Err(changed());
    }
    if entry_kind(git, None, &lock).await?.is_some() {
        return Err(changed());
    }
    if let Some(owner) = checkout {
        read_within_ceiling(folder, move |tree| owner.require_checkout(tree)).await?;
    } else if entry_kind(git, None, folder).await?.is_some() {
        return Err(changed());
    }
    if index_state(&record).await? != index {
        return Err(changed());
    }
    let mut arguments = in_folder(repository, &["worktree", "remove"]);
    arguments.push(folder.into());
    git.run(None, GitCall::write(arguments))
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

// The tree itself cannot preserve work staged only in a disappearing index.
// A missing or still-unborn checkout cannot ask Git to do this check for it.
async fn check_index(
    rollback: &Rollback,
    git: &GitRunner,
    repository: &Path,
    common: &Path,
    record: &Path,
) -> io::Result<Option<sidekicks_platforms::FileFacts>> {
    let before = index_state(record).await?;
    if before.is_some() {
        let commit = match rollback {
            Rollback::Missing { base, .. } | Rollback::Rebuild { base, .. } => base.as_str(),
            Rollback::Add { base, .. } => base.commit.as_str(),
        };
        for args in [
            &[
                "diff-index",
                "--quiet",
                "--cached",
                "--no-renames",
                commit,
                "--",
            ][..],
            &["ls-files", "--unmerged", "--resolve-undo", "-z"][..],
        ] {
            let call = GitCall::read(frozen_object_read(repository, args))
                .with_environment("GIT_DIR", record)
                .with_environment("GIT_COMMON_DIR", common)
                .with_environment("GIT_WORK_TREE", repository);
            match git.run(None, call).await {
                Ok(output) if output.stdout.is_empty() => {}
                Ok(_) => return Err(changed()),
                Err(error) if args[0] == "diff-index" && error.exit_code() == Some(1) => {
                    return Err(changed());
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
    }
    Ok(before)
}

async fn index_state(record: &Path) -> io::Result<Option<sidekicks_platforms::FileFacts>> {
    read_within_ceiling(record, |path| {
        let lock = format!("{INDEX_FILE_NAME}{INDEX_LOCK_SUFFIX}");
        if link_facts(path, &lock)?.is_some() {
            return Err(io::Error::other("the worktree index is locked"));
        }
        link_facts(path, INDEX_FILE_NAME)
    })
    .await
}

// A checkout interrupted mid-write can contain edits made since. Take its
// directory in one exclusive rename. Preserve everything except the exact Git
// pointer, even if a file was added at the last instant. A restart can derive
// this name again before removing the old record. No sweep owns this sibling.
async fn keep_partial_checkout(
    git: &GitRunner,
    repository: &Path,
    folder: &Path,
    record: &Path,
    registration: &TreeRegistration,
    rollback: &Rollback,
    present: bool,
) -> io::Result<()> {
    let skip = registration.git_id.chars().count().saturating_sub(32);
    let suffix: String = registration.git_id.chars().skip(skip).collect();
    let saved = folder.with_file_name(format!("Recovered worktree {suffix}"));
    if present {
        let folder = folder.to_path_buf();
        let saved = saved.clone();
        let owner = registration.clone();
        tokio::task::spawn_blocking(move || {
            owner.require_checkout(&folder)?;
            rename_without_replacing(&folder, &saved)?;
            if let Err(error) = owner.require_checkout(&saved) {
                rename_without_replacing(&saved, &folder)?;
                return Err(error);
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(io::Error::other)??;
    }
    if !present && entry_kind(git, None, &saved).await?.is_none() {
        return Ok(());
    }
    let owner = registration.clone();
    let expected = read_within_ceiling(&saved, move |tree| {
        let facts = link_facts(tree, GIT_ENTRY_NAME)?;
        if facts.is_some() {
            owner.require_checkout(tree)?;
        }
        Ok(facts)
    })
    .await?;
    let Some(expected) = expected else {
        return if present { Err(changed()) } else { Ok(()) };
    };
    let pointer = saved.join(GIT_ENTRY_NAME);
    let named = read_record_named_by(&pointer).await?.ok_or_else(changed)?;
    if resolve_real_path(&named).await? != resolve_real_path(record).await? {
        return Err(changed());
    }
    rollback.check_head(git, repository, folder).await?;
    registration.require_record(record).await?;
    if entry_kind(git, None, &record.join(RECORD_LOCK_FILE_NAME))
        .await?
        .is_some()
    {
        return Err(changed());
    }
    let owner = registration.clone();
    tokio::task::spawn_blocking(move || {
        owner.require_checkout(&saved)?;
        if link_facts(&saved, GIT_ENTRY_NAME)? != Some(expected) {
            return Err(changed());
        }
        remove_regular_file(&saved, Path::new(GIT_ENTRY_NAME))?;
        match fs::remove_dir(&saved) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                tracing::warn!(
                    path = %saved.display(),
                    "files from an interrupted worktree checkout were preserved"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(io::Error::other)?
}

async fn restore_missing_pointer(
    folder: &Path,
    record: &Path,
    registration: &TreeRegistration,
    held: Option<Arc<HeldFolder>>,
) -> io::Result<()> {
    registration.require_record(record).await?;
    let registration = registration.clone();
    let folder = folder.to_owned();
    let record = record.to_str().ok_or_else(changed)?.to_owned();
    tokio::task::spawn_blocking(move || {
        registration.require_missing_pointer(&folder, held.as_deref())?;
        create_file_atomically(
            &folder.join(GIT_ENTRY_NAME),
            format!("gitdir: {record}\n").as_bytes(),
            0o644,
            LeftoverSweep::Unswept,
        )
        .map_err(io::Error::other)
    })
    .await
    .map_err(io::Error::other)?
}

/// Deletes the branch only at the immutable commit observed before this add.
/// A checked-out or changed branch stays. The update itself tests the old object
/// and does not follow a replacement symbolic reference.
async fn delete_branch_left_at_base(
    git: &GitRunner,
    mount: &AttachedMountRow,
    registration: &TreeRegistration,
    branch_name: &str,
    base: &GitObjectId,
) -> Vec<Box<dyn Error + Send + Sync>> {
    let place = mount.place.as_ref();
    let repository = Path::new(mount.canonical_root.as_str());
    let ref_name = format!("{BRANCH_REF_PREFIX}{branch_name}");
    let heads = match read_ref_heads(
        git,
        place,
        repository,
        &[ref_name.as_str()],
        UpstreamDistanceRead::Skipped,
    )
    .await
    {
        Ok(heads) => heads,
        Err(read_failure) => return vec![read_failure.into()],
    };
    let Some(head) = heads.get(&ref_name) else {
        return Vec::new();
    };
    if head.checked_out_at.is_some() || head.commit != base.as_str() {
        return Vec::new();
    }
    if let Err(error) = super::require_repository(git, mount).await {
        return vec![error.into()];
    }
    let Some(common) = mount.common.as_deref() else {
        return vec![changed().into()];
    };
    if let Err(error) = disk::check_repository(git, place, common, registration).await {
        return vec![error.into()];
    }
    let delete = in_folder(
        repository,
        &["update-ref", "--no-deref", "-d", &ref_name, base.as_str()],
    );
    git.run(place, GitCall::write(delete))
        .await
        .err()
        .into_iter()
        .map(Into::into)
        .collect()
}
