//! The preparation bracket: the gate, the move into `preparing`, the root's materialization, its
//! branch context, and the move to `ready`; or, on a failure, the move to `rootLost` with why and
//! the undoing of a tree this preparation made. A failed rebuild parks the workspace on its tree's
//! folder, as a gone root is parked, so the next run's setup rebuilds it again.

use std::borrow::Cow;
use std::error::Error;
use std::path::Path;
use std::sync::LazyLock;

use notify::Watcher;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::mount::{WorkspaceDestination, WorkspaceState};
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::worktree::lifecycle::BranchContextId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::bind::{MaterializedRoot, RootMaterialization, RootProvenance, last_error_detail};
use super::{ExecutionRootError, ExecutionRootService, PreparedExecutionRoot};
use crate::git::worktree::carry::{KeptStash, kept_stash_failure};
use crate::git::worktree::reads::tree_name_of;
use crate::git::worktree::rows::execution_inside_tree;
use crate::git::worktree::tree_records::ownership::{RegistrationRead, read_registration};
use crate::row_guards::{
    BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH, COMMON_DIR_METADATA_PATH,
    PREPARING_WORKTREE_METADATA_PATH, assert_mode_offered,
};
use crate::service::preparation::CompletedRootPreparation;
use crate::service::{AttachedMount, WorkspaceRow};
use crate::trust_envelope::same_location;

// What a failure's cleanups name, as a log line says it.
const PREPARATION_OPERATION: &str = "execution root preparation";

// A lost acknowledgment can hide a committed preparation. An existing
// claimant, a changed mount or an adopted tree stops the entire retirement.
static UNADOPTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM workspaces AS workspace
          JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
         WHERE workspace.id = @workspace AND workspace.state = '{}'
           AND mount.id = @mount
           AND json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}') = @common
           AND json_extract(workspace.metadata, '{PREPARING_WORKTREE_METADATA_PATH}') = @tree
           AND NOT EXISTS (SELECT 1 FROM branch_contexts
                            WHERE worktree_id = @tree AND id IS NOT @context)
           AND NOT EXISTS (
             SELECT 1 FROM workspaces AS other
             JOIN repo_mounts AS other_mount ON other_mount.id = other.repo_mount_id
             WHERE other.id <> @workspace AND other.state <> '{archived}'
               AND other_mount.place IS mount.place
               AND ({inside} OR {bound}
                    OR json_extract(other.metadata, '{CHECKOUT_ROOT_METADATA_PATH}') = @root))",
        <&'static str>::from(WorkspaceState::Preparing),
        archived = <&'static str>::from(WorkspaceState::Archived),
        inside = execution_inside_tree("other.fs_root", "@root", "other_mount.place"),
        bound = execution_inside_tree(
            &format!("json_extract(other.metadata, '{BOUND_ROOT_METADATA_PATH}')"),
            "@root",
            "other_mount.place",
        ),
    )
});

/// Whether a preparation passes the write gate first.
#[derive(Debug)]
pub(super) enum BracketGate {
    /// A prepare: the workspace must take writes, or, inside a bracket already open, its mount
    /// must still be reachable and hold its repository.
    Gated(Option<AppendCancellation>),
    /// A requested move, including one waiting for a run to end.
    Move(Option<AppendCancellation>),
    /// A removal sweep or repair writes its own record.
    Ungated,
}

