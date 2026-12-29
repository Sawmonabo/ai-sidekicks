//! Making a worktree: the base its branch is cut from, its branch and folder through the name
//! plan, git's judgment of the name, the tree itself, the uncommitted work it carries, its row and
//! events, and its setup card, opened before git runs and finished once the tree is ready; and, at
//! the daemon's start, the settling of the trees a stop cut off before they were ready.
//!
//! - Git decides a name: its branch-name rule, then `worktree add` against the branches that
//!   exist. A refusal of the name carries the line refusing it. The tree's `creating` row and
//!   `worktree.created` are written before git first runs, and the row is moved to each next name
//!   before git tries it, so a stop never leaves a tree no row names; a refusal before that first
//!   write writes nothing, and one after it marks the row `failed`.
//! - The service records the repository, checkout and Git record together before adoption.
//!   Only an identified, unchanged checkout can be removed after a failure. The new branch
//!   must still point at the original commit and be free before Git can delete its ref.
//! - Carried work is stashed and its stash handed back to the caller, who drops it only once the
//!   tree is adopted, so every failure before that keeps the stash and names the command that
//!   recovers it.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use notify::{RecommendedWatcher, Watcher};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{LifecycleActor, RepoMountId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_contracts::worktree::lifecycle::{
    NewWorktreeSuggestion, RunningHolder, WorktreeId, WorktreeState,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventEmitError, SessionEventLinkage,
};

use self::creating_row::CreatingRow;
use self::free_name::NameWalk;
use self::ownership::{MadeTree, require_repository};
use crate::folder::canonical_path::folder_key;
use crate::git::process::GitRunner;
use crate::git::worktree::carry::{
    CarriedStash, CarryTarget, KeptStash, carry_uncommitted_work, kept_stash_failure,
    require_carry_onto_current_branch,
};
use crate::git::worktree::errors::{WorktreeCreateFailureReason, WorktreeRefusal};
use crate::git::worktree::event_emitter::{EmitWorktreeEventInput, WorktreeEventEmitter};
use crate::git::worktree::naming::{
    WorktreeName, WorktreeNamePlan, WorktreeNaming, WorktreeNamingError,
};
use crate::git::worktree::reads::{has_branch, read_branch_bytes};
use crate::git::worktree::rows::{
    AttachedMountRow, CreationBase, CreationWrite, WorktreeRowChange, WorktreeRowRefusal,
    transition_statement,
};
use crate::git::worktree::service::{WorktreeService, WorktreeServiceError};
use crate::git::worktree::setup::{MadeWorktree, WorktreeSetupError, WorktreeSetupRunner};
use crate::git::worktree::status::NewWorktreeSuggestionSource;
use crate::git::worktree::tree_records::ownership::TreeRegistration;
use crate::trust_envelope::is_contained_within;

mod creating_row;
pub(crate) mod disk;
pub mod fork;
mod free_name;
pub mod interrupted;
mod ownership;
pub mod rebuild;
#[cfg(any(test, feature = "test-support"))]
pub mod test_sources;
mod undo;

// `creating -> failed`, for a creation whose row was written that could not reach `ready`. It
// appends no event: the caller's failed preparation records the failure on the workspace.
static MARK_FAILED_SQL: LazyLock<String> = LazyLock::new(|| {
    let failed = <&'static str>::from(WorktreeState::Failed);
    let creating = <&'static str>::from(WorktreeState::Creating);
    format!(
        "UPDATE worktrees
    SET state = '{failed}', updated_at = @now
  WHERE id = @worktree_id AND state = '{creating}'"
    )
});

/// The statements the worktree creator prepares on a read connection: the live tree on a branch
/// and the trees a stop left being made.
pub const WORKTREE_CREATOR_STATEMENT_CAPACITY: usize = 2;

/// A run of another session live in a folder: the session, the run, an agent's or a workflow's,
/// and the folder as recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRunFolder {
    /// The place that owns this run's checkout.
    pub place: Option<Place>,
    /// The session the run belongs to.
    pub session_id: SessionId,
    /// The run.
    pub holder: RunningHolder,
    /// The folder the run is live in, as its row records it.
    pub folder: PathBuf,
}

