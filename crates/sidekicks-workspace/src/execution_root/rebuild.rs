//! The rebuild of a workspace's deleted tree at its run's setup. A `provisionedWorktree` workspace
//! whose root the write gate could not reach gets its tree back when the folder is gone, its mount
//! reads healthy and the daemon's standing tree at that root keeps its branch: the tree is made
//! again at the same folder on that branch inside the preparation bracket, the newest capture of a
//! run that worked there is put back as uncommitted work, and the session hears one
//! `worktreeRebuilt` notice. Any other unreached root is parked and refused as the write gate does.
//!
//! The hidden checkout is registered before the move. Only that pending tree
//! may be finished after a stop. A checkout restored by hand is bound as it
//! stands and cannot inherit the old tree's ownership or its carried stash.
//! Interrupted file restoration skips all paths Git reports as changed.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::named_params;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountId, RepoMountState, WorkspaceState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::{read_workflow_run_folders, session_storage_folder};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::text_column;

use super::bind::{MaterializedRoot, RootMaterialization, RootProvenance};
use super::bracket::BracketGate;
use super::{ExecutionRootError, ExecutionRootService, WorkspacePreparationHold};
use crate::folder::absence::is_folder_gone;
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::retention::RunContextKey;
use crate::git::turn_snapshot::uncommitted_work::{
    RestoreTarget, TreeRun, TreeRunCaptures, put_back_uncommitted_work,
};
use crate::git::worktree::carry::find_carried_stash;
use crate::git::worktree::creation::rebuild::{
    PendingRebuild, Rebuild, find_listed_tree, is_rebuild_leftover, rebuild_tree, require_pending,
};
use crate::git::worktree::rows::{
    UNRELEASED_RUN_IN_WORKTREE_SQL, newest_branch_context_join, standing_worktree_state_predicate,
};
use crate::git::worktree::tree_records::hold_records_in;
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};
use crate::run_setup_gates::execution_root::run_workspace::{
    RunBindingReadError, TreeBranch, read_tree_at,
};
use crate::service::list::UnreachedRoot;
use crate::service::{AttachedMount, WorkspaceRow, WorkspaceServiceError};

// Two sessions can have separate workspace holds for one interrupted
// checkout. Keep one replay responsible through the adoption transaction.
// The Git record hold must end sooner, before waiting on workspace occupancy.
static REBUILDS: LazyLock<KeyedLock<WorktreeId>> = LazyLock::new(KeyedLock::new);

// The base the tree's newest branch context recorded, else the tree's own, which the rebuilt
// tree's context keeps.
static SELECT_TREE_BASE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT COALESCE(newest.base_branch, tree.base_ref)
   FROM worktrees AS tree
   {newest}
  WHERE tree.id = @worktree_id",
        newest = newest_branch_context_join("tree"),
    )
});

// Every run that worked in the tree, newest first, with its session, the repository's git folder
// and the lineage of the mount of the workspace it was bound in, whatever the mount's state, which
// with the run's own folder for a workflow run name the capture folder its snapshots sit in.
const SELECT_TREE_RUNS_SQL: &str = "SELECT context.run_id, context.session_id,
       context.git_common_dir, mount.lineage_id
   FROM run_execution_contexts AS context
   JOIN workspaces AS workspace ON workspace.id = context.workspace_id
   JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
  WHERE coalesce(context.worktree_id, context.bound_worktree_id) = @worktree_id
  ORDER BY context.created_at DESC, context.run_id DESC";

/// A deleted tree to make again, or one standing at its folder again to finish or bind as it
/// stands: the daemon's tree, its folder, and the branches its context keeps.
pub(super) struct RebuiltWorktree {
    /// The tree.
    pub(super) worktree_id: WorktreeId,
    /// Its folder, the workspace's recorded root.
    pub(super) fs_root: PathBuf,
    /// The branch it is made on, which its context keeps as its head.
    pub(super) head_branch: GitRefName,
    /// The base its context keeps.
    pub(super) base_branch: String,
    /// What is done with the tree at its folder.
    pub(super) step: RebuildStep,
    owner: Option<Box<TreeRegistration>>,
    pending: Option<Box<PendingRebuild>>,
}

