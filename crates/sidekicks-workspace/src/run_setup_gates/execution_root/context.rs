//! A run's execution context row: the facts a binding resolved for it, the guarded statement that
//! writes it and the one that releases it, the binding a run started outside the run engine asks
//! the gate for, and the statements that archive and delete a workflow run's own workspace.

use std::borrow::Cow;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use futures::future::BoxFuture;
use notify::Watcher;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountId, RepoMountState, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::worktree::lifecycle::{BranchContextId, WorktreeId};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::run_workspace::RunWorkspace;
use super::{
    ExecutionRootSetupGate, RootFacts, RunToBind, RunWorkspaceAbsence, cause_of_root, failed,
    root_unavailable, unresolved,
};
use crate::folder::canonical_path::folder_key;
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::source::{CheckoutIdentity, CheckoutSource};
use crate::git::worktree::rows::{outside_reserved_trees, standing_worktree_state_predicate};
use crate::git::worktree::tree_records::ownership::TreeRegistration;
use crate::project::records::AttachedProjectRoot;
use crate::row_guards::{
    CHECKOUT_ROOT_METADATA_PATH, CHECKOUT_TREE_METADATA_PATH, COMMON_DIR_METADATA_PATH,
};
use crate::run_setup_gates::RunSetupGateError;
use crate::service::binding::verify_reviewed_checkout;
use crate::service::checkout::{
    BOUND_OWNER_GUARD, CheckoutOwner, owner_bindings, verify_checkout_path,
};
use crate::service::{WorkspaceService, root_mismatch};

// A direct retry needs both the helper's original checkout and today's
// workspace and branch. A workflow must still hold that same checkout.
// A held run reclaims its own context. Ordinary children follow a live parent.
// Both must still find the verified owner and the same attached repository.
static UPSERT_RUN_CONTEXT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO run_execution_contexts (
    run_id, session_id, workspace_id, execution_mode, execution_root, checkout_root,
    git_common_dir, worktree_id, bound_worktree_id, checkout_identity,
    branch_context_id, created_at, released_at
  )
  SELECT @run_id, @session_id, workspace.id, @execution_mode, @execution_root, @checkout_root,
         @git_common_dir, @worktree_id, @bound_tree, @identity,
         @branch_context_id, @now, NULL
    FROM workspaces AS workspace
    JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
   WHERE workspace.id = @workspace_id
     AND workspace.session_id = @session_id AND workspace.state <> '{archived}'
     AND workspace.repo_mount_id = @repo_mount_id
     AND mount.state = '{attached}'
     AND mount.place IS @place
     AND json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}') IS @git_common_dir
     AND ((@parent IS NOT NULL AND (NOT @retained OR @parent = @run_id)) OR (
          workspace.state = '{ready}' AND workspace.execution_mode = @execution_mode
          AND workspace.fs_root = @execution_root
          AND json_extract(workspace.metadata, '{CHECKOUT_ROOT_METADATA_PATH}') = @checkout_root
          AND json_extract(workspace.metadata, '{CHECKOUT_TREE_METADATA_PATH}')
              IS coalesce(@bound_tree, @worktree_id)))
     AND (@parent IS NULL OR EXISTS (
          SELECT 1 FROM run_execution_contexts AS parent
           WHERE parent.run_id = @parent AND parent.workspace_id = @workspace_id
             AND parent.session_id = @session_id
             AND (parent.released_at IS NOT NULL) = @retained
             AND parent.execution_mode = @execution_mode
             AND parent.git_common_dir IS @git_common_dir
             AND parent.checkout_identity = @identity
             AND parent.worktree_id IS @worktree_id AND parent.bound_worktree_id IS @bound_tree
             AND parent.checkout_root = @checkout_root
             AND parent.execution_root = @execution_root
             AND parent.branch_context_id = @branch_context_id))
     AND (NOT @retained OR @parent = @run_id OR @branch_context_id = (
          SELECT id FROM branch_contexts WHERE workspace_id = @workspace_id
            AND worktree_id IS @worktree_id ORDER BY updated_at DESC, id DESC LIMIT 1))
     AND (@retry_workflow IS NULL OR EXISTS (
          SELECT 1 FROM run_execution_contexts held
           WHERE held.run_id = @retry_workflow AND held.workspace_id = @workspace_id
             AND held.session_id = @session_id AND held.released_at IS NULL
             AND held.checkout_identity = @identity AND held.branch_context_id = @branch_context_id))
     AND {admitted} AND {verified}
     AND EXISTS (SELECT 1 FROM branch_contexts
                  WHERE id = @branch_context_id AND workspace_id = @workspace_id
                    AND worktree_id IS @worktree_id)
     AND (@worktree_id IS NULL OR EXISTS (
          SELECT 1 FROM worktrees AS tree
           WHERE tree.id = @worktree_id AND tree.repo_mount_id = @repo_mount_id
             AND tree.fs_root = @checkout_root AND {standing}
             AND tree.git_registration = @registration AND tree.pending_rebuild IS NULL))
  ON CONFLICT (run_id) DO UPDATE SET
    workspace_id = excluded.workspace_id,
    execution_mode = excluded.execution_mode,
    execution_root = excluded.execution_root,
    checkout_root = excluded.checkout_root,
    git_common_dir = excluded.git_common_dir,
    worktree_id = excluded.worktree_id,
    bound_worktree_id = excluded.bound_worktree_id,
    checkout_identity = excluded.checkout_identity,
    branch_context_id = excluded.branch_context_id,
    released_at = NULL",
        ready = <&'static str>::from(WorkspaceState::Ready),
        archived = <&'static str>::from(WorkspaceState::Archived),
        attached = <&'static str>::from(RepoMountState::Attached),
        standing = standing_worktree_state_predicate("tree"),
        verified = BOUND_OWNER_GUARD.as_str(),
        admitted = outside_reserved_trees("@execution_root"),
    )
});

