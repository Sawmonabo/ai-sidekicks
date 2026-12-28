//! Carrying a session's uncommitted work onto a new tree: stashed in the folder the session works
//! in, untracked files included, applied on the new tree with its staged set, and dropped only once
//! the session has adopted the new tree. Until then every failure keeps the stash and names the
//! command that recovers it.
//!
//! Apply by commit. Release by commit and registered checkout under the repository's stash
//! lock. A positional drop can pick a different stash even after a fresh lookup.

use std::borrow::Cow;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId, WorkspaceState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};

use crate::git::process::{
    GIT_COMMAND_TIMEOUT, GitCall, GitError, GitRunner, background_read, in_folder,
    read_git_common_folder, strip_line_end,
};
use crate::git::worktree::creation::disk;
use crate::git::worktree::errors::{WorktreeCreateFailureReason, WorktreeRefusal};
use crate::git::worktree::reads::{BRANCH_REF_PREFIX, read_current_branch};
use crate::git::worktree::tree_records::hold_records_in;
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};
use crate::row_guards::{PENDING_CARRY_METADATA_PATH, PREPARING_WORKTREE_METADATA_PATH};

mod release;

const CARRY_STASH_MESSAGE: &str = "uncommitted work carried to a new worktree";

static RECORD_CARRY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
            SET metadata = json_set(metadata, '{PENDING_CARRY_METADATA_PATH}',
                json_object('commit', @commit, 'mount', @mount, 'target', @target,
                            'tree', @tree, 'release', @release,
                            'registration', @registration)),
                updated_at = @now
          WHERE session_id = @session AND repo_mount_id = @mount AND state = '{}'
            AND workflow_run_id IS NULL
            AND json_extract(metadata, '{PREPARING_WORKTREE_METADATA_PATH}') = @tree
            AND json_type(metadata, '{PENDING_CARRY_METADATA_PATH}') IS NULL",
        <&'static str>::from(WorkspaceState::Preparing),
    )
});

// A second stop after a restart claim leaves the evidence for diagnosis. A veto
// or a damaged receipt must never turn into an automatic retry on every run.
static CLAIM_CARRY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces SET metadata = json_set(metadata,
                    '{PENDING_CARRY_METADATA_PATH}.claimed', json('true'))
          WHERE id = @workspace AND state = '{}'
            AND json_extract(metadata, '{PENDING_CARRY_METADATA_PATH}.release') = @release
            AND (@before IS NULL OR metadata = @before)
            AND json_type(metadata, '{PENDING_CARRY_METADATA_PATH}.claimed') IS NULL",
        <&'static str>::from(WorkspaceState::Ready),
    )
});

static FINISH_CARRY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces SET metadata = json_remove(metadata, '{PENDING_CARRY_METADATA_PATH}')
          WHERE id = @workspace
            AND json_extract(metadata, '{PENDING_CARRY_METADATA_PATH}.release') = @release"
    )
});

// Decode the guarded preparation directly, rejecting duplicate keys. A missing or
// damaged receipt gives no authority to remove any stash after adoption.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    pending_carry: AppliedCarry,
    preparing_worktree_id: Option<WorktreeId>,
    checkout_worktree_id: Option<WorktreeId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppliedCarry {
    tree: WorktreeId,
    release: String,
    commit: GitObjectId,
    mount: RepoMountId,
    target: PathBuf,
    registration: String,
}

/// The stash a carry made and the checkout that took it, kept until adoption.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedStash {
    /// The stash's commit.
    pub commit: String,
    worktree_id: WorktreeId,
    release: uuid::Uuid,
    /// Only an adopted destination with this registration can release the stash.
    target: PathBuf,
    /// The verified registration of the destination.
    registration: TreeRegistration,
}

