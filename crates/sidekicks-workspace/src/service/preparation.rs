//! The preparation bracket's rows: a workspace enters `preparing`, then reaches `ready` with the
//! root its preparation made or `rootLost` with why it failed; the `rootLost` move a read or the
//! write gate makes when a root is gone; and the notice of a deleted tree a run's setup rebuilt.
//! Each move of a run-owned workspace writes its row alone, with none of the events each move's
//! doc names.

use std::borrow::Cow;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountState, WorkspaceDestination, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::checkout::{BOUND_OWNER_GUARD, CheckoutOwner, owner_bindings};
use super::{
    AttachedMount, WorkspaceRow, WorkspaceService, WorkspaceServiceError, prelude, root_mismatch,
    row_write_failure,
};
use crate::errors::{WorkspaceServiceInvariantError, WorkspaceServiceInvariantKind};
use crate::event_emitter::EmitWorkspaceEventInput;
use crate::git::worktree::carry::{CarriedStash, ReceiptAction, drop_carried_stash};
use crate::git::worktree::rows::{outside_reserved_trees, standing_worktree_state_predicate};
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};
use crate::last_error::normalize_workspace_last_error;
use crate::row_guards::{
    BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH, CHECKOUT_TREE_METADATA_PATH,
    COMMON_DIR_METADATA_PATH, LAST_ERROR_METADATA_PATH, PENDING_CARRY_METADATA_PATH,
    PREPARING_WORKTREE_METADATA_PATH, assert_absolute_execution_root, assert_mode_offered,
    expect_single_row_changed,
};
use crate::trust_envelope::same_location;

// An idle selection must replace the prior checkout even when preparation
// is interrupted before the branch context is written. A bind or rebuild
// with no new selection keeps its previously admitted checkout.
static BEGIN_ROOT_PREPARATION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
      SET execution_mode = @execution_mode, fs_root = NULL, state = '{preparing}',
          metadata = CASE
            WHEN @checkout_root IS NULL AND @execution_mode = '{provisioned}'
              AND json_extract(metadata, '{PENDING_CARRY_METADATA_PATH}.tree')
                  = json_extract(metadata, '{PREPARING_WORKTREE_METADATA_PATH}')
              THEN json_remove(metadata, '{LAST_ERROR_METADATA_PATH}')
            WHEN @checkout_root IS NULL
              THEN json_remove(metadata, '{LAST_ERROR_METADATA_PATH}',
                               '{PENDING_CARRY_METADATA_PATH}',
                               '{PREPARING_WORKTREE_METADATA_PATH}')
            WHEN @execution_mode = '{provisioned}'
              THEN json_set(json_remove(metadata, '{LAST_ERROR_METADATA_PATH}',
                                        '{PENDING_CARRY_METADATA_PATH}'),
                            '{CHECKOUT_ROOT_METADATA_PATH}', @checkout_root,
                            '{CHECKOUT_TREE_METADATA_PATH}', @bound_tree,
                            '{PREPARING_WORKTREE_METADATA_PATH}', @bound_tree)
            ELSE json_patch(json_set(json_remove(metadata, '{LAST_ERROR_METADATA_PATH}',
                                                 '{PENDING_CARRY_METADATA_PATH}',
                                                 '{PREPARING_WORKTREE_METADATA_PATH}'),
                                     '{BOUND_ROOT_METADATA_PATH}', @checkout_root,
                                     '{CHECKOUT_ROOT_METADATA_PATH}', @checkout_root),
                            json_object('{owner}', @bound_tree))
          END,
          updated_at = @now
    WHERE id = @workspace_id AND repo_mount_id = @repo_mount_id AND state = @state
      AND fs_root IS @previous AND metadata = @before AND execution_mode = @mode
      AND EXISTS (SELECT 1 FROM repo_mounts WHERE id = @repo_mount_id AND state = '{attached}')
      AND (@checkout_root IS NULL OR ({available} AND {verified}))",
        attached = <&'static str>::from(RepoMountState::Attached),
        preparing = <&'static str>::from(WorkspaceState::Preparing),
        provisioned = <&'static str>::from(ExecutionMode::ProvisionedWorktree),
        owner = CHECKOUT_TREE_METADATA_PATH.split_at(2).1,
        available = outside_reserved_trees("@checkout_root"),
        verified = BOUND_OWNER_GUARD.as_str(),
    )
});