const RELEASE_RUN_CONTEXT_SQL: &str = "UPDATE run_execution_contexts SET released_at = @now
  WHERE run_id = @run_id AND released_at IS NULL";

const ARCHIVE_RUN_WORKSPACE_SQL: &str = "UPDATE workspaces SET state = @archived, updated_at = @now
  WHERE workflow_run_id = @run_id AND state <> @archived";

/// Binds a run a session starts outside the run engine, a workflow run, in the session's own live
/// workspace, and holds the checkout its context row is written in, which the gate implements.
pub trait SessionRunBinder: Send + Sync {
    /// Binds run `run_id` of `session_id` as an agent run's setup does, a worktree's first root
    /// named from the session's title or else `opening_words`, and answers its context row's
    /// facts, writing nothing of the row. Refuses `workspace.executionRoot.unresolved` wrapping why
    /// the workspace could not be bound, the cause `workspace.notFound` naming the session's newest
    /// workspace when it holds none live; fails when the session never held a workspace or works
    /// in a chat's own folder, which takes no context. A new worktree consumes the
    /// caller check at reservation. Otherwise the run's own write still needs it.
    fn bind_session_run<'a>(
        &'a self,
        session_id: SessionId,
        run_id: &'a str,
        opening_words: &'a str,
        cancel: &'a mut Option<AppendCancellation>,
    ) -> BoxFuture<'a, Result<RunContextBinding, RunSetupGateError>>;

    /// Inherit the caller's live session checkout. Refuse a released or changed binding.
    fn bind_child_run(
        &self,
        session_id: SessionId,
        workflow_run_id: WorkflowRunId,
        parent: WorkflowRunId,
        workspace_id: WorkspaceId,
    ) -> BoxFuture<'_, Result<RunContextBinding, RunSetupGateError>>;

    /// Binds workflow run `workflow_run_id` of `session_id`, started on the project whose folder
    /// `root` is, in a workspace of its own: a bound folder at the project's root on its attached
    /// mount, which the session's reads leave out, prepared and answered as
    /// [`SessionRunBinder::bind_session_run`] answers. Refuses as a workspace bind does before the
    /// workspace is made, and `workspace.executionRoot.unresolved` wrapping why it could not be
    /// bound after.
    fn bind_project_run<'a>(
        &'a self,
        session_id: SessionId,
        workflow_run_id: WorkflowRunId,
        root: &'a AttachedProjectRoot,
    ) -> BoxFuture<'a, Result<RunContextBinding, RunSetupGateError>>;

    /// Deletes the workspace workflow run `workflow_run_id` owns, with its branch contexts, for a
    /// start that made no run or one a stop cut before its run's row, writing nothing into its
    /// chat's log; does nothing where it owns none. Fails as the read or the write fails.
    fn discard_project_run(
        &self,
        workflow_run_id: WorkflowRunId,
    ) -> BoxFuture<'_, Result<(), RunSetupGateError>>;

    /// Waits for and takes the lock of `binding`'s checkout, which the caller holds across the one
    /// write of the binding's [`context_statement`]. Fails if the registered checkout changed.
    fn hold_checkout<'a>(
        &'a self,
        binding: &'a RunContextBinding,
    ) -> BoxFuture<'a, Result<KeyHold<'a, PathBuf>, RunSetupGateError>>;

    /// Tells the projects list that a write holding a context row of `session_id`'s run, or its
    /// release, committed, so the session's live-run figure is read again.
    fn note_context_changed(&self, session_id: SessionId);

    /// Sweeps `session_id` out of a tree removed while a workflow run of it was bound there, once
    /// the write that released the run's context committed, as an agent run's end does. Fails as
    /// the sweep fails.
    fn sweep_released_run(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), RunSetupGateError>>;
}