impl CarriedStash {
    /// Record the exact commit that was applied, in the transaction that marks the tree ready.
    /// A missing preparation or a second receipt refuses the transaction.
    pub(crate) fn record_application(
        &self,
        session: SessionId,
        mount: RepoMountId,
        now: &WireInstant,
    ) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(&RECORD_CARRY_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@session", session.text().as_str()),
                text_binding("@mount", mount.text().as_str()),
                text_binding("@tree", self.worktree_id.text().as_str()),
                text_binding("@target", &self.target.to_string_lossy()),
                text_binding("@registration", &self.registration.text()),
                text_binding("@commit", &self.commit),
                text_binding("@release", &self.release.to_string()),
                text_binding("@now", now.as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Recover only the receipt consumed by this adoption. A moved or recreated checkout
    /// cannot inherit it. The current stash list never supplies the applied commit.
    pub(crate) fn adopted(
        metadata: &str,
        mount: RepoMountId,
        worktree_id: WorktreeId,
        target: &Path,
        owner: &TreeRegistration,
    ) -> Option<Self> {
        let receipt = serde_json::from_str::<Receipt>(metadata).ok()?;
        let applied = receipt.pending_carry;
        let release = uuid::Uuid::parse_str(&applied.release).ok()?;
        if release.get_version_num() != 7
            || release.to_string() != applied.release
            // A stopped preparation parked at rootLost can name the same
            // checkout in both slots. Require a name and reject any conflict.
            || receipt.preparing_worktree_id.or(receipt.checkout_worktree_id) != Some(worktree_id)
            || receipt.checkout_worktree_id.is_some_and(|tree| tree != worktree_id)
            || applied.tree != worktree_id
            || applied.mount != mount
            || applied.target.as_os_str() != target.as_os_str()
            || applied.registration != owner.text()
        {
            return None;
        }
        Some(Self {
            commit: applied.commit.as_str().to_owned(),
            worktree_id,
            release,
            target: applied.target,
            registration: owner.clone(),
        })
    }

    /// Claim the interrupted attempt for recovery, or retire this receipt after success.
    pub(crate) fn release_statement(
        &self,
        workspace: WorkspaceId,
        action: ReceiptAction<'_>,
    ) -> WriteStatement {
        let mut bindings = vec![
            text_binding("@workspace", workspace.text().as_str()),
            text_binding("@release", &self.release.to_string()),
        ];
        let sql = match action {
            ReceiptAction::Claim(before) => {
                bindings.push(nullable_text_binding("@before", before));
                CLAIM_CARRY_SQL.as_str()
            }
            ReceiptAction::Finish => FINISH_CARRY_SQL.as_str(),
        };
        WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        }
    }
}

/// The guarded change to the receipt on an adopted worktree.
#[derive(Clone, Copy)]
pub(crate) enum ReceiptAction<'a> {
    /// Allow at most one recovery attempt, retaining the commit if interrupted again.
    Claim(Option<&'a str>),
    /// Release was confirmed.
    Finish,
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

// An admitted filesystem write keeps the reservation until the kernel
// returns. A subsequent carry must not wait indefinitely for that owner.
async fn hold_for_carry(
    git: &GitRunner,
    place: Option<&Place>,
    common: &Path,
) -> io::Result<KeyHold<'static, PathBuf>> {
    tokio::time::timeout(GIT_COMMAND_TIMEOUT, hold_records_in(git, place, common))
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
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
    let _hold = hold_for_carry(git, place, &common)
        .await
        .map_err(|error| create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error))?;
    let message = carry_stash_message(worktree_id, target.registration);
    if find_stash(git, place, target.folder, &message)
        .await
        .map_err(|error| create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error))?
        .is_some()
    {
        return Err(create_failed(
            WorktreeCreateFailureReason::GitInvocationFailed,
            ambiguous(),
        ));
    }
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
    let pushed = match git.run(place, push).await {
        Ok(pushed) => pushed,
        Err(push_failure) => {
            // A push can save the stash and still fail after, so a stash it left is named.
            return Err(
                match find_stash(git, place, target.folder, &message).await {
                    Ok(Some(left)) => {
                        kept_stash_failure(KeptStash::Commit(left.as_str()), push_failure)
                    }
                    Ok(None) => create_failed(
                        WorktreeCreateFailureReason::GitInvocationFailed,
                        push_failure,
                    ),
                    Err(lookup_failure) => kept_stash_failure(
                        KeptStash::Message(&message),
                        CleanupFailures::new(
                            push_failure,
                            vec![lookup_failure],
                            "carrying the uncommitted work",
                        ),
                    ),
                },
            );
        }
    };
    // The runner fixes Git's locale to C. Only this exact successful response
    // means no work was saved. A missing entry after a save is a failed carry.
    if strip_line_end(pushed.stdout) == b"No local changes to save" {
        return Ok(None);
    }
    let commit = find_stash(git, place, target.folder, &message)
        .await
        .map_err(|error| kept_stash_failure(KeptStash::Message(&message), error))?
        .ok_or_else(|| kept_stash_failure(KeptStash::Message(&message), ambiguous()))?;
    let stash = CarriedStash {
        commit: commit.as_str().to_owned(),
        worktree_id: *worktree_id,
        release: mint_uuid_v7(),
        target: target.folder.to_path_buf(),
        registration: target.registration.clone(),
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
    Ok(Some(stash))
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
            "In the session's folder, run `git stash list --format='%H %gs'` and look for \
             \"{message}\". Inspect each candidate with `git stash show --include-untracked \
             <commit>`. Use its full commit ID in `git stash apply --index <commit>`."
        ),
    };
    create_failed(
        WorktreeCreateFailureReason::CarryFailed { recovery },
        failure,
    )
}