// A bind's first preparation completes without a begin, so the mode the preparation made is
// written here too, `lastError` and the tree being made cleared, the checkout rewritten, and the
// bound folder only when a move changed it.
static COMPLETE_ROOT_PREPARATION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
      SET fs_root = @fs_root,
          execution_mode = coalesce(@execution_mode, execution_mode),
          state = '{ready}',
          metadata = json_patch(json_patch(CASE
            WHEN @bound_root IS NULL
              THEN json_set(json_remove(metadata, '{LAST_ERROR_METADATA_PATH}',
                                        '{PREPARING_WORKTREE_METADATA_PATH}'),
                            '{CHECKOUT_ROOT_METADATA_PATH}', @checkout_root)
            ELSE json_set(json_remove(metadata, '{LAST_ERROR_METADATA_PATH}',
                                      '{PREPARING_WORKTREE_METADATA_PATH}'),
                          '{CHECKOUT_ROOT_METADATA_PATH}', @checkout_root,
                          '{BOUND_ROOT_METADATA_PATH}', @bound_root)
          END, json_object('{owner}', coalesce(@bound_tree, @worktree_id))),
              CASE WHEN @keep_carry THEN '{{}}' ELSE json_object('{carry}', NULL) END),
          updated_at = @now
    WHERE id = @workspace_id AND state = '{preparing}'
      AND repo_mount_id = @repo_mount_id AND execution_mode = @mode
      AND EXISTS (SELECT 1 FROM repo_mounts AS mount
                   WHERE mount.id = @repo_mount_id AND mount.state = '{attached}'
                     AND mount.place IS @place AND mount.canonical_root = @mount_root
                     AND json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}') IS @common)
      AND {admitted} AND {verified}
      AND metadata = @before AND fs_root IS @previous
      AND (coalesce(@execution_mode, execution_mode) = '{provisioned}'
           OR @bound_root IS NOT NULL
           OR json_extract(metadata, '{CHECKOUT_ROOT_METADATA_PATH}') = @checkout_root)
      AND (coalesce(@execution_mode, execution_mode) <> '{provisioned}' OR EXISTS (
           SELECT 1 FROM worktrees AS tree
            WHERE tree.repo_mount_id = @repo_mount_id AND tree.fs_root = @checkout_root
              AND tree.git_registration = @registration AND {standing}
              AND tree.id = @worktree_id
              AND EXISTS (SELECT 1 FROM branch_contexts AS context
                           WHERE context.workspace_id = @workspace_id
                             AND context.worktree_id = tree.id)))",
        attached = <&'static str>::from(RepoMountState::Attached),
        provisioned = <&'static str>::from(ExecutionMode::ProvisionedWorktree),
        admitted = outside_reserved_trees("@fs_root"),
        carry = PENDING_CARRY_METADATA_PATH.split_at(2).1,
        verified = BOUND_OWNER_GUARD.as_str(),
        owner = CHECKOUT_TREE_METADATA_PATH.split_at(2).1,
        standing = standing_worktree_state_predicate("tree"),
        ready = <&'static str>::from(WorkspaceState::Ready),
        preparing = <&'static str>::from(WorkspaceState::Preparing),
    )
});

// The tree a `preparing` workspace's preparation is about to make.
static RECORD_PREPARING_WORKTREE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
      SET metadata = json_set(json_remove(metadata, '{CHECKOUT_TREE_METADATA_PATH}',
                                          '{PENDING_CARRY_METADATA_PATH}'),
                              '{PREPARING_WORKTREE_METADATA_PATH}', @worktree_id),
          updated_at = @now
    WHERE id = @workspace_id AND state = '{preparing}'",
        preparing = <&'static str>::from(WorkspaceState::Preparing),
    )
});

// `json_set` and `json_remove`, never a whole rewrite: `metadata` holds keys other writers own.
static FAIL_ROOT_PREPARATION_WITH_DETAIL_SQL: LazyLock<String> =
    LazyLock::new(|| move_to_root_lost(&[WorkspaceState::Preparing], true));

