//! The first name a new tree can take, and the tree made at it. Git's branch-name rule judges each
//! candidate first. A name the daemon derived then moves to its next ordinal while a live tree, a
//! branch or a folder holds it, and a name the caller supplied is refused instead. The creation's
//! row then names the candidate before git runs there. `worktree add` makes the tree; its
//! taken-branch or taken-folder line moves a derived name on and refuses a supplied one, and a tree
//! git made before its checkout hook failed is kept, the hook's words beside it.

use std::error::Error;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rusqlite::named_params;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use super::creating_row::{CreatingRow, NameHold};
use super::disk;
use super::{
    MadeTree, NameCollision, WorktreeCreationError, branch_ref_name, create_failed, refused,
};
use crate::git::branch_name_pattern::{do_branches_conflict, read_branch_name_refusal};
use crate::git::process::{
    GitCall, GitError, GitRunner, background_read, in_folder, read_git_common_folder,
};
use crate::git::worktree::errors::{WorktreeCreateFailureReason, WorktreeRefusal};
use crate::git::worktree::naming::{
    WorktreeName, WorktreeNamePlan, read_taken_branch_line, read_taken_folder_line,
};
use crate::git::worktree::reads::{
    RECORD_LOCK_FILE_NAME, has_branch, read_branch_names, read_linked_tree_record,
};
use crate::git::worktree::rows::{
    AttachedMountRow, CreationBase, LIVE_WORKTREE_STATE_PREDICATE, available_add_folder,
};
use crate::git::worktree::tree_records::hold_records_in;

// Use the same reservations as the writer, including retired trees whose
// original folder is still in the process of being removed.
static SELECT_TAKEN_NAME_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS(SELECT 1 FROM worktrees
                        WHERE repo_mount_id = @repo_mount_id
                          AND branch_name = @branch AND {}), {}",
        LIVE_WORKTREE_STATE_PREDICATE.as_str(),
        available_add_folder(),
    )
});

// How the line `worktree add` prints before it makes the tree starts.
const GIT_PREPARING_LINE_START: &str = "Preparing worktree ";

/// Where the walk names and makes trees: the daemon's git and read pool, and the attached mount
/// whose repository every git call runs in.
pub(super) struct NameWalk<'a> {
    /// The daemon's git.
    pub(super) git: &'a GitRunner,
    /// The daemon's read pool, for the live trees on a branch.
    pub(super) reads: &'a DatabaseReadPool,
    /// The mount the tree is made from.
    pub(super) mount: &'a AttachedMountRow,
}

// What a walk judges a name against: every local branch, and the repository's git common folder,
// whose records may name a folder.
struct TakenNames {
    branches: Vec<String>,
    common_folder: PathBuf,
}

/// A transfer fills a fresh tree from a verified index, without checkout hooks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AddKind {
    New,
    Existing,
    Transfer,
}

// What one `worktree add` did.
enum AddOutcome {
    Made(Box<MadeTree>),
    // Git refused the branch as taken, with its line.
    Taken(String),
    // Git refused the folder as taken by something it did not make.
    FolderTaken,
}