impl LiveRunFolder {
    /// Carry and Git actions both protect the same checkout, including nested folders.
    pub async fn overlaps(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        base_key: &Path,
    ) -> std::io::Result<bool> {
        if self.place.as_ref() != place {
            return Ok(false);
        }
        let key = folder_key(git, place, &self.folder).await?;
        Ok(is_contained_within(&key, base_key) || is_contained_within(base_key, &key))
    }
}

/// Why the live runs' folders could not be read; the implementation's own failure is the cause.
#[derive(Debug, thiserror::Error)]
#[error("the folders other sessions' runs are live in could not be read")]
pub struct LiveRunFolderReadError(#[source] pub Box<dyn Error + Send + Sync>);

/// Where creation reads the folders other sessions' runs are live in, so a carry never stashes
/// work from under one: a run whose execution context is unreleased, and a run still queued or
/// starting, at the checkout its session's workspace is in.
pub trait LiveRunFolderReader: Send + Sync {
    /// Every live run of a session other than `session_id`, with its folder and, for an agent's
    /// run, its agent, read together. Fails when the read fails or an agent run's agent cannot be
    /// read.
    fn read_other_sessions_live_runs<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Vec<LiveRunFolder>, LiveRunFolderReadError>>;
}

/// How a new tree is named: a whole branch name the caller supplied, or a tail the branch-name
/// pattern fills in.
#[derive(Clone, Debug)]
pub enum WorktreeNameRequest {
    /// A whole branch name, kept as spelled when the pattern did not make it.
    BranchName(String),
    /// Check out this existing local branch without creating or replacing a ref.
    ExistingBranch(GitRefName),
    /// A tail the pattern fills in.
    Tail(String),
}

impl WorktreeNameRequest {
    /// An existing branch is its own base, which also tells recovery to keep its ref.
    pub(crate) fn base<'a>(&'a self, supplied: Option<&'a GitRefName>) -> Option<&'a GitRefName> {
        match self {
            Self::ExistingBranch(branch) => Some(branch),
            Self::BranchName(_) | Self::Tail(_) => supplied,
        }
    }
}

/// What a taken name does: a supplied one is refused, a derived one takes the first ordinal git
/// and the index both accept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameCollision {
    /// Refused with `worktree.branchCollision`, `worktreeFolderTaken` or git's taken line.
    Refuse,
    /// `-2`, `-3` and on, on the branch and the folder together.
    Suffix,
}

/// What [`WorktreeCreator::create`] makes.
#[derive(Clone, Debug)]
pub struct CreateWorktreeInput {
    /// Authority for the first name reservation. Once held, setup and cleanup own the tree.
    pub cancel_before_queue: Option<AppendCancellation>,
    /// The tree's id, minted by the caller before git runs, so a workspace can name the tree it is
    /// making before it exists.
    pub worktree_id: WorktreeId,
    /// The mount to check out from; it must be attached.
    pub repo_mount_id: RepoMountId,
    /// The session making the tree, recorded on its row and in its folder's short id.
    pub session_id: SessionId,
    /// The run making it; `None` for a prepare before any run.
    pub run_id: Option<RunId>,
    /// Its name.
    pub name: WorktreeNameRequest,
    /// What a taken name does.
    pub on_collision: NameCollision,
    /// The base its branch is cut from; `None` takes the mount's HEAD branch. A leading `-` is
    /// refused.
    pub base_ref: Option<GitRefName>,
    /// The folder whose uncommitted work, untracked files included, the tree takes; refused unless
    /// the base is the branch that folder is on, and while another session's run is live there.
    pub carry_uncommitted_from: Option<PathBuf>,
    /// The person's or agent's id that acted; `None` when the daemon did.
    pub actor: Option<LifecycleActor>,
    /// The id that ties the tree's events to the operation that caused them.
    pub correlation_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}