/// A restored checkout remains pending until the workspace and notice
/// commit. Another run must still see this registration as a rebuild.
pub(super) struct RebuildAdoption {
    /// The owner before the rebuild.
    pub(super) original: TreeRegistration,
    /// The restored tree while it is still reserved.
    pub(super) pending: PendingRebuild,
    /// Replaces the prior registration and releases the pending slot.
    pub(super) publish: WriteStatement,
    /// The branch named in the session notice.
    pub(super) branch: GitRefName,
}

/// The registration changed before this checkout could be used.
pub(super) fn unverified() -> ExecutionRootError {
    ExecutionRootError::Folder(std::io::Error::other("the worktree registration changed"))
}

static CHANGE_REBUILD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees SET git_registration = @next, pending_rebuild = @new_pending
          WHERE id = @worktree_id AND fs_root = @folder AND repo_mount_id = @mount AND {}
            AND git_registration = @original AND pending_rebuild IS @old_pending
            AND EXISTS (SELECT 1 FROM repo_mounts WHERE id = @mount
                         AND canonical_root = @repository AND place IS @place AND state = '{}'
                         AND json_extract(metadata, @common_path) = @common)
            AND NOT EXISTS (SELECT 1 FROM removed_worktrees
                            WHERE original_worktree_id = @worktree_id AND removed_at IS NULL)
            AND NOT EXISTS ({})",
        standing_worktree_state_predicate("worktrees"),
        <&'static str>::from(RepoMountState::Attached),
        UNRELEASED_RUN_IN_WORKTREE_SQL.as_str(),
    )
});

impl RebuiltWorktree {
    fn change(
        &self,
        mount: &AttachedMount,
        previous: Option<&PendingRebuild>,
        pending: Option<&PendingRebuild>,
        next: &TreeRegistration,
    ) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(&CHANGE_REBUILD_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@worktree_id", self.worktree_id.text().as_str()),
                text_binding("@mount", mount.id.text().as_str()),
                text_binding("@folder", &self.fs_root.to_string_lossy()),
                text_binding("@repository", &mount.canonical_root.to_string_lossy()),
                (Cow::Borrowed("@place"), place_value(mount.place.as_ref())),
                text_binding("@common_path", crate::row_guards::COMMON_DIR_METADATA_PATH),
                nullable_text_binding(
                    "@common",
                    mount
                        .common_folder_anchor
                        .as_deref()
                        .map(Path::to_string_lossy)
                        .as_deref(),
                ),
                nullable_text_binding(
                    "@old_pending",
                    previous.map(PendingRebuild::text).as_deref(),
                ),
                nullable_text_binding("@new_pending", pending.map(PendingRebuild::text).as_deref()),
                nullable_text_binding(
                    "@original",
                    self.owner.as_deref().map(TreeRegistration::text).as_deref(),
                ),
                text_binding("@next", &next.text()),
            ]),
            expected_row_count: Some(1),
        }
    }
}

/// What a rebuild does with the tree at its folder.
pub(super) enum RebuildStep {
    /// Makes the tree again, its folder gone or holding only what a rebuild cut short left there.
    Rebuild,
    /// Finishes a rebuild a stop cut short after its checkout: the tree stands on its branch at
    /// `head`, and its work at each path it has not changed since, its notice and its stamp are
    /// still owed.
    Finish {
        /// The commit the tree's HEAD names.
        head: String,
    },
    /// Binds the tree standing there again as it stands, writing nothing into it.
    Bind,
}