impl NameWalk<'_> {
    /// Makes the tree from `base_ref` at the first name git and the index accept: ordinal 1 only
    /// under `Refuse`, each ordinal in turn under `Suffix`, `row` naming each before git runs
    /// there. Git's own check decides; the index, branch and folder reads only spare `Suffix` a
    /// refused git call. Fails with
    /// `worktree.createFailed` (`branchNameInvalid`, `branchNameTaken`, `worktreeFolderTaken`,
    /// `executionRootUnavailable`, `gitInvocationFailed`), `worktree.branchCollision` for a
    /// supplied name a live tree holds, or a read's failure.
    pub(super) async fn make_tree_at_first_free_name(
        &self,
        plan: &WorktreeNamePlan,
        collision: NameCollision,
        base_ref: &GitRefName,
        row: &mut CreatingRow<'_>,
        kind: AddKind,
    ) -> Result<MadeTree, WorktreeCreationError> {
        let collision = if kind == AddKind::Existing {
            NameCollision::Refuse
        } else {
            collision
        };
        let taken = match collision {
            NameCollision::Suffix => Some(self.read_taken_names().await?),
            NameCollision::Refuse => None,
        };
        let common_folder = match &taken {
            Some(taken) => taken.common_folder.clone(),
            None => self.read_common_folder().await?,
        };
        // When a branch occupies the pattern's fixed prefix, every suffix would clash.
        // Ask Git once for its exact refusal even on an automatically chosen name.
        let blocked = taken
            .as_ref()
            .is_some_and(|names| plan.is_prefix_taken(&names.branches));
        let mut ordinal = 1;
        loop {
            let name = plan.name_at(ordinal);
            self.require_valid_branch_name(&name.branch_name).await?;
            match &taken {
                Some(taken) if !blocked => {
                    if !self.is_name_free(&name, taken).await? {
                        ordinal += 1;
                        continue;
                    }
                }
                Some(_) | None => self.refuse_taken_name(&name).await?,
            }
            // The row names the tree before git makes any of it, so a stop leaves no tree unnamed.
            match row.hold(&name).await? {
                NameHold::Held => {}
                NameHold::BranchTaken => match collision {
                    NameCollision::Refuse => {
                        return Err(WorktreeRefusal::BranchCollision {
                            repo_mount_id: self.mount.id,
                            branch_name: branch_ref_name(&name),
                        }
                        .into());
                    }
                    NameCollision::Suffix => {
                        ordinal += 1;
                        continue;
                    }
                },
            }
            match self
                .add_worktree(name, base_ref, &common_folder, kind)
                .await?
            {
                AddOutcome::Made(tree) => return Ok(*tree),
                AddOutcome::Taken(git_line) => {
                    // The blocker can have appeared since we listed the branches.
                    if matches!(collision, NameCollision::Refuse)
                        || blocked
                        || plan.is_prefix_taken(&self.read_branch_names().await?)
                    {
                        return Err(refused(WorktreeCreateFailureReason::BranchNameTaken {
                            git_line,
                        }));
                    }
                    ordinal += 1;
                }
                AddOutcome::FolderTaken => match collision {
                    NameCollision::Refuse => {
                        return Err(refused(WorktreeCreateFailureReason::WorktreeFolderTaken));
                    }
                    NameCollision::Suffix => ordinal += 1,
                },
            }
        }
    }

    /// The first ordinal of `plan` whose branch and folder are free, by the rule `Suffix` walks
    /// with. Fails with `gitInvocationFailed` when the branches cannot be listed, or a read's
    /// failure.
    pub(super) async fn first_free_ordinal(
        &self,
        plan: &WorktreeNamePlan,
    ) -> Result<u32, WorktreeCreationError> {
        let taken = self.read_taken_names().await?;
        if plan.is_prefix_taken(&taken.branches) {
            // Keep the original suggestion so the form can show why the name is unavailable.
            return Ok(1);
        }
        let mut ordinal = 1;
        while !self.is_name_free(&plan.name_at(ordinal), &taken).await? {
            ordinal += 1;
        }
        Ok(ordinal)
    }

    fn place(&self) -> Option<&Place> {
        self.mount.place.as_ref()
    }

    fn repository(&self) -> &Path {
        Path::new(self.mount.canonical_root.as_str())
    }

    // Every local branch, read once per walk; a read that does not complete fails the creation.
    async fn read_branch_names(&self) -> Result<Vec<String>, WorktreeCreationError> {
        read_branch_names(self.git, self.place(), self.repository())
            .await
            .map_err(|failure| {
                create_failed(WorktreeCreateFailureReason::GitInvocationFailed, failure)
            })
    }

    // Git's own branch-name rule, run before any row or tree exists; its refusal carries its line.
    async fn require_valid_branch_name(
        &self,
        branch_name: &str,
    ) -> Result<(), WorktreeCreationError> {
        match read_branch_name_refusal(self.git, self.place(), branch_name).await {
            Ok(None) => Ok(()),
            Ok(Some(line)) => Err(refused(WorktreeCreateFailureReason::BranchNameInvalid {
                line,
            })),
            Err(failure) => Err(create_failed(
                WorktreeCreateFailureReason::GitInvocationFailed,
                failure,
            )),
        }
    }

    // A supplied name is refused while a live tree holds its branch or its folder exists.
    async fn refuse_taken_name(&self, name: &WorktreeName) -> Result<(), WorktreeCreationError> {
        let (taken, available) = self.read_name(name).await?;
        if taken {
            return Err(WorktreeRefusal::BranchCollision {
                repo_mount_id: self.mount.id,
                branch_name: branch_ref_name(name),
            }
            .into());
        }
        if !available || is_folder_present(self.git, self.place(), &name.folder_path).await? {
            return Err(refused(WorktreeCreateFailureReason::WorktreeFolderTaken));
        }
        Ok(())
    }

    // Free when no live tree holds the branch, no branch git has holds it or sits inside or above
    // it, the folder does not exist, and no record git keeps names it, as one a crash left would.
    async fn is_name_free(
        &self,
        name: &WorktreeName,
        taken: &TakenNames,
    ) -> Result<bool, WorktreeCreationError> {
        let (taken_branch, available) = self.read_name(name).await?;
        Ok(available
            && !taken_branch
            && !taken
                .branches
                .iter()
                .any(|branch| do_branches_conflict(branch, &name.branch_name))
            && !is_folder_present(self.git, self.place(), &name.folder_path).await?
            && !disk::has_record_naming(
                self.git,
                self.place(),
                &taken.common_folder,
                &name.folder_path,
            )
            .await
            .map_err(WorktreeCreationError::TreeFolder)?)
    }

    // The branches and the git common folder a walk judges names against, read once per walk; a
    // read that does not complete fails the creation.
    async fn read_taken_names(&self) -> Result<TakenNames, WorktreeCreationError> {
        Ok(TakenNames {
            branches: self.read_branch_names().await?,
            common_folder: self.read_common_folder().await?,
        })
    }

    // The repository's git common folder; a read that does not complete fails the creation.
    async fn read_common_folder(&self) -> Result<PathBuf, WorktreeCreationError> {
        read_git_common_folder(self.git, self.place(), self.repository(), None)
            .await
            .map_err(|failure| {
                create_failed(WorktreeCreateFailureReason::GitInvocationFailed, failure)
            })
    }

    async fn read_name(&self, name: &WorktreeName) -> Result<(bool, bool), WorktreeCreationError> {
        let mount = self.mount.id;
        let branch = name.branch_name.clone();
        let root = name.folder_path.to_string_lossy().into_owned();
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_TAKEN_NAME_SQL)?
                    .query_row(
                        named_params! {
                            "@repo_mount_id": mount.text().as_str(),
                            "@branch": &branch,
                            "@fs_root": &root,
                        },
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?)
            })
            .await
    }

    // `git worktree add -b` at the name's folder, with the repository's hooks and file watch, as
    // the person's own tree gets them, holding the records of the repository whose git common
    // folder is `common_folder` while git writes its record. Refuse an occupied
    // name before making a branch. A completed checkout under the
    // original add lock survives a failing hook.
    async fn add_worktree(
        &self,
        name: WorktreeName,
        base_ref: &GitRefName,
        common_folder: &Path,
        kind: AddKind,
    ) -> Result<AddOutcome, WorktreeCreationError> {
        if let Some(parent) = name.folder_path.parent() {
            disk::ensure_parent(self.git, self.place(), parent)
                .await
                .map_err(|failure| {
                    create_failed(
                        WorktreeCreateFailureReason::ExecutionRootUnavailable,
                        failure,
                    )
                })?;
        }
        // Read first so an undo deletes the branch only when this call made it: git can fail on a
        // bad base before it checks the branch, and the person's own branch of that name stays.
        let is_branch_new =
            !has_branch(self.git, self.place(), self.repository(), &name.branch_name)
                .await
                .map_err(|failure| {
                    create_failed(WorktreeCreateFailureReason::GitInvocationFailed, failure)
                })?;
        let mut arguments = if kind == AddKind::Existing {
            if is_branch_new {
                return Err(refused(WorktreeCreateFailureReason::BaseRefUnresolved));
            }
            in_folder(self.repository(), &["worktree", "add", "--no-guess-remote"])
        } else {
            in_folder(
                self.repository(),
                &["worktree", "add", "-b", &name.branch_name],
            )
        };
        if kind == AddKind::Transfer {
            arguments.push("--no-checkout".into());
        }
        let reason = mint_uuid_v7().to_string();
        arguments.extend([
            OsString::from("--lock"),
            OsString::from("--reason"),
            OsString::from(&reason),
            name.folder_path.clone().into_os_string(),
            OsString::from(base_ref.as_str()),
        ]);
        let records_hold = hold_records_in(self.git, self.place(), common_folder)
            .await
            .map_err(|failure| {
                create_failed(
                    WorktreeCreateFailureReason::ExecutionRootUnavailable,
                    failure,
                )
            })?;
        // Git can create the branch before noticing an occupied folder.
        // Check again after the record hold, without following a replacement link.
        if crate::wsl::entry_kind(self.git, self.place(), &name.folder_path)
            .await
            .map_err(WorktreeCreationError::TreeFolder)?
            .is_some()
        {
            return Ok(AddOutcome::FolderTaken);
        }
        let base = CreationBase {
            commit: self.base_commit(base_ref).await?,
            created_branch: is_branch_new,
            transfer: kind == AddKind::Transfer,
        };
        super::require_repository(self.git, self.mount).await?;
        let add = if base.transfer {
            GitCall::read(arguments).with_environment("GIT_ALLOW_PROTOCOL", "")
        } else {
            GitCall::write(arguments)
        };
        let added = self.git.run(self.place(), add).await;
        let claim = disk::claim_added(
            self.git,
            self.place(),
            common_folder,
            &name.folder_path,
            &reason,
            None,
        )
        .await;
        let (claim, hook_output) = match (added, claim) {
            (Ok(_), Ok(Some(registration))) => (registration, None),
            (Ok(_), Ok(None)) => {
                return Err(refused(
                    WorktreeCreateFailureReason::ExecutionRootUnavailable,
                ));
            }
            (_, Err(error)) => {
                return Err(create_failed(
                    WorktreeCreateFailureReason::GitInvocationFailed,
                    error,
                ));
            }
            (Err(failure), Ok(None)) => {
                // A failing post-checkout hook may itself print a branch collision.
                // Only interpret it as the add's refusal if we did not claim a tree.
                if let Some(outcome) = Self::classify_add_failure(&name, &failure) {
                    return Ok(outcome);
                }
                return Err(create_failed(
                    WorktreeCreateFailureReason::GitInvocationFailed,
                    failure,
                ));
            }
            (Err(failure), Ok(Some(registration))) => {
                if let GitError::Exited { stderr, .. } = &failure
                    && matches!(
                        head_resolves(self.git, self.place(), &name.folder_path).await,
                        Ok(true)
                    )
                {
                    (registration, Some(without_git_preamble(stderr)))
                } else {
                    return Err(create_failed(
                        WorktreeCreateFailureReason::GitInvocationFailed,
                        failure,
                    ));
                }
            }
        };
        drop(records_hold);
        Ok(AddOutcome::Made(Box::new(MadeTree {
            claim,
            name,
            base,
            hook_output,
        })))
    }

    async fn base_commit(&self, base: &GitRefName) -> Result<GitObjectId, WorktreeCreationError> {
        let revision = format!("{}^{{commit}}", base.as_str());
        let args = background_read(
            self.repository(),
            &["rev-parse", "--verify", "--end-of-options", &revision],
        );
        let output = self
            .git
            .run(self.place(), GitCall::read(args))
            .await
            .map_err(|error| {
                create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error)
            })?;
        String::from_utf8(output.stdout)
            .ok()
            .and_then(|text| GitObjectId::new(text.trim().to_owned()))
            .ok_or_else(|| refused(WorktreeCreateFailureReason::BaseRefUnresolved))
    }

    // No checked-out tree under our lock means no authority to remove a
    // branch. Another Git invocation can create it at the very same commit.
    fn classify_add_failure(name: &WorktreeName, failure: &GitError) -> Option<AddOutcome> {
        let GitError::Exited { stderr, .. } = failure else {
            return None;
        };
        if let Some(line) = read_taken_branch_line(stderr) {
            return Some(AddOutcome::Taken(line.to_owned()));
        }
        read_taken_folder_line(stderr, &name.folder_path).map(|_| AddOutcome::FolderTaken)
    }
}