static FAIL_ROOT_PREPARATION_WITHOUT_DETAIL_SQL: LazyLock<String> =
    LazyLock::new(|| move_to_root_lost(&[WorkspaceState::Preparing], false));

// A workspace already `rootLost` makes no move, and an archived one is history.
static MARK_ROOT_LOST_WITH_DETAIL_SQL: LazyLock<String> =
    LazyLock::new(|| move_to_root_lost(&[WorkspaceState::Preparing, WorkspaceState::Ready], true));

static MARK_ROOT_LOST_WITHOUT_DETAIL_SQL: LazyLock<String> =
    LazyLock::new(|| move_to_root_lost(&[WorkspaceState::Preparing, WorkspaceState::Ready], false));

/// What a finished preparation made: the root runs work in and the checkout it sits in, with the
/// mode it was made in and, after a move, the folder now bound.
#[derive(Clone, Debug)]
pub(crate) struct CompletedRootPreparation<'a> {
    /// An explicit session move committed with this preparation.
    pub(crate) moved_to: Option<WorkspaceDestination>,
    /// The mount that admitted or provisioned this checkout.
    pub(crate) mount: &'a AttachedMount,
    /// When this call applied a stash, match the adoption against the in-memory result too.
    pub(crate) applied: Option<&'a CarriedStash>,
    /// Commits the renewed registration and its notice with this adoption.
    pub(crate) rebuild: Option<(&'a WriteStatement, &'a GitRefName)>,
    /// The registration admitted for creation, binding or transfer.
    pub(crate) tree: Option<(WorktreeId, &'a TreeRegistration)>,
    /// The execution root, which becomes the approvals' scope.
    pub(crate) execution_root: PathBuf,
    /// The top level of the working tree the root sits in, which every turn snapshot captures.
    pub(crate) checkout_root: PathBuf,
    /// The mode the root was made in; `None` keeps the stored one.
    pub(crate) execution_mode: Option<ExecutionMode>,
    /// The folder a `boundRoot` workspace binds now, when a move changed it.
    pub(crate) bound_root: Option<PathBuf>,
}

