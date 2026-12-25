//! Carrying a session's uncommitted work onto a new tree: stashed in the folder the session works
//! in, untracked files included, applied on the new tree with its staged set, and dropped only once
//! the session has adopted the new tree. Until then every failure keeps the stash and names the
//! command that recovers it.
//!
//! The stash is found again by its commit, never by its place in the list: `stash drop` takes only
//! a `stash@{n}` selector, which a stash pushed meanwhile moves, while `stash apply` takes the
//! commit itself.

use std::error::Error;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_std::cleanup_failures::CleanupFailures;

use crate::git::process::{
    GitCall, GitError, GitRunner, background_read, in_folder, read_git_common_folder,
};
use crate::git::worktree::errors::{WorktreeCreateFailureReason, WorktreeRefusal};
use crate::git::worktree::reads::{BRANCH_REF_PREFIX, read_current_branch};
use crate::git::worktree::tree_records::hold_records_in;
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};

const CARRY_STASH_MESSAGE: &str = "uncommitted work carried to a new worktree";

/// The stash a carry made and the checkout that took it, kept until adoption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarriedStash {
    /// The stash's commit.
    pub commit: String,
    /// Only an adopted destination with this registration can release the stash.
    pub(crate) target: PathBuf,
    /// The verified registration of the destination.
    pub(crate) registration: TreeRegistration,
}

/// The service's new tree and the source branch it was made from.
#[derive(Clone, Copy)]
pub(crate) struct CarryTarget<'a> {
    /// The checkout receiving the changes.
    pub(crate) folder: &'a Path,
    /// The branch receiving the changes.
    pub(crate) branch: &'a str,
    /// The source branch.
    pub(crate) base: &'a str,
    /// The registration held by the new checkout.
    pub(crate) registration: &'a TreeRegistration,
}

impl CarryTarget<'_> {
    async fn check(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        source: &Path,
    ) -> Result<(), WorktreeRefusal> {
        let common = |folder: PathBuf| async move {
            let path = read_git_common_folder(git, place, &folder, None)
                .await
                .map_err(std::io::Error::other)?;
            crate::wsl::real_path(git, place, &path).await
        };
        let (from, to) = tokio::try_join!(common(source.into()), common(self.folder.into()))
            .map_err(|error| {
                create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error)
            })?;
        if from != to {
            return Err(WorktreeRefusal::CreateFailed {
                reason: WorktreeCreateFailureReason::CarryBaseMismatch,
                source: None,
            });
        }
        require_carry_onto_current_branch(git, place, source, self.base).await?;
        require_carry_onto_current_branch(git, place, self.folder, self.branch).await?;
        let current = read_registration(git, place, self.folder, RegistrationRead::Check)
            .await
            .map_err(|error| {
                create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error)
            })?;
        if current.as_ref() != Some(self.registration) {
            return Err(WorktreeRefusal::CreateFailed {
                reason: WorktreeCreateFailureReason::ExecutionRootUnavailable,
                source: None,
            });
        }
        Ok(())
    }
}