// What the checkout hook printed: git's standard error without the line `worktree add` opens
// with, trimmed.
fn without_git_preamble(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|line| !line.starts_with(GIT_PREPARING_LINE_START))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// Whether `folder` holds a tree git finished making: its own record stands with no `locked` file,
/// and its HEAD resolves. A git ended by its time bound leaves the record locked, so it reads as
/// not made. Fails when the record, the lock or HEAD cannot be read.
pub(super) async fn is_tree_made(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let Some(record_folder) = read_linked_tree_record(git, place, folder).await? else {
        return Ok(false);
    };
    if crate::wsl::entry_kind(
        git,
        place,
        &crate::wsl::join(place, &record_folder, RECORD_LOCK_FILE_NAME),
    )
    .await?
    .is_some()
    {
        return Ok(false);
    }
    head_resolves(git, place, folder).await
}

async fn head_resolves(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let head = git
        .run(
            place,
            GitCall::read(background_read(
                folder,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
            )),
        )
        .await;
    match head {
        Ok(_) => Ok(true),
        Err(failure) if failure.exit_code().is_some() => Ok(false),
        Err(failure) => Err(failure.into()),
    }
}

// Whether `folder` exists; a read that cannot tell fails the creation.
async fn is_folder_present(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<bool, WorktreeCreationError> {
    crate::wsl::entry_kind(git, place, folder)
        .await
        .map(|kind| kind.is_some())
        .map_err(WorktreeCreationError::TreeFolder)
}

#[cfg(test)]
mod tests {

    use super::{AddOutcome, NameWalk};
    use crate::git::process::test_repository::git_in;
    use crate::git::worktree::creation::tests::{CreationFixture, plan_for};
    use crate::git::worktree::reads::has_branch;

    // The person's own tree appears at the name between the walk's free check and `worktree add`,
    // so the final preflight must leave both the folder and the branch alone.
    #[tokio::test]
    async fn an_add_refused_as_existing_leaves_the_tree_standing_at_the_folder() {
        let fixture = CreationFixture::new().await;
        let name = plan_for(&fixture, "fix").name_at(1);
        git_in(
            &fixture.git,
            &fixture.repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "own",
                &name.folder_path.to_string_lossy(),
            ],
        )
        .await;
        std::fs::write(name.folder_path.join("notes.txt"), "kept").expect("its file is written");
        let walk = NameWalk {
            git: &fixture.git,
            reads: &fixture.reads,
            mount: &fixture.mount,
        };
        let branch_name = name.branch_name.clone();
        let folder = name.folder_path.clone();

        let outcome = walk
            .add_worktree(
                name,
                &CreationFixture::base_ref(),
                &fixture.repository.join(".git"),
                super::AddKind::New,
            )
            .await
            .expect("the taken folder is an outcome, not a failure");

        assert!(matches!(outcome, AddOutcome::FolderTaken));
        assert_eq!(
            std::fs::read_to_string(folder.join("notes.txt")).expect("the tree's file is left"),
            "kept"
        );
        let records = std::fs::read_dir(fixture.repository.join(".git").join("worktrees"))
            .expect("the records are listed")
            .count();
        assert_eq!(records, 1, "the person's tree keeps its record");
        assert!(
            !has_branch(&fixture.git, None, &fixture.repository, &branch_name)
                .await
                .expect("the branches are read"),
            "the branch git made before refusing the folder is left"
        );
    }
}