/// A tree made and recorded `ready`.
#[derive(Clone, Debug)]
pub struct CreatedWorktree {
    /// The checkout and Git record to verify before another service adopts it.
    pub(crate) registration: TreeRegistration,
    /// The tree.
    pub worktree_id: WorktreeId,
    /// Its branch as made, any suffix included.
    pub branch_name: GitRefName,
    /// Its folder.
    pub fs_root: PathBuf,
    /// The base its branch was cut from, as given or resolved.
    pub base_ref: GitRefName,
    /// The stash still holding the carried work, `None` when nothing was carried; the caller
    /// releases it once it has adopted the tree.
    pub carried_stash: Option<CarriedStash>,
}

/// What the creator runs with; `W` is the setup card's file watch.
pub struct WorktreeCreatorDeps<W = RecommendedWatcher> {
    /// The daemon's git.
    pub git: GitRunner,
    /// The daemon's read pool.
    pub reads: Arc<DatabaseReadPool>,
    /// The writer a failed tree's `failed` mark goes through.
    pub writer: Arc<DatabaseWriter>,
    /// The seam the tree's events are appended through.
    pub events: Arc<WorktreeEventEmitter>,
    /// The name plans.
    pub naming: WorktreeNaming,
    /// The attached mount a tree is cut from, and a failed tree's record removal.
    pub worktrees: Arc<WorktreeService>,
    /// The setup card each tree is followed on.
    pub setup: Arc<WorktreeSetupRunner<W>>,
    /// The folders other sessions' runs are live in.
    pub live_run_folders: Arc<dyn LiveRunFolderReader>,
    /// Held per checkout, keyed by its canonical folder, from a carry's last check for another
    /// session's run through its stash; the carry is the one holder.
    pub checkout_lock: Arc<KeyedLock<PathBuf>>,
}