/// A run bound in its workspace: the facts its context row is written from, and the canonical
/// checkout whose lock that write holds.
#[derive(Debug)]
pub struct RunContextBinding {
    /// A request draft keeps its pin through capture and the checkout lock wait.
    reviewed_commit: Option<GitObjectId>,
    /// The run's id, an agent run's or a workflow run's, which the row is keyed by.
    pub(super) run_id: String,
    /// The source run and whether this admission requires its released checkout.
    pub(super) source: Option<(RunId, bool)>,
    /// A retry cannot outlive the workflow's own hold.
    retry_workflow: Option<WorkflowRunId>,
    /// The run's session.
    pub(super) session_id: SessionId,
    /// The workspace the run works in.
    pub(super) workspace_id: WorkspaceId,
    /// The mount that workspace is on, which the write checks is still attached.
    pub(super) repo_mount_id: RepoMountId,
    /// How the workspace uses its mount.
    pub(super) execution_mode: ExecutionMode,
    /// Where the run works.
    pub(super) execution_root: PathBuf,
    /// The top level of the working tree the run works in.
    pub(super) checkout_root: PathBuf,
    /// The repository's git common folder, which outlives a removed tree.
    pub(super) common_folder: Option<PathBuf>,
    /// The daemon's tree at a worktree's root; `None` for a bound folder.
    pub(super) worktree_id: Option<WorktreeId>,
    /// The machine that owns this checkout.
    pub(super) place: Option<Place>,
    /// The registered checkout surrounding a bound folder.
    bound: Option<CheckoutOwner>,
    /// The original evidence for this run's checkout, including personal folders.
    identity: Box<CheckoutIdentity>,
    /// The workspace's branch context for the root.
    pub(super) branch_context_id: BranchContextId,
    /// The checkout resolved, which keys the checkout's lock.
    pub(super) checkout_key: PathBuf,
}