/// How the person finds a kept stash: by its commit, or by its message when the commit could not
/// be read.
#[derive(Clone, Copy, Debug)]
pub(crate) enum KeptStash<'a> {
    /// The stash's commit.
    Commit(&'a str),
    /// The stash's message, as `git stash list` shows it.
    Message(&'a str),
}

/// Refuses the carry unless `base_ref` is the branch `folder` is on: the work was made against that
/// branch, so only a tree cut from it takes the work as it stands. Runs before any tree is made.
/// Fails with `createFailed`: `gitInvocationFailed` when the branch cannot be read,
/// `carryBaseMismatch` for another branch or a detached HEAD.
pub(crate) async fn require_carry_onto_current_branch(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    base_ref: &str,
) -> Result<(), WorktreeRefusal> {
    let current_branch = read_current_branch(git, place, folder)
        .await
        .map_err(|failure| {
            create_failed(WorktreeCreateFailureReason::GitInvocationFailed, failure)
        })?;
    let base_branch = base_ref.strip_prefix(BRANCH_REF_PREFIX).unwrap_or(base_ref);
    // A detached HEAD is on no branch, so no base matches it.
    if current_branch.as_deref() != Some(base_branch) {
        return Err(WorktreeRefusal::CreateFailed {
            reason: WorktreeCreateFailureReason::CarryBaseMismatch,
            source: None,
        });
    }
    Ok(())
}

/// Stashes `from_folder`'s uncommitted work, untracked files included, and applies it on
/// `to_folder` with its staged set; the stash is kept. Nothing to carry is no stash and `None`.
/// The stash is found by a message naming `worktree_id`, so another stash pushed in the same
/// repository at the same moment is never taken for it. Fails with `createFailed`:
/// `gitInvocationFailed` when the push fails and left no stash, and `carryFailed`, naming the
/// command that recovers the kept stash, when a push that saved still fails, the stash cannot be
/// found again or the apply fails; the caller undoes the new tree.
pub(crate) async fn carry_uncommitted_work(
    git: &GitRunner,
    place: Option<&Place>,
    from_folder: &Path,
    target: CarryTarget<'_>,
    worktree_id: &WorktreeId,
) -> Result<Option<CarriedStash>, WorktreeRefusal> {
    let common = read_git_common_folder(git, place, target.folder, None)
        .await
        .map_err(|error| create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error))?;
    let _hold = hold_records_in(git, place, &common)
        .await
        .map_err(|error| create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error))?;
    let message = carry_stash_message(worktree_id, target.registration);
    let is_carry_stash = carry_stash_matcher(&message);
    target.check(git, place, from_folder).await?;
    let push = GitCall::write(in_folder(
        from_folder,
        &[
            "stash",
            "push",
            "--include-untracked",
            "--message",
            &message,
        ],
    ));
    if let Err(push_failure) = git.run(place, push).await {
        // A push can save the stash and still fail after, so a stash it left is named.
        return Err(
            match find_stash(git, place, target.folder, is_carry_stash).await {
                Ok(Some(left)) => kept_stash_failure(KeptStash::Commit(&left.commit), push_failure),
                Ok(None) => create_failed(
                    WorktreeCreateFailureReason::GitInvocationFailed,
                    push_failure,
                ),
                Err(lookup_failure) => create_failed(
                    WorktreeCreateFailureReason::GitInvocationFailed,
                    CleanupFailures::new(
                        push_failure,
                        vec![lookup_failure],
                        "carrying the uncommitted work",
                    ),
                ),
            },
        );
    }
    // The push took the work out of the folder, so a failure from here names the stash holding it.
    let stash = match find_stash(git, place, target.folder, is_carry_stash).await {
        Ok(Some(stash)) => stash,
        Ok(None) => return Ok(None),
        Err(lookup_failure) => {
            return Err(kept_stash_failure(
                KeptStash::Message(&message),
                lookup_failure,
            ));
        }
    };
    target
        .check(git, place, from_folder)
        .await
        .map_err(|error| kept_stash_failure(KeptStash::Commit(&stash.commit), error))?;
    let apply = GitCall::write(in_folder(
        target.folder,
        &["stash", "apply", "--index", &stash.commit],
    ));
    if let Err(apply_failure) = git.run(place, apply).await {
        return Err(kept_stash_failure(
            KeptStash::Commit(&stash.commit),
            apply_failure,
        ));
    }
    Ok(Some(CarriedStash {
        commit: stash.commit,
        target: target.folder.to_path_buf(),
        registration: target.registration.clone(),
    }))
}

/// The failure of a step after the carry's stash was pushed, carrying `failure` as its source:
/// `carryFailed`, its recovery naming the kept stash by its commit, or by its message when the
/// commit could not be read, and how to put it back.
pub(crate) fn kept_stash_failure(
    stash: KeptStash<'_>,
    failure: impl Error + Send + Sync + 'static,
) -> WorktreeRefusal {
    let recovery = match stash {
        KeptStash::Commit(commit) => {
            format!("`git stash apply --index {commit}` in the session's folder puts it back")
        }
        KeptStash::Message(message) => format!(
            "`git stash list` in the session's folder shows it as \"{message}\", and `git stash \
             apply --index` with that entry's `stash@{{n}}` puts it back"
        ),
    };
    create_failed(
        WorktreeCreateFailureReason::CarryFailed { recovery },
        failure,
    )
}