impl<W: Watcher + Send + 'static> ExecutionRootService<W> {
    /// Opens the bracket unless it is open already, behind the gate `gate` names, materializes the
    /// root, writes its branch context and completes the bracket. A failure once the bracket is
    /// open parks the workspace `rootLost` and undoes a tree this call made; a failure after the
    /// carried work's stash was pushed names the stash.
    pub(super) async fn run_bracket(
        &self,
        workspace: &WorkspaceRow,
        mount: &AttachedMount,
        gate: BracketGate,
        mut materialization: RootMaterialization,
    ) -> Result<PreparedExecutionRoot, ExecutionRootError> {
        let workspace_id = workspace.id;
        let execution_mode = materialization.execution_mode();
        // Before the bracket, open or not: an open bracket skips the begin's own check.
        assert_mode_offered(execution_mode, mount)?;
        let preparing = workspace.state == WorkspaceState::Preparing;
        if let BracketGate::Gated(cancel) = &gate {
            if preparing {
                self.workspaces.assert_mount_healthy(workspace_id).await?;
            } else {
                self.workspaces.assert_writable(workspace_id).await?;
            }
            let authorize = || {
                if cancel.as_ref().is_some_and(AppendCancellation::is_canceled) {
                    return Err(DomainError::new(
                        "The caller no longer has permission to prepare a worktree.",
                        RefusalCode::AuthCallerRefused,
                    ));
                }
                Ok(())
            };
            authorize()?;
            // A first bind is already preparing. Resolve the implicit base before either
            // opening a new bracket or reserving a tree in that original preparation.
            if let RootMaterialization::NewWorktree(new) = &mut materialization
                && new.name.base(new.base_ref.as_ref()).is_none()
            {
                let base = self
                    .creator
                    .default_base(mount.place.as_ref(), &mount.canonical_root)
                    .await;
                authorize()?;
                new.base_ref = Some(base?);
            }
        }
        let selected = match &materialization {
            RootMaterialization::ExistingWorktree(tree) => {
                Some((tree.checkout.as_path(), Some(tree.as_ref())))
            }
            RootMaterialization::MovedBoundRoot(path, tree) => {
                Some((path.as_path(), tree.as_deref()))
            }
            RootMaterialization::StoredBoundRoot
            | RootMaterialization::NewWorktree(_)
            | RootMaterialization::RebuiltWorktree(_) => None,
        };
        // A first bind already opened the bracket. A subsequent selection
        // still records its own checkout before reading a branch or root.
        let (cancel_before_queue, moved_to) = match gate {
            BracketGate::Gated(cancel) => (cancel, None),
            BracketGate::Move(cancel) => {
                let (path, _) = selected.expect("an admitted move selects a checkout");
                let destination =
                    if same_location(workspace.place.as_ref(), path, &mount.canonical_root) {
                        WorkspaceDestination::RepoRoot
                    } else {
                        WorkspaceDestination::Worktree {
                            name: tree_name_of(path).map_err(ExecutionRootError::RootText)?,
                        }
                    };
                (cancel, Some(destination))
            }
            BracketGate::Ungated => (None, None),
        };
        if !preparing || selected.is_some() {
            self.workspaces
                .begin_root_preparation(workspace, execution_mode, selected, cancel_before_queue)
                .await?;
        }

        let kept_root = materialization.kept_root_on_failure();
        let kept_root = kept_root.as_deref();
        let materialized = match self.materialize(workspace, mount, materialization).await {
            Ok(materialized) => materialized,
            // Nothing stands to undo: what the creation made, it undid itself.
            Err(failure) => {
                return Err(self
                    .fail_preparation(workspace, failure, Vec::new(), kept_root)
                    .await);
            }
        };
        let branch_context_id = match self.write_branch_context(workspace, &materialized).await {
            Ok(branch_context_id) => branch_context_id,
            Err(failure) => {
                // A root no context names is invisible to the sweep, so it is undone here.
                let undo_failures = self
                    .undo_created_root(workspace, mount, &materialized, None)
                    .await;
                let failure = naming_carried_stash(&materialized, failure);
                return Err(self
                    .fail_preparation(workspace, failure, undo_failures, kept_root)
                    .await);
            }
        };
        let completed = CompletedRootPreparation {
            moved_to,
            mount,
            applied: materialized.carried_stash.as_ref(),
            rebuild: match &materialized.provenance {
                RootProvenance::Rebuilt(rebuilt) => Some((&rebuilt.publish, &rebuilt.branch)),
                RootProvenance::Bound | RootProvenance::Created | RootProvenance::InCheckout(_) => {
                    None
                }
            },
            tree: match &materialized.provenance {
                RootProvenance::InCheckout(owner) => Some((owner.id, &owner.registration)),
                RootProvenance::Created | RootProvenance::Rebuilt(_) | RootProvenance::Bound => {
                    materialized
                        .worktree_id
                        .zip(materialized.registration.as_deref())
                }
            },
            execution_root: materialized.execution_root.clone(),
            checkout_root: materialized.checkout_root.clone(),
            execution_mode: Some(materialized.execution_mode),
            bound_root: materialized.bound_root.clone(),
        };
        if let Err(failure) = self
            .workspaces
            .complete_root_preparation(workspace_id, &completed)
            .await
        {
            let undo_failures = self
                .undo_created_root(workspace, mount, &materialized, Some(branch_context_id))
                .await;
            let failure = naming_carried_stash(&materialized, failure.into());
            // Left `preparing` with no root, a rebuilt tree's workspace would make a new tree.
            if kept_root.is_some() {
                return Err(self
                    .fail_preparation(workspace, failure, undo_failures, kept_root)
                    .await);
            }
            return Err(ExecutionRootError::Preparation {
                workspace_id,
                failure: Box::new(with_cleanup_failures(failure, undo_failures)),
            });
        }
        Ok(PreparedExecutionRoot {
            workspace_id,
            execution_mode: materialized.execution_mode,
            execution_root: materialized.execution_root,
            checkout_root: materialized.checkout_root,
            worktree_id: materialized.worktree_id,
            branch_context_id,
        })
    }

    // Records `failure` on the workspace, `preparing` to `rootLost` on `kept_root` when named, so
    // its runs block in setup; the recording's own failure rides beside `failure` with
    // `cleanup_failures`, and a workspace whose recording failed stays `preparing`, which a later
    // prepare reads as an open bracket.
    async fn fail_preparation(
        &self,
        workspace: &WorkspaceRow,
        failure: ExecutionRootError,
        mut cleanup_failures: Vec<Box<dyn Error + Send + Sync>>,
        kept_root: Option<&Path>,
    ) -> ExecutionRootError {
        if let Err(recording) = self
            .workspaces
            .fail_root_preparation(workspace.id, &last_error_detail(&failure), kept_root)
            .await
        {
            cleanup_failures.push(Box::new(recording));
        }
        ExecutionRootError::Preparation {
            workspace_id: workspace.id,
            failure: Box::new(with_cleanup_failures(failure, cleanup_failures)),
        }
    }

    // Only a tree made by this preparation can be retired. Remove its
    // context in the same transaction, never ahead of the adoption check.
    async fn undo_created_root(
        &self,
        workspace: &WorkspaceRow,
        mount: &AttachedMount,
        materialized: &MaterializedRoot,
        branch_context_id: Option<BranchContextId>,
    ) -> Vec<Box<dyn Error + Send + Sync>> {
        let (RootProvenance::Created, Some(id), Some(owner), Some(common)) = (
            &materialized.provenance,
            materialized.worktree_id,
            materialized.registration.as_deref(),
            mount.common_folder_anchor.as_ref(),
        ) else {
            return Vec::new();
        };
        let retired: Result<(), Box<dyn Error + Send + Sync>> = async {
            let row = self.worktrees.require_worktree(&id).await?;
            if row.repo_mount_id != mount.id
                || row.place != mount.place
                || Path::new(row.fs_root.as_str()) != materialized.checkout_root
                || row.registration.as_ref() != Some(owner)
                || read_registration(
                    &self.git,
                    row.place.as_ref(),
                    &materialized.checkout_root,
                    RegistrationRead::Check,
                )
                .await?
                .as_ref()
                    != Some(owner)
            {
                return Err(Box::<dyn Error + Send + Sync>::from(
                    super::rebuild::unverified(),
                ));
            }
            let context = branch_context_id.map(|id| id.text());
            let mut statements = vec![WriteStatement {
                sql: Cow::Borrowed(UNADOPTED_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    text_binding("@workspace", workspace.id.text().as_str()),
                    text_binding("@mount", mount.id.text().as_str()),
                    text_binding("@common", &common.to_string_lossy()),
                    text_binding("@tree", id.text().as_str()),
                    text_binding("@root", row.fs_root.as_str()),
                    nullable_text_binding("@context", context.as_ref().map(UuidText::as_str)),
                ]),
                expected_row_count: Some(1),
            }];
            if let Some(context) = context {
                statements.push(WriteStatement {
                    sql: Cow::Borrowed(
                        "DELETE FROM branch_contexts WHERE id = @id
                        AND workspace_id = @workspace AND worktree_id = @tree",
                    ),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@id", context.as_str()),
                        text_binding("@workspace", workspace.id.text().as_str()),
                        text_binding("@tree", id.text().as_str()),
                    ]),
                    expected_row_count: Some(1),
                });
            }
            self.worktrees.retire_unadopted(&row, statements).await?;
            Ok(())
        }
        .await;
        let failures = retired.err().into_iter().collect();
        // The retired tree's card goes once its retirement is written.
        self.setup.forget_retired().await;
        failures
    }
}

// A failure after a carry: the tree that took the work is undone, so the kept stash is the only
// copy and the failure names it.
fn naming_carried_stash(
    materialized: &MaterializedRoot,
    failure: ExecutionRootError,
) -> ExecutionRootError {
    match &materialized.carried_stash {
        Some(carried_stash) => {
            kept_stash_failure(KeptStash::Commit(&carried_stash.commit), failure).into()
        }
        None => failure,
    }
}

// `failure` with the failures of cleaning up after it beside it, or alone when every cleanup held.
fn with_cleanup_failures(
    failure: ExecutionRootError,
    cleanup_failures: Vec<Box<dyn Error + Send + Sync>>,
) -> ExecutionRootError {
    if cleanup_failures.is_empty() {
        return failure;
    }
    ExecutionRootError::Undone(Box::new(CleanupFailures::new(
        failure,
        cleanup_failures,
        PREPARATION_OPERATION,
    )))
}