/// The binding of `run` in `workspace` at the root `facts` names, its checkout resolved for the
/// checkout's lock. Fails when the checkout cannot be verified.
pub(super) async fn run_context_binding(
    git: &GitRunner,
    service: &WorkspaceService,
    run: &RunToBind<'_>,
    workspace: &RunWorkspace,
    facts: RootFacts,
) -> Result<RunContextBinding, RunSetupGateError> {
    let checkout_key = folder_key(git, workspace.place.as_ref(), &facts.checkout_root)
        .await
        .map_err(failed)?;
    if facts.common_folder != workspace.mount_common_folder {
        return Err(RunSetupGateError::Refused(root_mismatch().into()));
    }
    let bound = match facts.bound_tree {
        Some(id) => service
            .bound_checkout(
                workspace.repo_mount_id,
                workspace.place.as_ref(),
                &facts.checkout_root,
                Some(id),
            )
            .await
            .map_err(|error| cause_of_root(error.into()))?,
        None => None,
    };
    let mut identity = match facts.parent_identity {
        Some(original) => original,
        None => Box::new(
            CheckoutIdentity::sample(
                git,
                workspace.place.as_ref(),
                &facts.execution_root,
                &facts.checkout_root,
                facts.common_folder.as_deref(),
            )
            .await
            .map_err(failed)?,
        ),
    };
    if let Some(owner) = facts
        .registration
        .as_ref()
        .or_else(|| bound.as_ref().map(|tree| &tree.registration))
    {
        identity.bind(owner).map_err(|source| {
            RunSetupGateError::Refused(DomainError::from(root_mismatch()).with_source(source))
        })?;
    }
    if facts.worktree_id.is_some() && identity.linked().is_none() {
        return Err(RunSetupGateError::Refused(root_mismatch().into()));
    }
    let binding = RunContextBinding {
        reviewed_commit: workspace
            .request_head
            .as_ref()
            .map(|head| head.head_commit_id.clone()),
        bound,
        run_id: run.run_id.to_owned(),
        source: facts.source,
        retry_workflow: run.workflow_run_id.filter(|_| {
            facts
                .source
                .is_some_and(|(source, retained)| retained && Some(source) != run.agent_run_id)
        }),
        session_id: run.session_id,
        workspace_id: workspace.id,
        repo_mount_id: workspace.repo_mount_id,
        execution_mode: facts.execution_mode,
        execution_root: facts.execution_root,
        checkout_root: facts.checkout_root,
        common_folder: facts.common_folder,
        worktree_id: facts.worktree_id,
        branch_context_id: facts.branch_context_id,
        checkout_key,
        place: workspace.place.clone(),
        identity,
    };
    binding.verify_checkout(git).await?;
    Ok(binding)
}

impl<W: Watcher + Send + 'static> ExecutionRootSetupGate<W> {
    /// Holds the checkout across a context write. Fails if it changed during the wait.
    pub(super) async fn lock_checkout(
        &self,
        binding: &RunContextBinding,
    ) -> Result<KeyHold<'_, PathBuf>, RunSetupGateError> {
        #[cfg(test)]
        self.write_pause.pass().await;
        let hold = self
            .checkout_lock
            .acquire(binding.checkout_key.clone())
            .await;
        binding.verify_checkout(&self.git).await?;
        Ok(hold)
    }
}

impl RunContextBinding {
    /// Keep the exact checkout checked during setup through the first capture.
    pub(super) fn capture_source(&self) -> CheckoutSource {
        CheckoutSource::admitted(
            self.execution_root.clone(),
            self.checkout_root.clone(),
            self.common_folder.clone(),
            self.worktree_id
                .or_else(|| self.bound.as_ref().map(|owner| owner.id)),
            self.identity.clone(),
        )
    }

    // The directory, repository and registration can all change while the lock waits.
    async fn verify_checkout(&self, git: &GitRunner) -> Result<(), RunSetupGateError> {
        let place = self.place.as_ref();
        let mismatch = || RunSetupGateError::Refused(root_mismatch().into());
        if folder_key(git, place, &self.checkout_root)
            .await
            .map_err(failed)?
            != self.checkout_key
        {
            return Err(mismatch());
        }
        verify_checkout_path(
            git,
            place,
            &self.execution_root,
            &self.checkout_root,
            self.common_folder.as_deref(),
        )
        .await
        .map_err(|error| cause_of_root(error.into()))?;
        let current = CheckoutIdentity::sample(
            git,
            place,
            &self.execution_root,
            &self.checkout_root,
            self.common_folder.as_deref(),
        )
        .await
        .map_err(failed)?;
        if &current != self.identity.as_ref() {
            return Err(mismatch());
        }
        if let Some(commit) = &self.reviewed_commit {
            verify_reviewed_checkout(git, place, &self.checkout_root, self.execution_mode, commit)
                .await?;
        }
        Ok(())
    }

    /// Where the run works.
    pub fn execution_root(&self) -> &Path {
        &self.execution_root
    }

    /// The mount the run's workspace is on.
    pub fn repo_mount_id(&self) -> RepoMountId {
        self.repo_mount_id
    }
}