impl WorkspaceService {
    /// Enter preparation at a new mode or select a checkout in an open
    /// preparation. Only a state transition emits `workspace.preparing`.
    /// Fails if the workspace, mount or selected tree changed since admission.
    pub(crate) async fn begin_root_preparation(
        &self,
        row: &WorkspaceRow,
        target_mode: ExecutionMode,
        selected: Option<(&Path, Option<&CheckoutOwner>)>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<(), WorkspaceServiceError> {
        let workspace_id = row.id;
        let mount = self.require_attached_mount(row.repo_mount_id).await?;
        assert_mode_offered(target_mode, &mount)?;
        let continuing = row.state == WorkspaceState::Preparing && selected.is_some();
        if !continuing {
            refuse_illegal_predecessor(
                row,
                &[WorkspaceState::Ready, WorkspaceState::RootLost],
                "begin preparing",
            )?;
        }
        let mut bindings = Vec::from(owner_bindings(selected.and_then(|(_, owner)| owner)));
        bindings.extend([
            text_binding("@workspace_id", workspace_id.text().as_str()),
            text_binding("@repo_mount_id", row.repo_mount_id.text().as_str()),
            text_binding("@state", <&'static str>::from(row.state)),
            text_binding("@mode", <&'static str>::from(row.execution_mode)),
            text_binding("@before", &row.metadata),
            nullable_text_binding(
                "@previous",
                row.fs_root.as_deref().map(Path::to_string_lossy).as_deref(),
            ),
            nullable_text_binding(
                "@checkout_root",
                selected.map(|(root, _)| root.to_string_lossy()).as_deref(),
            ),
            text_binding("@execution_mode", <&'static str>::from(target_mode)),
            text_binding("@now", WireInstant::now().as_str()),
        ]);
        let statement = WriteStatement {
            sql: Cow::Borrowed(BEGIN_ROOT_PREPARATION_SQL.as_str()),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
        let mut linkage = prelude(statement);
        linkage.cancel_before_queue = cancel_before_queue;
        let appended = self
            .write_transition(row.is_run_owned || continuing, linkage, async |linkage| {
                self.events
                    .emit_workspace_preparing(event_input(row), linkage)
                    .await
            })
            .await;
        expect_single_row_changed(appended, workspace_id, "begin preparing", "it")?;
        Ok(())
    }

    /// Records `worktree_id` as the tree the `preparing` workspace's preparation is about to make,
    /// before git makes it, so a stop that cuts the preparation short leaves the tree named for the
    /// next send to adopt. A row write with no event; fails as the write fails, or with an
    /// illegal-transition invariant when the workspace is not `preparing`.
    pub(crate) async fn record_preparing_tree(
        &self,
        workspace_id: WorkspaceId,
        worktree_id: WorktreeId,
    ) -> Result<(), WorkspaceServiceError> {
        let statement = WriteStatement {
            sql: Cow::Borrowed(RECORD_PREPARING_WORKTREE_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@workspace_id", workspace_id.text().as_str()),
                text_binding("@worktree_id", worktree_id.text().as_str()),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: Some(1),
        };
        let written = self
            .writer
            .write(vec![statement])
            .await
            .map(drop)
            .map_err(row_write_failure);
        expect_single_row_changed(
            written,
            workspace_id,
            "record the tree being made for",
            "it",
        )?;
        Ok(())
    }

    /// Finishes the preparation, `preparing` to `ready`, with `workspace.prepared`, keeping the
    /// root, checkout, mode and bound folder `completed` names and clearing any recorded failure.
    /// Release an applied carry only once this checkout is durably adopted.
    /// Fails with a non-absolute-root invariant for a path that names no complete location, and
    /// with an illegal-transition invariant from any state but `preparing`; refuses
    /// `workspace.notFound`, a changed worktree or a folder that can no longer be admitted.
    pub(crate) async fn complete_root_preparation(
        &self,
        workspace_id: WorkspaceId,
        completed: &CompletedRootPreparation<'_>,
    ) -> Result<(), WorkspaceServiceError> {
        let row = self.require_workspace_row(workspace_id).await?;
        assert_absolute_execution_root(
            &completed.execution_root,
            workspace_id,
            row.place.as_ref(),
        )?;
        assert_absolute_execution_root(&completed.checkout_root, workspace_id, row.place.as_ref())?;
        if let Some(bound_root) = &completed.bound_root {
            assert_absolute_execution_root(bound_root, workspace_id, row.place.as_ref())?;
        }
        refuse_illegal_predecessor(&row, &[WorkspaceState::Preparing], "finish preparing")?;
        // Hold through the write. A move or replacement while waiting must
        // not inherit a previously admitted checkout.
        let mount = completed.mount;
        let place = mount.place.as_ref();
        if row.repo_mount_id != mount.id || row.place != mount.place {
            return Err(root_mismatch().into());
        }
        let admitted_folder = self
            .occupancy
            .hold_folder_for_write(
                &self.resolver.git,
                row.place.as_ref(),
                &completed.checkout_root,
            )
            .await
            .map_err(WorkspaceServiceError::Folder)?;
        let admitted = self
            .admit_on_healthy_mount(mount, &completed.execution_root, Some(&row), false)
            .await?;
        if !same_location(place, &admitted.execution_root, &completed.execution_root)
            || !same_location(place, &admitted.checkout_root, &completed.checkout_root)
        {
            return Err(root_mismatch().into());
        }
        let mode = completed.execution_mode.unwrap_or(row.execution_mode);
        let registration = if mode == ExecutionMode::ProvisionedWorktree {
            let found = read_registration(
                &self.resolver.git,
                place,
                &completed.checkout_root,
                RegistrationRead::Check,
            )
            .await
            .map_err(|error| WorkspaceServiceError::Folder(std::io::Error::other(error)))?
            .ok_or_else(root_mismatch)?;
            let (_, owner) = completed.tree.ok_or_else(root_mismatch)?;
            if owner != &found {
                return Err(root_mismatch().into());
            }
            Some(owner.text())
        } else {
            None
        };
        // Explicitly moving into a personal checkout relinquishes any earlier
        // association. A retry of the same bound folder must keep its owner.
        let bound = match (mode, completed.bound_root.as_ref(), completed.tree) {
            (ExecutionMode::BoundRoot, Some(_), Some((id, registration))) => {
                let owner = self
                    .bound_checkout(mount.id, place, &completed.checkout_root, Some(id))
                    .await?
                    .ok_or_else(root_mismatch)?;
                if &owner.registration != registration {
                    return Err(root_mismatch().into());
                }
                Some(owner)
            }
            (ExecutionMode::BoundRoot, None, _) => {
                let expected = row.checkout_tree()?;
                let owner = self
                    .bound_checkout(mount.id, place, &completed.checkout_root, expected)
                    .await?;
                if owner.as_ref().map(|item| item.id) != expected {
                    return Err(root_mismatch().into());
                }
                owner
            }
            _ => None,
        };
        let carried = match completed.tree {
            Some((id, owner))
                if mode == ExecutionMode::ProvisionedWorktree
                    && completed.rebuild.is_none()
                    && completed.execution_mode.is_some() =>
            {
                CarriedStash::adopted(&row.metadata, mount.id, id, &completed.checkout_root, owner)
                    .filter(|receipt| completed.applied.is_none_or(|applied| applied == receipt))
            }
            _ => None,
        };
        let mut bindings = Vec::from(owner_bindings(bound.as_ref()));
        bindings.extend([
            (
                Cow::Borrowed("@keep_carry"),
                i64::from(carried.is_some()).into(),
            ),
            text_binding("@before", &row.metadata),
            nullable_text_binding(
                "@previous",
                row.fs_root.as_deref().map(Path::to_string_lossy).as_deref(),
            ),
            text_binding("@workspace_id", workspace_id.text().as_str()),
            text_binding("@fs_root", &completed.execution_root.to_string_lossy()),
            text_binding("@repo_mount_id", mount.id.text().as_str()),
            text_binding("@mount_root", &mount.canonical_root.to_string_lossy()),
            (Cow::Borrowed("@place"), place_value(place)),
            text_binding("@mode", <&'static str>::from(row.execution_mode)),
            nullable_text_binding(
                "@common",
                mount
                    .common_folder_anchor
                    .as_deref()
                    .map(Path::to_string_lossy)
                    .as_deref(),
            ),
            nullable_text_binding("@registration", registration.as_deref()),
            nullable_text_binding(
                "@worktree_id",
                completed
                    .tree
                    .map(|(id, _)| id.text())
                    .as_ref()
                    .map(UuidText::as_str),
            ),
            nullable_text_binding(
                "@execution_mode",
                completed.execution_mode.map(<&'static str>::from),
            ),
            text_binding("@checkout_root", &completed.checkout_root.to_string_lossy()),
            nullable_text_binding(
                "@bound_root",
                completed
                    .bound_root
                    .as_ref()
                    .map(|bound_root| bound_root.to_string_lossy())
                    .as_deref(),
            ),
            text_binding("@now", WireInstant::now().as_str()),
        ]);
        let statement = WriteStatement {
            sql: Cow::Borrowed(COMPLETE_ROOT_PREPARATION_SQL.as_str()),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
        let mut linkage = prelude(statement);
        let appended = if let Some((publish, branch)) = completed.rebuild {
            linkage.transactional_prelude.insert(0, publish.clone());
            self.events
                .emit_rebuilt_workspace(
                    event_input(&row),
                    row.is_run_owned,
                    branch.clone(),
                    linkage,
                )
                .await
        } else {
            self.write_transition(row.is_run_owned, linkage, async |linkage| {
                self.events
                    .emit_workspace_prepared(
                        event_input(&row),
                        completed.moved_to.as_ref(),
                        linkage,
                    )
                    .await
            })
            .await
        };
        expect_single_row_changed(appended, workspace_id, "finish preparing", "it")?;
        drop(admitted_folder);
        if let Some(carried) = carried {
            self.release_adopted_carry(workspace_id, place, &carried, None)
                .await;
        }
        Ok(())
    }

    /// The prepared workspace owns the edits. Keep the receipt across interruption,
    /// but consume it on a confirmed refusal as well as success. A veto is final.
    pub(crate) async fn release_adopted_carry(
        &self,
        workspace: WorkspaceId,
        place: Option<&Place>,
        carried: &CarriedStash,
        recovery: Option<&str>,
    ) {
        let record = async |action| {
            self.writer
                .write(vec![carried.release_statement(workspace, action)])
                .await
        };
        if let Some(before) = recovery
            && let Err(error) = record(ReceiptAction::Claim(Some(before))).await
        {
            tracing::warn!(error = &error as &(dyn Error + 'static), %workspace, commit = %carried.commit,
                "could not claim the applied stash for recovery, leaving the stash alone");
            return;
        }
        let action = match drop_carried_stash(&self.resolver.git, place, carried).await {
            Ok(()) => ReceiptAction::Finish,
            Err(error) => {
                tracing::warn!(error = &error as &(dyn Error + 'static), %workspace, commit = %carried.commit,
                    "the worktree has the edits, but stash cleanup was not confirmed. Inspect the full commit with git stash show --include-untracked before removing any copy");
                if recovery.is_some() {
                    return;
                }
                ReceiptAction::Claim(None)
            }
        };
        if let Err(error) = record(action).await {
            tracing::warn!(error = &error as &(dyn Error + 'static), %workspace,
                "could not settle the applied stash receipt after adoption");
        }
    }

    /// Abandons the preparation, `preparing` to `rootLost`, with `workspace.rootLost`, keeping
    /// `failure_detail` scrubbed and cut as `lastError` (none when nothing publishable is left) and
    /// `kept_root`, when named, as the root, as a gone root is parked; with none the root stays as
    /// the preparation left it. Refuses `workspace.notFound`; fails with an illegal-transition
    /// invariant from any state but `preparing`.
    pub(crate) async fn fail_root_preparation(
        &self,
        workspace_id: WorkspaceId,
        failure_detail: &str,
        kept_root: Option<&Path>,
    ) -> Result<(), WorkspaceServiceError> {
        let row = self.require_workspace_row(workspace_id).await?;
        refuse_illegal_predecessor(
            &row,
            &[WorkspaceState::Preparing],
            "record a preparation failure for",
        )?;
        let last_error = normalize_workspace_last_error(failure_detail);
        let statement = root_lost_statement(
            &row,
            last_error.as_ref().map(AsRef::as_ref),
            kept_root,
            &FAIL_ROOT_PREPARATION_WITH_DETAIL_SQL,
            &FAIL_ROOT_PREPARATION_WITHOUT_DETAIL_SQL,
        );
        let appended = self
            .write_transition(row.is_run_owned, prelude(statement), async |linkage| {
                self.events
                    .emit_workspace_root_lost(event_input(&row), linkage)
                    .await
            })
            .await;
        expect_single_row_changed(
            appended,
            workspace_id,
            "record a preparation failure for",
            "it",
        )?;
        Ok(())
    }
}

impl WorkspaceService {
    /// Moves a `preparing` or `ready` workspace to `rootLost` with `workspace.rootLost`, keeping
    /// `last_error` scrubbed and cut as why. Compare the row whose paths were
    /// actually probed, so a delayed refusal cannot park a different root.
    /// Answers false for an older probe, an archived row or an earlier refusal.
    pub(crate) async fn mark_root_lost(
        &self,
        row: &WorkspaceRow,
        last_error: &str,
    ) -> Result<bool, WorkspaceServiceError> {
        match row.state {
            WorkspaceState::Preparing | WorkspaceState::Ready => {}
            WorkspaceState::RootLost | WorkspaceState::Archived => return Ok(false),
        }
        #[cfg(test)]
        self.root_lost_pause.pass().await;
        let last_error = normalize_workspace_last_error(last_error);
        let statement = root_lost_statement(
            row,
            last_error.as_ref().map(AsRef::as_ref),
            None,
            &MARK_ROOT_LOST_WITH_DETAIL_SQL,
            &MARK_ROOT_LOST_WITHOUT_DETAIL_SQL,
        );
        match self
            .write_transition(row.is_run_owned, prelude(statement), async |linkage| {
                self.events
                    .emit_workspace_root_lost(event_input(row), linkage)
                    .await
            })
            .await
        {
            Ok(()) => Ok(true),
            // The guard refused: another reader moved the row since the read.
            Err(error) if error.refused_statement_index().is_some() => Ok(false),
            Err(error) => Err(WorkspaceServiceError::Append(error)),
        }
    }
}

// The move to `rootLost` from `predecessors`, recording `@last_error` when `with_detail`, else
// clearing any older one, and `@kept_root` as the root when one is bound.
fn move_to_root_lost(predecessors: &[WorkspaceState], with_detail: bool) -> String {
    let predecessors = predecessors
        .iter()
        .map(|&state| format!("'{}'", <&'static str>::from(state)))
        .collect::<Vec<_>>()
        .join(", ");
    let metadata = if with_detail {
        format!("json_set(metadata, '{LAST_ERROR_METADATA_PATH}', @last_error)")
    } else {
        format!("json_remove(metadata, '{LAST_ERROR_METADATA_PATH}')")
    };
    format!(
        "UPDATE workspaces
      SET state = '{}', fs_root = coalesce(@kept_root, fs_root),
          metadata = CASE WHEN @kept_root IS NULL THEN {metadata}
                          ELSE json_set({metadata},
                               '{CHECKOUT_ROOT_METADATA_PATH}', @kept_root,
                               '{CHECKOUT_TREE_METADATA_PATH}', coalesce(
                                    json_extract(metadata, '{PREPARING_WORKTREE_METADATA_PATH}'),
                                    json_extract(metadata, '{CHECKOUT_TREE_METADATA_PATH}')))
                     END,
          updated_at = @now
    WHERE id = @workspace_id AND state IN ({predecessors}) AND state = @before
      AND repo_mount_id = @mount AND execution_mode = @mode
      AND fs_root IS @root AND metadata = @metadata",
        <&'static str>::from(WorkspaceState::RootLost)
    )
}

// The move's statement, with the detail when one is left after scrubbing and the root it keeps.
fn root_lost_statement(
    row: &WorkspaceRow,
    last_error: Option<&str>,
    kept_root: Option<&Path>,
    with_detail_sql: &'static str,
    without_detail_sql: &'static str,
) -> WriteStatement {
    let mut bindings = vec![
        text_binding("@workspace_id", row.id.text().as_str()),
        text_binding("@mount", row.repo_mount_id.text().as_str()),
        text_binding("@mode", <&'static str>::from(row.execution_mode)),
        text_binding("@before", <&'static str>::from(row.state)),
        text_binding("@metadata", &row.metadata),
        nullable_text_binding(
            "@root",
            row.fs_root.as_deref().map(Path::to_string_lossy).as_deref(),
        ),
        text_binding("@now", WireInstant::now().as_str()),
        nullable_text_binding(
            "@kept_root",
            kept_root.map(Path::to_string_lossy).as_deref(),
        ),
    ];
    let sql = match last_error {
        Some(last_error) => {
            bindings.push(text_binding("@last_error", last_error));
            with_detail_sql
        }
        None => without_detail_sql,
    };
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

// Every bracket event names the workspace's session and no actor: the daemon moves it.
fn event_input(row: &WorkspaceRow) -> EmitWorkspaceEventInput {
    EmitWorkspaceEventInput {
        session_id: row.session_id,
        workspace_id: row.id,
        repo_mount_id: None,
        actor: None,
    }
}

// Fails with an illegal-transition invariant when the row is in none of `legal_predecessors`.
fn refuse_illegal_predecessor(
    row: &WorkspaceRow,
    legal_predecessors: &[WorkspaceState],
    attempted_action: &str,
) -> Result<(), WorkspaceServiceInvariantError> {
    if legal_predecessors.contains(&row.state) {
        return Ok(());
    }
    Err(WorkspaceServiceInvariantError {
        message: format!(
            "cannot {attempted_action} workspace \"{}\" in state \"{}\"",
            row.id,
            <&'static str>::from(row.state)
        ),
        kind: WorkspaceServiceInvariantKind::IllegalStateTransition,
        workspace_id: Some(row.id),
        source: None,
    })
}