impl<W: Watcher + Send + 'static> ExecutionRootService<W> {
    /// The run setup gate's answer to the held workspace whose root it could not reach,
    /// `unreached`: the daemon's standing tree `tree` at that root made again on its branch when
    /// the folder is gone, or holds only the tree a rebuild cut short left there, and the mount
    /// reads healthy, or bound as it stands when the workspace is `rootLost` and git lists its
    /// branch checked out at that folder, a rebuild a stop cut short after its checkout finished
    /// there, else the workspace parked and refused `workspace.rootUnavailable` as the write gate
    /// does. Fails as git's reads and the bracket fail, the bracket parking the workspace
    /// `rootLost` with git's words, and as the notice's append fails.
    pub(crate) async fn rebuild_or_refuse_held(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        unreached: UnreachedRoot,
        tree: Option<TreeBranch>,
    ) -> Result<(), ExecutionRootError> {
        let workspace = self
            .workspaces
            .require_workspace_row(hold.workspace_id())
            .await?;
        let (Some(tree), Some(fs_root)) = (tree, workspace.fs_root.clone()) else {
            return Err(self
                .workspaces
                .refuse_unreached(unreached, None)
                .await
                .into());
        };
        let _rebuild = REBUILDS.acquire(tree.worktree_id).await;
        let prior = tree;
        let expected = prior.worktree_id;
        let mount_id = workspace.repo_mount_id;
        let folder = fs_root.clone();
        let tree = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_tree_at(connection, mount_id, &folder, Some(expected))
            })
            .await
            .map_err(|error| match error {
                RunBindingReadError::Read(error) => ExecutionRootError::Read(error),
                RunBindingReadError::Row(error) => ExecutionRootError::Row(error),
            })?
            .ok_or_else(unverified)?;
        let adopted = tree.pending.is_none() && tree.registration != prior.registration;
        // A mount out of reach or holding another repository is no place to make a tree.
        match self.workspaces.assert_mount_healthy(workspace.id).await {
            Ok(()) => {}
            Err(WorkspaceServiceError::Refused(_)) => {
                return Err(self
                    .workspaces
                    .refuse_unreached(unreached, None)
                    .await
                    .into());
            }
            Err(fault) => return Err(fault.into()),
        }
        let mount = self
            .workspaces
            .require_attached_mount(workspace.repo_mount_id)
            .await?;
        // Only a folder known gone, or holding the tree a rebuild cut short left there, is made
        // again, and only this tree, standing there again as git lists it, is bound as it stands;
        // any other folder that stands, or that cannot be read, is never written in, a failed read
        // recorded as the workspace's last error.
        let is_gone = match is_folder_gone(&self.git, workspace.place.as_ref(), &fs_root).await {
            Ok(is_gone) => is_gone,
            Err(cause) => {
                return Err(self
                    .workspaces
                    .refuse_unreached(unreached, Some(&cause))
                    .await
                    .into());
            }
        };
        let listed = if is_gone {
            None
        } else {
            find_listed_tree(
                &self.git,
                workspace.place.as_ref(),
                &mount.canonical_root,
                &fs_root,
            )
            .await
            .map_err(ExecutionRootError::TreeRecord)?
        };
        let current = if listed.is_some() {
            read_registration(
                &self.git,
                workspace.place.as_ref(),
                &fs_root,
                RegistrationRead::Check,
            )
            .await
            .map_err(ExecutionRootError::TreeRecord)?
        } else {
            None
        };
        let owned_pending = tree
            .pending
            .as_ref()
            .zip(current.as_ref())
            .is_some_and(|(step, current)| step.owner() == Some(current));
        let is_leftover = owned_pending && listed.as_ref().is_some_and(is_rebuild_leftover);
        let is_listed_here = !is_gone
            && !is_leftover
            && (workspace.state == WorkspaceState::RootLost
                || (adopted && current.is_some() && current == tree.registration))
            // git judges the record valid only while the folder's `.git` leads back to it.
            && listed.as_ref().is_some_and(|listed| {
                !listed.is_prunable && listed.branch_name.as_deref() == Some(tree.branch.as_str())
            })
            // A git too old to print `prunable` judges nothing, so the folder's own `.git` must
            // stand too.
            && !is_folder_gone(
                &self.git,
                workspace.place.as_ref(),
                &crate::wsl::join(workspace.place.as_ref(), &fs_root, GIT_ENTRY_NAME),
            )
                .await
                .map_err(ExecutionRootError::Folder)?;
        // A stop after the exclusive rename can leave Git's backlink at
        // the staging name. Only a registered pair can finish that move.
        let interrupted_move = tree.pending.is_some() && listed.is_none();
        let step = if is_gone || is_leftover || interrupted_move {
            RebuildStep::Rebuild
        } else if is_listed_here {
            match listed.and_then(|listed| listed.head_commit) {
                Some(head) if owned_pending => RebuildStep::Finish { head },
                _ => RebuildStep::Bind,
            }
        } else {
            return Err(self
                .workspaces
                .refuse_unreached(unreached, None)
                .await
                .into());
        };
        let is_rebuilt = !matches!(step, RebuildStep::Bind);
        if !is_rebuilt && tree.pending.is_some() {
            // A new occupant cannot consume the reserved checkout or change
            // the workspace's recovery mode and path.
            return Err(self
                .workspaces
                .refuse_unreached(unreached, None)
                .await
                .into());
        }
        if !is_rebuilt && (current.is_none() || current != tree.registration) {
            // A checkout restored by hand stays personal, with no old tree id.
            self.run_bracket(
                &workspace,
                &mount,
                BracketGate::Ungated,
                RootMaterialization::MovedBoundRoot(fs_root, None),
            )
            .await?;
            return Ok(());
        }
        let base_branch = self.read_tree_base(tree.worktree_id).await?;
        let rebuilt_root = fs_root.clone();
        let rebuilt = RebuiltWorktree {
            worktree_id: tree.worktree_id,
            owner: tree.registration.clone().map(Box::new),
            pending: tree.pending.map(Box::new),
            step,
            fs_root,
            head_branch: tree.branch.clone(),
            base_branch,
        };
        self.run_bracket(
            &workspace,
            &mount,
            BracketGate::Ungated,
            RootMaterialization::RebuiltWorktree(rebuilt),
        )
        .await?;
        if let Err(error) = self
            .folder_watch
            .rearm_folder(workspace.place.as_ref(), &rebuilt_root)
            .await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a rebuilt worktree's folder could not be watched again; its slow tick watches it \
                 again at its next read"
            );
        }
        if !is_rebuilt
            && let Some(owner) = tree.registration.as_ref()
            && Some(owner) == current.as_ref()
        {
            self.drop_adopted_carry_stash(&workspace, tree.worktree_id, &rebuilt_root, owner)
                .await;
        }
        Ok(())
    }

    // Drops the stash a carry onto `worktree_id`'s tree left in its repository, now the
    // tree holding its work is adopted; a stash that cannot be found or dropped only repeats that
    // work, so the failure is logged.
    async fn drop_adopted_carry_stash(
        &self,
        workspace: &WorkspaceRow,
        worktree_id: WorktreeId,
        target: &Path,
        owner: &TreeRegistration,
    ) {
        let place = workspace.place.as_ref();
        match find_carried_stash(&self.git, place, &worktree_id, target, owner).await {
            Ok(Some(carried)) => {
                self.creator
                    .drop_carried_stash(&carried, &worktree_id, place)
                    .await;
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                %worktree_id,
                "an adopted worktree's carried-work stash could not be looked for, so any stash \
                 left stays in the repository"
            ),
        }
    }

    /// Makes `rebuilt`'s tree again in `mount`'s repository and puts back its uncommitted work, or
    /// takes the tree a rebuild cut short after its checkout and puts back the work at every path
    /// the tree has not changed since; a tree standing there again is bound with nothing written
    /// into it. A successful rebuild replaces the registration only after work
    /// is restored. Failure retains the pending evidence for the next attempt.
    pub(super) async fn materialize_rebuilt_tree(
        &self,
        workspace: &WorkspaceRow,
        mount: &AttachedMount,
        rebuilt: RebuiltWorktree,
    ) -> Result<MaterializedRoot, ExecutionRootError> {
        let (registration, provenance) = if matches!(rebuilt.step, RebuildStep::Bind) {
            (rebuilt.owner.ok_or_else(unverified)?, RootProvenance::Bound)
        } else {
            let owner = rebuilt.owner.as_ref().ok_or_else(unverified)?;
            let common = mount.common_folder_anchor.as_ref().ok_or_else(unverified)?;
            // Workspace holds alone do not serialize two sessions sharing
            // the same pending checkout. Recheck the exact row after waiting.
            let _records = hold_records_in(&self.git, workspace.place.as_ref(), common)
                .await
                .map_err(ExecutionRootError::Folder)?;
            let pending = rebuilt.pending.as_deref();
            let checked = rebuilt.change(mount, pending, pending, owner);
            self.writer
                .write(vec![checked])
                .await
                .map_err(ExecutionRootError::Stamp)?;
            let input = Rebuild {
                place: workspace.place.as_ref(),
                repository: &mount.canonical_root,
                folder: &rebuilt.fs_root,
                branch: rebuilt.head_branch.as_str(),
                original: owner,
                pending: rebuilt.pending.as_deref(),
            };
            let (head, pending) = if let RebuildStep::Finish { head } = &rebuilt.step {
                let pending = rebuilt.pending.as_deref().ok_or_else(unverified)?;
                (head.clone(), pending.clone())
            } else {
                rebuild_tree(&self.git, input, async |old, made| {
                    let write = rebuilt.change(mount, old, Some(made), owner);
                    self.writer.write(vec![write]).await.map(drop)
                })
                .await
                .map_err(ExecutionRootError::Rebuild)?
            };
            let place = workspace.place.as_ref();
            let current = require_pending(&self.git, place, &rebuilt.fs_root, &pending)
                .await
                .map_err(ExecutionRootError::Rebuild)?;
            let target = RestoreTarget {
                registration: current.clone(),
                tree: rebuilt.fs_root.clone(),
                branch: rebuilt.head_branch.as_str().to_owned(),
                head,
            };
            self.put_back_tree_work(workspace, &rebuilt, &target)
                .await
                .map_err(ExecutionRootError::WorkPutBack)?;
            target
                .verify(&self.git, place)
                .await
                .map_err(|error| ExecutionRootError::WorkPutBack(Box::new(error)))?;
            let publish = rebuilt.change(mount, Some(&pending), None, &current);
            let adoption = RebuildAdoption {
                original: (**owner).clone(),
                pending,
                publish,
                branch: rebuilt.head_branch.clone(),
            };
            (
                Box::new(current),
                RootProvenance::Rebuilt(Box::new(adoption)),
            )
        };
        Ok(MaterializedRoot {
            registration: Some(registration),
            execution_mode: ExecutionMode::ProvisionedWorktree,
            execution_root: rebuilt.fs_root.clone(),
            checkout_root: rebuilt.fs_root,
            head_branch: Some(rebuilt.head_branch.as_str().to_owned()),
            base_branch: Some(rebuilt.base_branch),
            worktree_id: Some(rebuilt.worktree_id),
            provenance,
            bound_root: None,
            carried_stash: None,
        })
    }

    async fn read_tree_base(&self, worktree_id: WorktreeId) -> Result<String, ExecutionRootError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(&SELECT_TREE_BASE_SQL)?
                    .query_row(
                        named_params! { "@worktree_id": worktree_id.text().as_str() },
                        |row| row.get::<_, String>(0),
                    )
                    .map_err(ExecutionRootError::from)
            })
            .await
    }

    // The owning machine rechecks the checkout and reads edits after the capture lookup.
    async fn put_back_tree_work(
        &self,
        workspace: &WorkspaceRow,
        rebuilt: &RebuiltWorktree,
        target: &RestoreTarget,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let worktree_id = rebuilt.worktree_id;
        let runs = self
            .reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(SELECT_TREE_RUNS_SQL)?
                    .query_map(
                        named_params! { "@worktree_id": worktree_id.text().as_str() },
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                text_column(row, 3, |text| RepoMountId::new(&text))?,
                            ))
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(ExecutionRootError::from)
            })
            .await?;
        // A workflow run keeps its captures in its own folder, a session's run in its session's,
        // as the checkpoint sweep reads them.
        let data_folder = self.data_folder.clone();
        let workflow_run_folders: HashMap<String, PathBuf> =
            tokio::task::spawn_blocking(move || read_workflow_run_folders(&data_folder))
                .await??
                .into_iter()
                .map(|run| (run.run, run.folder))
                .collect();
        // One capture folder per owner, repository and mount lineage, so each is listed once; a
        // session of another project of the same repository keeps its captures under its own.
        let mut by_folder: BTreeMap<(PathBuf, String, RepoMountId), Vec<TreeRun>> = BTreeMap::new();
        for (recency, (run_id, session_id, common_folder, lineage_id)) in
            runs.into_iter().enumerate()
        {
            let owner_folder = match workflow_run_folders.get(&run_id) {
                Some(workflow_run_folder) => workflow_run_folder.clone(),
                None => session_storage_folder(&self.data_folder, &SessionId::new(&session_id)?),
            };
            by_folder
                .entry((owner_folder, common_folder, lineage_id))
                .or_default()
                .push(TreeRun {
                    key: run_id.parse::<RunContextKey>()?,
                    recency,
                });
        }
        let captures: Vec<TreeRunCaptures> = by_folder
            .into_iter()
            .map(
                |((owner_folder, common_folder, lineage_id), runs)| TreeRunCaptures {
                    owner_folder,
                    common_folder: PathBuf::from(common_folder),
                    lineage_id,
                    runs,
                },
            )
            .collect();
        put_back_uncommitted_work(
            &self.git,
            workspace.place.as_ref(),
            self.snapshots.packing(),
            target,
            &captures,
        )
        .await?;
        Ok(())
    }
}