/// The guarded upsert of `binding`'s context row, created at `now`. The
/// root's workspace or child's parent must still own its checkout at commit.
pub fn context_statement(binding: &RunContextBinding, now: &WireInstant) -> WriteStatement {
    let worktree_id = binding.worktree_id.map(|worktree_id| worktree_id.text());
    let mut bindings = Vec::from(owner_bindings(binding.bound.as_ref()));
    bindings.extend([
        text_binding("@run_id", &binding.run_id),
        nullable_text_binding(
            "@retry_workflow",
            binding
                .retry_workflow
                .map(|id| id.text())
                .as_ref()
                .map(UuidText::as_str),
        ),
        (
            "@retained".into(),
            i64::from(binding.source.is_some_and(|(_, retained)| retained)).into(),
        ),
        nullable_text_binding(
            "@parent",
            binding
                .source
                .map(|(id, _)| id.text())
                .as_ref()
                .map(UuidText::as_str),
        ),
        text_binding("@session_id", binding.session_id.text().as_str()),
        text_binding("@workspace_id", binding.workspace_id.text().as_str()),
        text_binding("@repo_mount_id", binding.repo_mount_id.text().as_str()),
        text_binding(
            "@execution_mode",
            <&'static str>::from(binding.execution_mode),
        ),
        text_binding("@execution_root", &binding.execution_root.to_string_lossy()),
        text_binding("@checkout_root", &binding.checkout_root.to_string_lossy()),
        nullable_text_binding(
            "@git_common_dir",
            binding
                .common_folder
                .as_deref()
                .map(Path::to_string_lossy)
                .as_deref(),
        ),
        (Cow::Borrowed("@place"), place_value(binding.place.as_ref())),
        text_binding("@identity", &binding.identity.text()),
        nullable_text_binding(
            "@registration",
            binding
                .worktree_id
                .and(binding.identity.linked())
                .map(TreeRegistration::text)
                .as_deref(),
        ),
        nullable_text_binding("@worktree_id", worktree_id.as_ref().map(UuidText::as_str)),
        text_binding(
            "@branch_context_id",
            binding.branch_context_id.text().as_str(),
        ),
        text_binding("@now", now.as_str()),
    ]);
    WriteStatement {
        sql: Cow::Borrowed(UPSERT_RUN_CONTEXT_SQL.as_str()),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

/// The refusal of a write that `binding`'s [`context_statement`] refused:
/// `workspace.executionRoot.unresolved` wrapping `workspace.rootUnavailable`, with the write's
/// failure as its source, since the workspace left `ready`, its mount was detached or its
/// checkout's removal committed after the binding read them.
pub fn context_write_refusal(
    binding: &RunContextBinding,
    source: impl Error + Send + Sync + 'static,
) -> RunSetupGateError {
    unresolved(
        binding.workspace_id,
        root_unavailable(binding.workspace_id, source),
    )
}

/// The statement that stamps run `run_id`'s context released at `now`; it changes no row for a
/// run with no live context.
pub fn release_run_context_statement(run_id: &str, now: &WireInstant) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RELEASE_RUN_CONTEXT_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", run_id),
            text_binding("@now", now.as_str()),
        ]),
        expected_row_count: None,
    }
}

/// The statement that archives the workspace workflow run `run_id` owns at `now`, as the run ends;
/// it changes no row for a run that owns none.
pub fn archive_run_workspace_statement(run_id: &str, now: &WireInstant) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(ARCHIVE_RUN_WORKSPACE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@archived", <&'static str>::from(WorkspaceState::Archived)),
            text_binding("@run_id", run_id),
            text_binding("@now", now.as_str()),
        ]),
        expected_row_count: None,
    }
}

/// The deletes of the workspaces the workflow runs `runs` selects own, `runs` a subquery of run
/// ids over the statement's bindings, their branch contexts first so the foreign keys hold; a
/// write runs them once those runs' context rows, which name the branch contexts, are gone. They
/// change no row for a run that owns none.
pub fn run_workspace_delete_sql(runs: &str) -> [String; 2] {
    [
        format!(
            "DELETE FROM branch_contexts WHERE workspace_id IN
  (SELECT id FROM workspaces WHERE workflow_run_id IN ({runs}))"
        ),
        format!("DELETE FROM workspaces WHERE workflow_run_id IN ({runs})"),
    ]
}

