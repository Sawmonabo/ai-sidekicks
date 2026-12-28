//! The rebuild of a tree the daemon made whose folder was deleted outside the app, at the same
//! folder on its own branch. git's stale record of exactly that folder is removed, never pruned
//! with the rest, then the tree is made again under a record of its own: git names a tree's record
//! after the folder it is added at, and a copy of the old tree moved away still points at the old
//! record's name, so a tree added at the same folder would share its HEAD and index with that copy.
//! The tree is added beside the folder with nothing checked out and its HEAD on a branch no ref
//! holds, moved into the folder, and only there checked out on its branch, so the checkout and its
//! hook run in the tree's own folder and the hook is told the tree is new, as a plain add tells it.
//!
//! Record the new registration before moving the hidden tree. A restart can
//! remove or finish only that checkout. A similarly named branch or record is
//! never authority to overwrite somebody else's files.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_store::database::stored_column::StoredJsonFault;
use sidekicks_store::database::writer::WriteError;

use super::disk;
use super::free_name::is_tree_made;
use super::undo::{Rollback, remove_registered};
use crate::folder::canonical_path::folder_key;
use crate::git::branch_name_pattern::last_fatal_line;
use crate::git::process::{GitCall, GitError, GitRunner, in_folder, read_git_common_folder};
use crate::git::worktree::leftover_name::{
    LeftoverKind, is_leftover_name, is_random_suffix, leftover_name, random_suffix,
};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, LinkedTreeRecordError, ListedWorktree, UpstreamDistanceRead,
    read_current_branch, read_listed_worktrees, read_ref_heads,
};
use crate::git::worktree::tree_records::ownership::{
    RegisteredWorktree, RegistrationRead, TreeRegistration, read_registration,
};

// The branch the tree's HEAD names until its checkout, which no ref ever holds, before its random
// suffix.
const UNBORN_BRANCH_PREFIX: &str = "sidekicks-rebuilding-";