/// Releases a carry after adoption. Failures leave the work in the checkout and the caller
/// records the commit for recovery. Only the repository host handles Git's files.
pub(crate) async fn drop_carried_stash(
    git: &GitRunner,
    place: Option<&Place>,
    stash: &CarriedStash,
) -> Result<(), GitError> {
    if let Some(Place::Wsl(distribution)) = place {
        let common = read_git_common_folder(git, place, &stash.target, None).await?;
        let _hold = hold_for_carry(git, place, &common)
            .await
            .map_err(GitError::Read)?;
        let task = disk::Task::ReleaseCarry(Box::new(stash.clone()));
        return disk::request(git, distribution, task)
            .await
            .map_err(GitError::Read);
    }
    stash.clone().release_here(git).await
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

fn ambiguous() -> io::Error {
    io::Error::other("the carried work cannot be identified uniquely in the stash list")
}

// Git writes "On <branch>: <message>". A branch cannot contain a colon, but another
// person's message can, including one immediately before a copy of our marker.
fn names_carry(subject: &[u8], message: &str) -> bool {
    let Some(branch) = subject.strip_prefix(b"On ") else {
        return false;
    };
    let Some(colon) = branch.iter().position(|&byte| byte == b':') else {
        return false;
    };
    colon != 0
        && !branch[..colon].iter().any(u8::is_ascii_whitespace)
        && branch[colon..].strip_prefix(b": ") == Some(message.as_bytes())
}

// Keep only an unambiguous full commit id. The list is advisory for release, which
// independently checks the raw reflog while holding the lock.
async fn find_stash(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    message: &str,
) -> Result<Option<GitObjectId>, GitError> {
    let listing = stash_list(git, place, folder).await?;
    let mut found = None;
    let mut fields = listing.split(|&byte| byte == 0).peekable();
    while let Some(commit) = fields.next() {
        if commit.is_empty() && fields.peek().is_none() {
            break;
        }
        let subject = fields.next().ok_or_else(|| GitError::Read(ambiguous()))?;
        if names_carry(subject, message) {
            if found.is_some() {
                return Err(GitError::Read(ambiguous()));
            }
            let text = String::from_utf8(commit.to_vec())
                .map_err(|error| GitError::Read(io::Error::other(error)))?;
            found = Some(GitObjectId::new(text).ok_or_else(|| GitError::Read(ambiguous()))?);
        }
    }
    Ok(found)
}

async fn stash_list(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<Vec<u8>, GitError> {
    let listing = git
        .run(
            place,
            GitCall::read(background_read(
                folder,
                &["stash", "list", "-z", "--format=%H%x00%gs"],
            )),
        )
        .await?;
    Ok(listing.stdout)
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