impl<W: Watcher + Send + Sync + 'static> SessionRunBinder for ExecutionRootSetupGate<W> {
    fn bind_session_run<'a>(
        &'a self,
        session_id: SessionId,
        run_id: &'a str,
        opening_words: &'a str,
        cancel: &'a mut Option<AppendCancellation>,
    ) -> BoxFuture<'a, Result<RunContextBinding, RunSetupGateError>> {
        Box::pin(async move {
            let run = RunToBind {
                session_id,
                run_id,
                agent_run_id: None,
                opening_words: Some(opening_words),
                workspace_id: None,
                workflow_run_id: None,
            };
            let Some(before) = self.read_workspace(&run).await? else {
                return Err(self.refuse_no_live_workspace(session_id).await);
            };
            self.bind_run(&run, &before, cancel)
                .await
                .and_then(|(binding, _hold)| {
                    binding.ok_or_else(|| failed(RunWorkspaceAbsence::Managed(session_id)))
                })
                .map_err(|cause| match &cause {
                    RunSetupGateError::Refused(error)
                        if error.code == RefusalCode::AuthCallerRefused =>
                    {
                        cause
                    }
                    RunSetupGateError::Refused(_) | RunSetupGateError::Failed(_) => {
                        unresolved(before.id, cause)
                    }
                })
        })
    }

    fn bind_child_run(
        &self,
        session_id: SessionId,
        workflow_run_id: WorkflowRunId,
        parent: WorkflowRunId,
        workspace_id: WorkspaceId,
    ) -> BoxFuture<'_, Result<RunContextBinding, RunSetupGateError>> {
        Box::pin(async move {
            let id = workflow_run_id.text();
            let run = RunToBind {
                session_id,
                run_id: id.as_str(),
                agent_run_id: None,
                opening_words: None,
                workspace_id: Some(workspace_id),
                workflow_run_id: None,
            };
            let workspace = self
                .require_workspace(&run)
                .await
                .map_err(|cause| unresolved(workspace_id, cause))?;
            let source =
                RunId::try_from(uuid::Uuid::from(parent)).expect("workflow run ids are run UUIDs");
            self.bind_helper(&run, source, false, &workspace)
                .await
                .map_err(|cause| unresolved(workspace_id, cause))
        })
    }

    fn bind_project_run<'a>(
        &'a self,
        session_id: SessionId,
        workflow_run_id: WorkflowRunId,
        root: &'a AttachedProjectRoot,
    ) -> BoxFuture<'a, Result<RunContextBinding, RunSetupGateError>> {
        Box::pin(async move {
            let workspace_id = self
                .workspaces
                .bind_run_workspace(
                    session_id,
                    root.repo_mount_id,
                    &root.canonical_root,
                    workflow_run_id,
                )
                .await
                .map_err(|error| cause_of_root(error.into()))?;
            let run_id = workflow_run_id.text();
            let run = RunToBind {
                session_id,
                run_id: run_id.as_str(),
                agent_run_id: None,
                opening_words: None,
                workspace_id: Some(workspace_id),
                workflow_run_id: Some(workflow_run_id),
            };
            // The workspace is the run's alone, so no sweep and no move of the session's touch it.
            let hold = self.execution_roots.hold_preparation(workspace_id).await;
            self.bind_held(&run, &hold, &mut None)
                .await
                .and_then(|binding| {
                    binding.ok_or_else(|| failed(RunWorkspaceAbsence::Managed(session_id)))
                })
                .map_err(|cause| unresolved(workspace_id, cause))
        })
    }

    fn discard_project_run(
        &self,
        workflow_run_id: WorkflowRunId,
    ) -> BoxFuture<'_, Result<(), RunSetupGateError>> {
        Box::pin(async move {
            self.workspaces
                .discard_run_workspace(workflow_run_id)
                .await
                .map_err(failed)
        })
    }

    fn hold_checkout<'a>(
        &'a self,
        binding: &'a RunContextBinding,
    ) -> BoxFuture<'a, Result<KeyHold<'a, PathBuf>, RunSetupGateError>> {
        Box::pin(async move {
            self.lock_checkout(binding)
                .await
                .map_err(|cause| unresolved(binding.workspace_id, cause))
        })
    }

    fn note_context_changed(&self, session_id: SessionId) {
        self.list_feed.refresh_sessions(&[session_id]);
    }

    fn sweep_released_run(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), RunSetupGateError>> {
        Box::pin(async move {
            self.moves
                .sweep_from_removed_tree(&session_id)
                .await
                .map_err(RunSetupGateError::Failed)
        })
    }
}