/// Why a tree was not made. A refusal keeps its wire code; every other failure keeps its cause,
/// and the failures of undoing what was made ride beside it.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeCreationError {
    /// A refusal the wire carries: `worktree.createFailed` or `worktree.branchCollision`.
    #[error(transparent)]
    Refused(#[from] WorktreeRefusal),
    /// The mount is not attached (`repoMount.notFound`), or could not be read.
    #[error(transparent)]
    Mount(WorktreeServiceError),
    /// The name plan's facts could not be read.
    #[error(transparent)]
    Naming(#[from] WorktreeNamingError),
    /// The live runs' folders could not be read.
    #[error(transparent)]
    LiveRunFolders(#[from] LiveRunFolderReadError),
    /// The read did not reach the database.
    #[error("the worktree rows did not reach the database")]
    Pool(#[from] DatabaseReadError),
    /// The rows could not be read.
    #[error("the worktree rows could not be read")]
    Database(#[from] rusqlite::Error),
    /// A folder to compare with a live run's could not be resolved.
    #[error("a folder could not be resolved to compare it with a live run's")]
    Folder(#[source] io::Error),
    /// Whether the new tree's folder exists could not be read.
    #[error("whether the new worktree's folder exists could not be read")]
    TreeFolder(#[source] io::Error),
    /// The new tree's folder is no path its row can hold.
    #[error("the new worktree's folder cannot be recorded")]
    FolderText(#[source] TextError),
    /// The row and `worktree.created` were not written.
    #[error("the new worktree's record was not written")]
    Record(#[source] SessionEventEmitError),
    /// The row's move to the next name, its git id or its `failed` mark was not written.
    #[error("the new worktree's row was not written")]
    RowWrite(#[source] WriteError),
    /// The row left `creating` before its move to `ready` committed.
    #[error(transparent)]
    RowMoved(#[from] WorktreeRowRefusal),
    /// The move to `ready` and `worktree.bound` were not written.
    #[error("the new worktree's move to ready was not written")]
    Ready(#[source] SessionEventEmitError),
    /// The setup card could not run on the made tree.
    #[error(transparent)]
    Setup(#[from] WorktreeSetupError),
    /// The suggestion's folder is no path the wire takes.
    #[error("the suggested worktree's folder cannot be sent")]
    SuggestionText(#[source] TextError),
    /// The failure, beside the failures of undoing what was made before it.
    #[error(transparent)]
    Undone(Box<CleanupFailures<WorktreeCreationError, Box<dyn Error + Send + Sync>>>),
}

/// Makes worktrees and answers the create form's suggestion, through one name plan. Each `UPDATE`
/// carries its legal predecessor in its `WHERE`, so the transition table lives in the statements.
pub struct WorktreeCreator<W = RecommendedWatcher> {
    deps: WorktreeCreatorDeps<W>,
    interrupted: tokio::sync::Mutex<Vec<(WorktreeId, Option<CreationBase>)>>,
}

impl<W: Watcher + Send + 'static> WorktreeCreator<W> {
    /// A creator over `deps`.
    pub fn new(deps: WorktreeCreatorDeps<W>) -> Self {
        Self {
            deps,
            interrupted: tokio::sync::Mutex::default(),
        }
    }

    /// Makes a worktree: resolves the base, names the branch and folder through the name plan,
    /// records the row with `worktree.created` before git runs at a name, lets git judge the name
    /// and make the tree, verifies and registers it, carries requested work,
    /// records `ready` with `worktree.bound`, and runs the setup card, answering once it ends,
    /// a failed step included. A refusal before the row is written writes nothing; any failure
    /// after it marks the row `failed` and undoes only a verified add. A setup failure
    /// stands on the card. Fails as [`WorktreeCreationError`] says; a carry's stash is kept and
    /// answered, never dropped here.
    pub async fn create(
        &self,
        input: CreateWorktreeInput,
    ) -> Result<CreatedWorktree, WorktreeCreationError> {
        let mount = self
            .deps
            .worktrees
            .require_attached_mount(&input.repo_mount_id)
            .await
            .map_err(WorktreeCreationError::Mount)?;
        let base = input.name.base(input.base_ref.as_ref());
        let base_ref = self.resolve_base_ref(&mount, base).await?;
        if let Some(carry_from) = &input.carry_uncommitted_from {
            require_carry_onto_current_branch(
                &self.deps.git,
                mount.place.as_ref(),
                carry_from,
                base_ref.as_str(),
            )
            .await?;
            self.refuse_carry_while_another_runs(
                carry_from,
                &input.session_id,
                mount.place.as_ref(),
            )
            .await?;
        }

        let worktree_id = input.worktree_id;
        let tree = self
            .begin_tree(&input, &mount, &base_ref, Some(&self.deps.events), None)
            .await?;
        let carried = match &input.carry_uncommitted_from {
            None => None,
            Some(carry_from) => {
                match self
                    .carry_under_checkout_lock(carry_from, &input, &mount, &tree, &base_ref)
                    .await
                {
                    Ok(carried) => carried,
                    Err(failure) => {
                        let undo_failures = self
                            .record_create_failure(&mount, &tree, &worktree_id)
                            .await;
                        self.deps.setup.forget(&worktree_id);
                        return Err(with_undo_failures(failure, undo_failures));
                    }
                }
            }
        };
        let attempt = self.deps.setup.creating(worktree_id);
        if let Err(failure) = self
            .mark_ready(&input, &mount, &tree, &base_ref, carried.as_ref())
            .await
        {
            // The tree that took the work is undone, so the stash is the only copy left.
            let failure = keep_stash_named(carried.as_ref(), failure);
            // A recorded tree's failure stands on its card.
            if let Err(card_failure) = attempt.and_then(|attempt| {
                self.deps.setup.finish_creation(
                    worktree_id,
                    attempt,
                    Some(&describe_error(&failure)),
                )
            }) {
                tracing::warn!(
                    error = &card_failure as &(dyn Error + 'static),
                    "A failed worktree's setup card could not show its failure"
                );
            }
            return Err(failure);
        }
        // A failed step stands on the card for its retry; a setup that could not run fails.
        self.setup_tree(&input, &mount, &tree)
            .await
            .map_err(|failure| keep_stash_named(carried.as_ref(), failure))?;
        Ok(CreatedWorktree {
            worktree_id,
            branch_name: branch_ref_name(&tree.name),
            registration: tree.claim.registration,
            fs_root: tree.name.folder_path,
            base_ref,
            carried_stash: carried,
        })
    }

    // The supplied base, else the mount's HEAD branch, else a refusal, never a guess. A leading
    // `-` is refused before any git call, since git would read it as an option.
    async fn resolve_base_ref(
        &self,
        mount: &AttachedMountRow,
        supplied: Option<&GitRefName>,
    ) -> Result<GitRefName, WorktreeCreationError> {
        if let Some(supplied) = supplied {
            if supplied.as_str().starts_with('-') {
                return Err(refused(WorktreeCreateFailureReason::BaseRefOptionLike));
            }
            return Ok(supplied.clone());
        }
        self.default_base(
            mount.place.as_ref(),
            Path::new(mount.canonical_root.as_str()),
        )
        .await
    }

    /// Resolve the implicit base before reserving a tree. A symbolic HEAD alone can name
    /// an unborn branch. Refuse a missing branch separately from a detached HEAD or read error.
    pub(crate) async fn default_base(
        &self,
        place: Option<&Place>,
        repository: &Path,
    ) -> Result<GitRefName, WorktreeCreationError> {
        use WorktreeCreateFailureReason::BaseRefUnresolved;
        let branch = read_branch_bytes(&self.deps.git, place, repository)
            .await
            .map_err(|error| create_failed(BaseRefUnresolved, error))?
            .ok_or_else(|| refused(BaseRefUnresolved))?;
        let name = String::from_utf8(branch).map_err(|e| create_failed(BaseRefUnresolved, e))?;
        let branch = GitRefName::new(name).map_err(|e| create_failed(BaseRefUnresolved, e))?;
        if !has_branch(&self.deps.git, place, repository, branch.as_str())
            .await
            .map_err(|error| {
                create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error)
            })?
        {
            return Err(refused(WorktreeCreateFailureReason::BranchHasNoCommit));
        }
        Ok(branch)
    }

    // Stashing takes the checkout's uncommitted work from under any run working there, so a carry
    // is refused while another session's run is live in that checkout, inside it or around it,
    // naming that run's session and the run.
    async fn refuse_carry_while_another_runs(
        &self,
        folder: &Path,
        session_id: &SessionId,
        place: Option<&Place>,
    ) -> Result<(), WorktreeCreationError> {
        let base_key = folder_key(&self.deps.git, place, folder)
            .await
            .map_err(WorktreeCreationError::Folder)?;
        let live_runs = self
            .deps
            .live_run_folders
            .read_other_sessions_live_runs(session_id)
            .await?;
        for live_run in live_runs {
            if live_run
                .overlaps(&self.deps.git, place, &base_key)
                .await
                .map_err(WorktreeCreationError::Folder)?
            {
                return Err(refused(WorktreeCreateFailureReason::CarryCheckoutRunning {
                    running_session_id: live_run.session_id,
                    running_holder: live_run.holder,
                }));
            }
        }
        Ok(())
    }

    // The tree at the first free name of the plan the input asks for, `row` naming each name
    // before git runs there.
    async fn begin_tree(
        &self,
        input: &CreateWorktreeInput,
        mount: &AttachedMountRow,
        base_ref: &GitRefName,
        events: Option<&WorktreeEventEmitter>,
        transfer: Option<WorktreeNamePlan>,
    ) -> Result<MadeTree, WorktreeCreationError> {
        // Opened before git runs, so the card the tree's `worktree.created` names is already open.
        let worktree_id = input.worktree_id;
        if transfer.is_none() {
            self.deps.setup.begin(worktree_id);
        }
        let mut row = CreatingRow::new(&self.deps.writer, events, input, base_ref);
        // Unverified artifacts survive a failed walk, named by its failed row.
        match self
            .make_tree(input, mount, base_ref, &mut row, transfer)
            .await
        {
            Ok(tree) => {
                let write = tree.write(CreationWrite::Register, &worktree_id, mount);
                if let Err(error) = self.deps.writer.write(vec![write]).await {
                    self.deps.setup.forget(&worktree_id);
                    // No positive registration means no authority to remove the checkout.
                    let failures = row
                        .mark_failed()
                        .await
                        .err()
                        .into_iter()
                        .map(Into::into)
                        .collect();
                    return Err(with_undo_failures(
                        WorktreeCreationError::RowWrite(error),
                        failures,
                    ));
                }
                Ok(tree)
            }
            Err(failure) => {
                self.deps.setup.forget(&worktree_id);
                let mark_failures: Vec<Box<dyn Error + Send + Sync>> = row
                    .mark_failed()
                    .await
                    .err()
                    .into_iter()
                    .map(|mark_failure| Box::new(mark_failure) as Box<dyn Error + Send + Sync>)
                    .collect();
                Err(with_undo_failures(failure, mark_failures))
            }
        }
    }

    async fn setup_tree(
        &self,
        input: &CreateWorktreeInput,
        mount: &AttachedMountRow,
        tree: &MadeTree,
    ) -> Result<(), WorktreeCreationError> {
        let setup = &self.deps.setup;
        let attempt = setup.creating(input.worktree_id)?;
        let result = async {
            tree.require_current(&self.deps.git, mount).await?;
            setup
                .tree_made(
                    attempt,
                    MadeWorktree {
                        worktree_id: input.worktree_id,
                        registration: tree.claim.registration.clone(),
                        tree_path: tree.name.folder_path.clone(),
                        repository_root: PathBuf::from(mount.canonical_root.as_str()),
                        repo_mount_id: input.repo_mount_id,
                        place: mount.place.clone(),
                        hook_output: tree.hook_output.clone(),
                    },
                )
                .await?;
            tree.require_current(&self.deps.git, mount).await
        }
        .await;
        let failure = result.as_ref().err().map(|error| describe_error(error));
        let published = setup.finish_creation(input.worktree_id, attempt, failure.as_deref());
        result?;
        published?;
        Ok(())
    }

    async fn make_tree(
        &self,
        input: &CreateWorktreeInput,
        mount: &AttachedMountRow,
        base_ref: &GitRefName,
        row: &mut CreatingRow<'_>,
        transfer: Option<WorktreeNamePlan>,
    ) -> Result<MadeTree, WorktreeCreationError> {
        let (plan, kind) = if let Some(plan) = transfer {
            (plan, free_name::AddKind::Transfer)
        } else {
            let kind = if matches!(input.name, WorktreeNameRequest::ExistingBranch(_)) {
                free_name::AddKind::Existing
            } else {
                free_name::AddKind::New
            };
            (self.name_plan(input, mount).await?, kind)
        };
        self.name_walk(mount)
            .make_tree_at_first_free_name(&plan, input.on_collision, base_ref, row, kind)
            .await
    }

    async fn name_plan(
        &self,
        input: &CreateWorktreeInput,
        mount: &AttachedMountRow,
    ) -> Result<WorktreeNamePlan, WorktreeCreationError> {
        let base = self
            .deps
            .naming
            .base_for(
                &self.deps.git,
                mount.place.as_ref(),
                &input.repo_mount_id,
                &input.session_id,
            )
            .await?;
        Ok(match &input.name {
            WorktreeNameRequest::ExistingBranch(branch) => {
                WorktreeNamePlan::for_branch_name(base, branch.as_str())
            }
            WorktreeNameRequest::Tail(tail) => WorktreeNamePlan::for_tail(base, tail.clone()),
            WorktreeNameRequest::BranchName(branch_name) => {
                WorktreeNamePlan::for_branch_name(base, branch_name)
            }
        })
    }

    // Checks again right before the stash for a run another session started while git made the
    // tree. The checkout's lock keeps a run from being bound there between that check and the
    // stash; the caller holds the workspace's preparation lock, taken first.
    async fn carry_under_checkout_lock(
        &self,
        carry_from: &Path,
        input: &CreateWorktreeInput,
        mount: &AttachedMountRow,
        tree: &MadeTree,
        base: &GitRefName,
    ) -> Result<Option<CarriedStash>, WorktreeCreationError> {
        let checkout_key = folder_key(&self.deps.git, mount.place.as_ref(), carry_from)
            .await
            .map_err(WorktreeCreationError::Folder)?;
        let _checkout_hold = self.deps.checkout_lock.acquire(checkout_key).await;
        self.refuse_carry_while_another_runs(carry_from, &input.session_id, mount.place.as_ref())
            .await?;
        tree.require_current(&self.deps.git, mount).await?;
        Ok(carry_uncommitted_work(
            &self.deps.git,
            mount.place.as_ref(),
            carry_from,
            CarryTarget {
                folder: &tree.name.folder_path,
                branch: &tree.name.branch_name,
                base: base.as_str(),
                registration: &tree.claim.registration,
            },
            &input.worktree_id,
        )
        .await?)
    }

    // Revalidate after the last wait and commit the exact registration in the
    // binding transaction. A failure leaves recovery evidence on the failed row.
    async fn mark_ready(
        &self,
        input: &CreateWorktreeInput,
        mount: &AttachedMountRow,
        tree: &MadeTree,
        base_ref: &GitRefName,
        carried: Option<&CarriedStash>,
    ) -> Result<(), WorktreeCreationError> {
        let worktree_id = input.worktree_id;
        if let Err(error) = tree.require_current(&self.deps.git, mount).await {
            let failures = self.record_create_failure(mount, tree, &worktree_id).await;
            return Err(with_undo_failures(error, failures));
        }
        let now = WireInstant::now();
        let mut transactional_prelude = vec![tree.write(CreationWrite::Bind, &worktree_id, mount)];
        if let Some(carried) = carried {
            transactional_prelude.push(carried.record_application(
                input.session_id,
                mount.id,
                &now,
            ));
        }
        let emitted = self
            .deps
            .events
            .emit_worktree_bound(
                event_input(input, worktree_id),
                &tree.name.folder_path,
                base_ref,
                SessionEventLinkage {
                    occurred_at: Some(now.clone()),
                    correlation_id: input.correlation_id.clone(),
                    transactional_prelude,
                    ..SessionEventLinkage::default()
                },
            )
            .await;
        let Err(failure) = emitted else {
            return Ok(());
        };
        let original = explain_ready_failure(failure, worktree_id);
        let undo_failures = self.record_create_failure(mount, tree, &worktree_id).await;
        Err(with_undo_failures(original, undo_failures))
    }

    // Only an affirmative transition of this exact registration authorizes
    // rollback. A lost write reply may mean a binding already committed.
    async fn record_create_failure(
        &self,
        mount: &AttachedMountRow,
        tree: &MadeTree,
        worktree_id: &WorktreeId,
    ) -> Vec<Box<dyn Error + Send + Sync>> {
        if let Err(failure) = self
            .deps
            .writer
            .write(vec![tree.write(
                CreationWrite::Rollback,
                worktree_id,
                mount,
            )])
            .await
        {
            return vec![failure.into()];
        }
        let mut failures = undo::undo_unrecorded_tree(&self.deps.git, mount, tree).await;
        if let Err(failure) = self
            .deps
            .writer
            .write(vec![tree.write(CreationWrite::Fail, worktree_id, mount)])
            .await
        {
            failures.push(failure.into());
        }
        failures
    }

    fn name_walk<'a>(&'a self, mount: &'a AttachedMountRow) -> NameWalk<'a> {
        NameWalk {
            git: &self.deps.git,
            reads: &self.deps.reads,
            mount,
        }
    }
    async fn free_name_plan(
        &self,
        repo_mount_id: &RepoMountId,
        session_id: &SessionId,
        tail: String,
    ) -> Result<(WorktreeNamePlan, u32), WorktreeCreationError> {
        let mount = self
            .deps
            .worktrees
            .require_attached_mount(repo_mount_id)
            .await
            .map_err(WorktreeCreationError::Mount)?;
        let base = self
            .deps
            .naming
            .base_for(
                &self.deps.git,
                mount.place.as_ref(),
                repo_mount_id,
                session_id,
            )
            .await
            .map_err(WorktreeCreationError::Naming)?;
        let plan = WorktreeNamePlan::for_tail(base, tail);
        // An untitled session's suggestion carries no tail, so there is no name to walk.
        let ordinal = if plan.name_at(1).tail.is_empty() {
            1
        } else {
            self.name_walk(&mount).first_free_ordinal(&plan).await?
        };
        Ok((plan, ordinal))
    }
}

impl<W: Watcher + Send + 'static> NewWorktreeSuggestionSource for WorktreeCreator<W> {
    // The form's parts for the session's next tree on the mount, from the same plan `create`
    // names a tree with: the tail from the session's title, at the first ordinal whose branch and
    // folder are free, so the form never opens on a refusal.
    fn suggest_new_worktree<'a>(
        &'a self,
        repo_mount_id: &'a RepoMountId,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<NewWorktreeSuggestion, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let tail = self
                .deps
                .naming
                .read_suggested_tail(session_id, None)
                .await
                .map_err(WorktreeCreationError::Naming)?;
            let (plan, ordinal) = self.free_name_plan(repo_mount_id, session_id, tail).await?;
            Ok(plan
                .describe_at(ordinal)
                .map_err(WorktreeCreationError::SuggestionText)?)
        })
    }
}

/// `original` beside the failures of undoing what was made before it; `original` alone when the
/// undo had none, so its refusal keeps its type.
fn with_undo_failures(
    original: WorktreeCreationError,
    undo_failures: Vec<Box<dyn Error + Send + Sync>>,
) -> WorktreeCreationError {
    if undo_failures.is_empty() {
        return original;
    }
    WorktreeCreationError::Undone(Box::new(CleanupFailures::new(
        original,
        undo_failures,
        "worktree creation",
    )))
}

// `worktree_id`'s `creating -> failed`. No row count is required of it: the creation's failure is
// the one to report.
fn mark_failed_statement(worktree_id: &WorktreeId) -> WriteStatement {
    transition_statement(
        MARK_FAILED_SQL.as_str(),
        worktree_id,
        &WireInstant::now(),
        None,
    )
}

/// `worktree.createFailed` for `reason`, with nothing underneath.
fn refused(reason: WorktreeCreateFailureReason) -> WorktreeCreationError {
    WorktreeRefusal::CreateFailed {
        reason,
        source: None,
    }
    .into()
}

/// `worktree.createFailed` for `reason`, keeping `failure` as its source.
fn create_failed(
    reason: WorktreeCreateFailureReason,
    failure: impl Error + Send + Sync + 'static,
) -> WorktreeCreationError {
    WorktreeRefusal::CreateFailed {
        reason,
        source: Some(Box::new(failure)),
    }
    .into()
}

// A failure after the carry's stash was pushed names the stash, which holds the only copy of the
// work once the tree that took it is undone.
fn keep_stash_named(
    carried: Option<&CarriedStash>,
    failure: WorktreeCreationError,
) -> WorktreeCreationError {
    match carried {
        Some(carried) => kept_stash_failure(KeptStash::Commit(&carried.commit), failure).into(),
        None => failure,
    }
}

// The move to `ready`'s failure: the row-moved refusal when the writer refused it, else the
// append's failure as it came.
fn explain_ready_failure(
    failure: SessionEventEmitError,
    worktree_id: WorktreeId,
) -> WorktreeCreationError {
    let write = match failure.into_write_error() {
        Ok(write) => write,
        Err(failure) => return WorktreeCreationError::Ready(failure),
    };
    match WorktreeRowRefusal::explain(write, worktree_id, WorktreeRowChange::MarkReady) {
        Ok(refusal) => refusal.into(),
        Err(write) => WorktreeCreationError::Ready(SessionEventEmitError::Append(
            SessionEventAppendError::Append(EventAppendError::Write(write)),
        )),
    }
}

fn event_input(input: &CreateWorktreeInput, worktree_id: WorktreeId) -> EmitWorktreeEventInput {
    EmitWorktreeEventInput {
        session_id: input.session_id,
        worktree_id,
        repo_mount_id: Some(input.repo_mount_id),
        workspace_id: None,
        actor: input.actor.clone(),
    }
}

fn branch_ref_name(name: &WorktreeName) -> GitRefName {
    GitRefName::new(name.branch_name.clone()).expect("a branch name git's rule took is text")
}

#[cfg(test)]
mod tests;