/// The stash a carry onto `worktree_id`'s tree left in the target repository, found by
/// the message naming that tree; `None` where none is left. Fails with git's failure.
pub(crate) async fn find_carried_stash(
    git: &GitRunner,
    place: Option<&Place>,
    worktree_id: &WorktreeId,
    target: &Path,
    registration: &TreeRegistration,
) -> Result<Option<CarriedStash>, GitError> {
    let message = carry_stash_message(worktree_id, registration);
    Ok(
        find_stash(git, place, target, carry_stash_matcher(&message))
            .await?
            .map(|entry| CarriedStash {
                commit: entry.commit,
                target: target.to_path_buf(),
                registration: registration.clone(),
            }),
    )
}

/// Drops the carry's stash, wherever another stash has pushed it in the list; a stash already gone
/// is nothing to drop. Fails with git's failure.
pub(crate) async fn drop_carried_stash(
    git: &GitRunner,
    place: Option<&Place>,
    stash: &CarriedStash,
) -> Result<(), GitError> {
    let common = read_git_common_folder(git, place, &stash.target, None).await?;
    let _hold = hold_records_in(git, place, &common)
        .await
        .map_err(GitError::Read)?;
    let current = read_registration(git, place, &stash.target, RegistrationRead::Check)
        .await
        .map_err(|error| GitError::Read(std::io::Error::other(error)))?;
    if current.as_ref() != Some(&stash.registration) {
        return Err(GitError::Read(std::io::Error::other(
            "the carried worktree changed",
        )));
    }
    let entry = find_stash(git, place, &stash.target, |listed| {
        listed.commit == stash.commit
    })
    .await?;
    if let Some(entry) = entry {
        let drop = GitCall::write(in_folder(
            &stash.target,
            &["stash", "drop", &entry.selector],
        ));
        git.run(place, drop).await?;
    }
    Ok(())
}

/// A rebuild keeps the tree id. Include the original registration so only
/// adoption of the checkout that received the work can release its stash.
pub(crate) fn carry_stash_message(
    worktree_id: &WorktreeId,
    registration: &TreeRegistration,
) -> String {
    let checkout = base16ct::lower::encode_string(&Sha256::digest(registration.text()));
    format!("{CARRY_STASH_MESSAGE} ({worktree_id}, {checkout})")
}

// Whether a stash entry is the one `message` names: its reflog subject, `On <branch>: <message>`,
// ends with it.
fn carry_stash_matcher(message: &str) -> impl Fn(&StashEntry) -> bool {
    let subject_end = format!(": {message}");
    move |entry| entry.subject.ends_with(&subject_end)
}

// One entry of the stash list.
struct StashEntry {
    commit: String,
    // `stash@{n}`, its place in the list now.
    selector: String,
    // The reflog subject, `On <branch>: <message>`.
    subject: String,
}

// The first stash entry `matches` accepts, or `None`; a repository with no stash has none.
async fn find_stash(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    matches: impl Fn(&StashEntry) -> bool,
) -> Result<Option<StashEntry>, GitError> {
    let listing = git
        .run(
            place,
            GitCall::read(background_read(
                folder,
                &["stash", "list", "-z", "--format=%H%x00%gd%x00%gs"],
            )),
        )
        .await?;
    let listing = String::from_utf8_lossy(&listing.stdout);
    // Each entry is three NUL-ended fields, the last ended by the entry's own NUL.
    let fields: Vec<&str> = listing.split('\0').collect();
    Ok(fields
        .as_chunks::<3>()
        .0
        .iter()
        .map(|[commit, selector, subject]| StashEntry {
            commit: commit.trim().to_owned(),
            selector: (*selector).to_owned(),
            subject: (*subject).to_owned(),
        })
        .find(|entry| matches(entry)))
}

fn create_failed(
    reason: WorktreeCreateFailureReason,
    failure: impl Error + Send + Sync + 'static,
) -> WorktreeRefusal {
    WorktreeRefusal::CreateFailed {
        reason,
        source: Some(Box::new(failure)),
    }
}

#[cfg(test)]
mod tests;