/// Why a deleted tree could not be rebuilt; a git refusal reads as git's own `fatal:` line.
#[derive(Debug, thiserror::Error)]
pub enum TreeRebuildError {
    /// The branch the tree was on is no longer in the repository.
    #[error("the branch {0} is gone, so the worktree cannot be rebuilt from it")]
    BranchGone(String),
    /// A git call failed.
    #[error("{}", git_words(.0))]
    Git(#[from] GitError),
    /// git's records of the repository's trees could not be held, or a folder could not be
    /// resolved to compare it with one.
    #[error("git's records of the repository's worktrees could not be read")]
    Records(#[source] io::Error),
    /// The system gave no random bytes for the names the tree is made under.
    #[error("the rebuilt worktree could not be named")]
    Name(#[source] getrandom::Error),
    /// A folder appeared at the tree's folder while the tree was made, so the tree did not move in.
    #[error("a folder appeared at {} while the worktree was rebuilt", .0.display())]
    FolderTaken(PathBuf),
    /// Whether the tree moved into its folder could not be read.
    #[error("the rebuilt worktree's folder could not be read")]
    Folder(#[source] io::Error),
    /// The interrupted rebuild could not be recorded before the move.
    #[error("the rebuilt worktree could not be registered")]
    Registration(#[source] sidekicks_store::database::writer::WriteError),
}

/// The exact checkout recorded before the move, with the staging path needed
/// to find it if the service stopped before Git moved it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingRebuild {
    /// The unique name of this checkout before Git moved it.
    pub(crate) beside: PathBuf,
    /// Before Git starts, this names the exact add. After it returns, the
    /// registration is durable before the temporary lock can be released.
    pub(crate) claim: RebuildClaim,
}

/// The only two stages allowed to reserve a rebuild's checkout.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum RebuildClaim {
    /// A reserved name and random Git lock, before any checkout can be used.
    Adding {
        /// Repository ownership evidence retained from the original checkout.
        previous: TreeRegistration,
        /// Random lock reason used to identify this add after a stop.
        reason: String,
        /// Commit expected at the detached checkout.
        head: String,
    },
    /// An identified checkout. Its private lock can already have been released.
    Registered {
        /// Verified identity of the newly added checkout and its Git record.
        registration: TreeRegistration,
        /// The add's lock reason, also used to name the temporary unborn branch.
        reason: String,
        /// Original detached commit used to verify a rollback.
        head: String,
    },
}

impl PendingRebuild {
    /// The independently verified registration, absent while Git is adding.
    pub(crate) fn owner(&self) -> Option<&TreeRegistration> {
        match &self.claim {
            RebuildClaim::Adding { .. } => None,
            RebuildClaim::Registered { registration, .. } => Some(registration),
        }
    }

    /// The repository evidence that survives pruning the preceding record.
    pub(crate) fn repository_owner(&self) -> &TreeRegistration {
        match &self.claim {
            RebuildClaim::Adding { previous, .. } => previous,
            RebuildClaim::Registered { registration, .. } => registration,
        }
    }

    fn registered(&self) -> Result<&TreeRegistration, TreeRebuildError> {
        self.owner()
            .ok_or_else(|| TreeRebuildError::FolderTaken(self.beside.clone()))
    }

    fn rollback(&self, listed: &ListedWorktree) -> Result<Rollback, TreeRebuildError> {
        let RebuildClaim::Registered { reason, head, .. } = &self.claim else {
            return Err(TreeRebuildError::FolderTaken(listed.path.clone()));
        };
        let unborn = format!("{UNBORN_BRANCH_PREFIX}{reason}");
        let is_unborn =
            listed.branch_name.as_ref() == Some(&unborn) && listed.head_commit.is_none();
        let detached = listed.branch_name.is_none() && listed.head_commit.as_ref() == Some(head);
        if !is_rebuild_leftover(listed) || (!is_unborn && !detached) {
            return Err(TreeRebuildError::FolderTaken(listed.path.clone()));
        }
        Ok(Rollback::Rebuild {
            branch: is_unborn.then_some(unborn),
            base: head.clone(),
        })
    }

    /// Whether Git still reports our exact locked, detached add. During a
    /// repository move its path can be stale until the two links are repaired.
    pub(crate) fn owns_add(&self, listed: &ListedWorktree) -> bool {
        let RebuildClaim::Adding { reason, head, .. } = &self.claim else {
            return false;
        };
        !listed.is_main_checkout
            && !listed.is_bare
            && listed.is_locked
            && listed.lock_reason.as_ref() == Some(reason)
            && listed.branch_name.is_none()
            && listed.head_commit.as_ref() == Some(head)
    }

    // Git may finish the add before the service saves its registration.
    // Only a reciprocal checkout at our exact, locked detached commit
    // can complete this transition, on a retry as on the first pass.
    async fn identify(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        repository: &Path,
    ) -> Result<Self, TreeRebuildError> {
        let RebuildClaim::Adding { reason, head, .. } = &self.claim else {
            return Err(TreeRebuildError::FolderTaken(self.beside.clone()));
        };
        let listed = find_listed_tree(git, place, repository, &self.beside).await?;
        if !listed.is_some_and(|entry| self.owns_add(&entry)) {
            return Err(TreeRebuildError::FolderTaken(self.beside.clone()));
        }
        let registration = read_registration(git, place, &self.beside, RegistrationRead::Register)
            .await?
            .ok_or_else(|| TreeRebuildError::FolderTaken(self.beside.clone()))?;
        Ok(Self {
            beside: self.beside.clone(),
            claim: RebuildClaim::Registered {
                registration,
                reason: reason.clone(),
                head: head.clone(),
            },
        })
    }

    async fn unlock(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        common: &Path,
    ) -> Result<(), TreeRebuildError> {
        let RebuildClaim::Registered {
            registration,
            reason,
            ..
        } = &self.claim
        else {
            return Err(TreeRebuildError::FolderTaken(self.beside.clone()));
        };
        disk::claim_added(git, place, common, &self.beside, reason, Some(registration))
            .await
            .map_err(TreeRebuildError::Records)?
            .ok_or_else(|| TreeRebuildError::FolderTaken(self.beside.clone()))?;
        Ok(())
    }

    // A sibling rename preserves the .git file, even on a filesystem
    // without birth dates. Repair only the backlink, including after a stop.
    async fn finish_move(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        common: &Path,
        folder: &Path,
    ) -> Result<(), TreeRebuildError> {
        let owner = RegisteredWorktree {
            common: crate::wsl::real_path(git, place, common)
                .await
                .map_err(TreeRebuildError::Records)?,
            registration: self.registered()?.clone(),
        };
        let current = owner
            .follow(git, place, &self.beside, folder, None, None)
            .await
            .map_err(TreeRebuildError::Records)?;
        if &current != self.registered()? {
            return Err(TreeRebuildError::FolderTaken(folder.into()));
        }
        Ok(())
    }

    /// The canonical value used to compare and replace this pending step.
    pub(crate) fn text(&self) -> String {
        serde_json::to_string(self).expect("the rebuild path and registration are text")
    }

    /// Parses the pending proof. Fails without including the raw row.
    pub(crate) fn parse(text: impl AsRef<str>) -> Result<Self, StoredJsonFault> {
        serde_json::from_str(text.as_ref()).map_err(StoredJsonFault::from)
    }
}

/// A rebuild authorized by a registered worktree and its current mount.
pub(crate) struct Rebuild<'a> {
    /// The filesystem owner.
    pub(crate) place: Option<&'a Place>,
    /// The repository on the attached mount.
    pub(crate) repository: &'a Path,
    /// The deleted checkout's original location.
    pub(crate) folder: &'a Path,
    /// Its last known branch.
    pub(crate) branch: &'a str,
    /// The missing checkout's registration.
    pub(crate) original: &'a TreeRegistration,
    /// The verified staging step, if one was interrupted.
    pub(crate) pending: Option<&'a PendingRebuild>,
}

/// Adds a private tree on the existing branch's commit and registers it *before*
/// it can be moved or checked out. Fails on an unverified stale record, an
/// occupied name, a changed mount, a lost registration or Git's own refusal.
pub(crate) async fn rebuild_tree<F>(
    git: &GitRunner,
    input: Rebuild<'_>,
    register: impl Fn(Option<&PendingRebuild>, &PendingRebuild) -> F,
) -> Result<(String, PendingRebuild), TreeRebuildError>
where
    F: Future<Output = Result<(), WriteError>> + Send,
{
    let Rebuild {
        place,
        repository,
        folder,
        branch,
        original,
        pending,
    } = input;
    let ref_name = format!("{BRANCH_REF_PREFIX}{branch}");
    let head = read_ref_heads(
        git,
        place,
        repository,
        &[ref_name.as_str()],
        UpstreamDistanceRead::Skipped,
    )
    .await?
    .remove(&ref_name)
    .ok_or_else(|| TreeRebuildError::BranchGone(branch.to_owned()))?
    .commit;
    let common = read_git_common_folder(git, place, repository, None).await?;
    let proof = pending.map_or(original, PendingRebuild::repository_owner);
    let verified = disk::check_repository(git, place, &common, proof)
        .await
        .map_err(TreeRebuildError::Records)?;
    let refreshed;
    let pending = if let Some(step) = pending
        && proof.text() != verified.text()
    {
        // Preserve the existing phase and both names until the former
        // checkout is removed. A restart can resume either side of removal.
        let mut updated = step.clone();
        match &mut updated.claim {
            RebuildClaim::Adding { previous, .. } => *previous = verified.clone(),
            RebuildClaim::Registered { registration, .. } => *registration = verified.clone(),
        }
        register(Some(step), &updated)
            .await
            .map_err(TreeRebuildError::Registration)?;
        refreshed = updated;
        Some(&refreshed)
    } else {
        pending
    };
    let recovered;
    let pending = if let Some(step) = pending
        && step.owner().is_none()
        && (crate::wsl::entry_kind(git, place, &step.beside)
            .await
            .map_err(TreeRebuildError::Folder)?
            .is_some()
            || find_listed_tree(git, place, repository, &step.beside)
                .await?
                .is_some())
    {
        recovered = step.identify(git, place, repository).await?;
        disk::check_repository(git, place, &common, recovered.registered()?)
            .await
            .map_err(TreeRebuildError::Records)?;
        register(Some(step), &recovered)
            .await
            .map_err(TreeRebuildError::Registration)?;
        Some(&recovered)
    } else {
        pending
    };
    let beside = leftover_name(folder, LeftoverKind::Rebuilding).map_err(TreeRebuildError::Name)?;
    let reason = random_suffix().map_err(TreeRebuildError::Name)?;
    let reserved = PendingRebuild {
        beside: beside.clone(),
        claim: RebuildClaim::Adding {
            previous: pending.map_or(verified, |step| step.repository_owner().clone()),
            reason: reason.clone(),
            head: head.clone(),
        },
    };
    if pending.is_none() {
        register(None, &reserved)
            .await
            .map_err(TreeRebuildError::Registration)?;
    }
    if let Some(pending) = pending
        && crate::wsl::entry_kind(git, place, folder)
            .await
            .map_err(TreeRebuildError::Folder)?
            .is_some()
        && find_listed_tree(git, place, repository, folder)
            .await?
            .is_none()
    {
        pending.finish_move(git, place, &common, folder).await?;
    }
    if let Some(pending) = pending
        && let Some(staged) = find_listed_tree(git, place, repository, &pending.beside).await?
    {
        let rollback = pending.rollback(&staged)?;
        if staged.is_locked {
            pending.unlock(git, place, &common).await?;
        }
        remove_registered(
            git,
            place,
            repository,
            &pending.beside,
            pending.registered()?,
            rollback,
        )
        .await
        .map_err(TreeRebuildError::Records)?;
    }
    if let Some(listed) = find_listed_tree(git, place, repository, folder).await? {
        let present = crate::wsl::entry_kind(git, place, folder)
            .await
            .map_err(TreeRebuildError::Folder)?
            .is_some();
        let (owner, rollback) = match pending {
            Some(step) if is_rebuild_leftover(&listed) => {
                (step.registered()?, step.rollback(&listed)?)
            }
            _ if !present => (
                reserved.repository_owner(),
                Rollback::Missing {
                    branch: branch.to_owned(),
                    base: head.clone(),
                },
            ),
            _ => return Err(TreeRebuildError::FolderTaken(folder.into())),
        };
        remove_registered(git, place, repository, &listed.path, owner, rollback)
            .await
            .map_err(TreeRebuildError::Records)?;
    }
    if pending.is_some() {
        register(pending, &reserved)
            .await
            .map_err(TreeRebuildError::Registration)?;
    }
    disk::check_repository(git, place, &common, reserved.repository_owner())
        .await
        .map_err(TreeRebuildError::Records)?;
    if crate::wsl::entry_kind(git, place, &beside)
        .await
        .map_err(TreeRebuildError::Folder)?
        .is_some()
    {
        return Err(TreeRebuildError::FolderTaken(beside));
    }
    let mut add = in_folder(
        repository,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            "--lock",
            "--reason",
            &reason,
        ],
    );
    add.extend([beside.clone().into_os_string(), OsString::from(&head)]);
    git.run(place, GitCall::write(add)).await?;
    let made = reserved.identify(git, place, repository).await?;
    disk::check_repository(git, place, &common, made.registered()?)
        .await
        .map_err(TreeRebuildError::Records)?;
    register(Some(&reserved), &made)
        .await
        .map_err(TreeRebuildError::Registration)?;
    made.unlock(git, place, &common).await?;
    require_pending(git, place, &made.beside, &made).await?;
    let unborn = format!("{BRANCH_REF_PREFIX}{UNBORN_BRANCH_PREFIX}{reason}");
    let set = in_folder(&made.beside, &["symbolic-ref", "HEAD", &unborn]);
    git.run(place, GitCall::write(set)).await?;
    if crate::wsl::entry_kind(git, place, folder)
        .await
        .map_err(TreeRebuildError::Folder)?
        .is_some()
    {
        return Err(TreeRebuildError::FolderTaken(folder.into()));
    }
    require_pending(git, place, &made.beside, &made).await?;
    disk::position(git, place, &made.beside, folder, made.registered()?)
        .await
        .map_err(TreeRebuildError::Records)?;
    made.finish_move(git, place, &common, folder).await?;
    require_pending(git, place, folder, &made).await?;
    let checkout = in_folder(
        folder,
        &[
            "checkout",
            "--no-recurse-submodules",
            "--no-guess",
            branch,
            "--",
        ],
    );
    if let Err(failure) = git.run(place, GitCall::write(checkout)).await {
        if !is_tree_made(git, place, folder).await.unwrap_or(false)
            || read_current_branch(git, place, folder).await?.as_deref() != Some(branch)
        {
            return Err(failure.into());
        }
        tracing::warn!(
            error = &failure as &(dyn std::error::Error + 'static),
            "a rebuilt worktree's checkout hook failed, so the finished tree is kept"
        );
    }
    Ok((head, made))
}

/// Verifies the exact checkout before continuing a registered rebuild.
/// Fails on any replacement, including a changed linking file.
pub(crate) async fn require_pending(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    pending: &PendingRebuild,
) -> Result<TreeRegistration, TreeRebuildError> {
    read_registration(git, place, folder, RegistrationRead::Check)
        .await?
        .filter(|current| pending.owner() == Some(current))
        .ok_or_else(|| TreeRebuildError::FolderTaken(folder.into()))
}

/// Whether `listed` is a tree a rebuild cut short left half made, never a place to work: one beside
/// a folder under the rebuild's leftover name, or one moved into its folder whose HEAD names, and
/// does not resolve, a branch of the rebuild's own spelling, which no ref holds.
pub(crate) fn is_rebuild_leftover(listed: &ListedWorktree) -> bool {
    let is_beside = listed
        .path
        .file_name()
        .is_some_and(|name| is_leftover_name(name, None, LeftoverKind::Rebuilding));
    let is_moved_in = listed.head_commit.is_none()
        && listed
            .branch_name
            .as_deref()
            .and_then(|branch| branch.strip_prefix(UNBORN_BRANCH_PREFIX))
            .is_some_and(is_random_suffix);
    is_beside || is_moved_in
}

/// git's record of the linked tree it lists at `folder` in the repository at `repository`, both
/// paths compared resolved; `None` when it lists none there. Fails as the listing fails, and with
/// `Resolve` when a folder cannot be resolved.
pub(crate) async fn find_listed_tree(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
) -> Result<Option<ListedWorktree>, LinkedTreeRecordError> {
    let target = folder_key(git, place, folder)
        .await
        .map_err(LinkedTreeRecordError::Resolve)?;
    let mut found = None;
    for listed in read_listed_worktrees(git, place, repository, None).await? {
        if listed.is_main_checkout || listed.is_bare {
            continue;
        }
        if folder_key(git, place, &listed.path)
            .await
            .map_err(LinkedTreeRecordError::Resolve)?
            == target
        {
            if found.is_some() {
                return Err(LinkedTreeRecordError::Resolve(std::io::Error::other(
                    "more than one Git record names this checkout",
                )));
            }
            found = Some(listed);
        }
    }
    Ok(found)
}

impl From<LinkedTreeRecordError> for TreeRebuildError {
    fn from(failure: LinkedTreeRecordError) -> Self {
        match failure {
            LinkedTreeRecordError::Git(failure) => Self::Git(failure),
            LinkedTreeRecordError::Resolve(failure) => Self::Records(failure),
        }
    }
}

// git's own `fatal:` line for a refusal it printed one, else the failure's own message.
fn git_words(failure: &GitError) -> String {
    if let GitError::Exited { stderr, .. } = failure
        && let Some(line) = last_fatal_line(stderr)
    {
        return line.to_owned();
    }
    failure.to_string()
}
