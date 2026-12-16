//! The rebuild of a workspace's deleted tree at its run's setup. A `provisionedWorktree` workspace
//! whose root the write gate could not reach gets its tree back when the folder is gone, its mount
//! reads healthy and the daemon's standing tree at that root keeps its branch: the tree is made
//! again at the same folder on that branch inside the preparation bracket, the newest capture of a
//! run that worked there is put back as uncommitted work, and the session hears one
//! `worktreeRebuilt` notice. Any other unreached root is parked and refused as the write gate does.
//!
//! - A failure inside the bracket parks the workspace `rootLost` with git's words. A rebuild that
//!   failed leaves no tree of its own; a tree made whole stays at its folder on its branch when a
//!   later step fails, since it is the tree's own folder holding the session's committed work.
//! - Putting back the uncommitted work never fails the rebuild: the committed work is back and the
//!   run can start, so a failure there is logged.
//! - The rebuilt tree's folder is watched again at once, so a later move of it is followed; a
//!   failure there is logged, since the folder's slow tick watches it again at its next read.
//! - The work is put back before git's id for the rebuilt tree is stamped on its row, and the stamp
//!   marks the rebuild finished: a stamp that fails fails the bracket, and the next send finishes
//!   the rebuild as for one a stop cut short.
//! - A `rootLost` workspace whose tree stands at its folder again, put back by hand or made whole
//!   by a rebuild whose later step failed, is bound to it as it stands when git lists the tree's
//!   branch checked out at exactly that folder: nothing is written into it and no notice is posted.
//!   Any other standing folder is refused and never written into.
//! - A tree bound so that a first creation a stop cut short had carried uncommitted work onto
//!   holds that work, so the carry's stash, kept until the tree was adopted, is dropped once it
//!   is; a tree made again holds none of it, so its stash is kept.
//! - A tree bound so whose git record still has the rebuild's own spelling, which its row was never
//!   stamped with, is a rebuild a stop cut short after its checkout: it is finished, its notice
//!   posted and its id stamped, and its work put back but for every path `git status` lists there,
//!   ignored files included, which stays as it stands: the person may have changed the tree since
//!   its checkout, and a put-back the stop cut part-way wrote some of its own.
//! - A tree a rebuild cut short after moving it into the folder, on a branch of the rebuild's own
//!   spelling that no ref holds, is removed and the tree made again, as for a folder that is gone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::named_params;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, WorkspaceState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::data_folder::{read_workflow_run_folders, session_storage_folder};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::bind::{MaterializedRoot, RootMaterialization, RootProvenance};
use super::bracket::BracketGate;
use super::{ExecutionRootError, ExecutionRootService, WorkspacePreparationHold};
use crate::folder::absence::is_folder_gone;
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::retention::RunContextKey;
use crate::git::turn_snapshot::uncommitted_work::{
    TreeRun, TreeRunCaptures, put_back_uncommitted_work,
};
use crate::git::worktree::carry::find_carried_stash;
use crate::git::worktree::creation::rebuild::{
    find_listed_tree, is_rebuild_leftover, rebuild_tree,
};
use crate::git::worktree::leftover_name::{LeftoverKind, is_leftover_name};
use crate::git::worktree::reads::ListedWorktree;
use crate::git::worktree::rows::{newest_branch_context_join, stamp_git_worktree_id_statement};
use crate::git::worktree::tree_records::read_tree_git_id;
use crate::git::worktree::uncommitted::{IgnoredFiles, read_uncommitted_paths};
use crate::run_setup_gates::execution_root::run_workspace::TreeBranch;
use crate::service::list::UnreachedRoot;
use crate::service::{AttachedMount, WorkspaceRow, WorkspaceServiceError};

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
  WHERE context.worktree_id = @worktree_id
  ORDER BY context.created_at DESC, context.run_id DESC";

/// A deleted tree to make again, or one standing at its folder again to finish or bind as it
/// stands: the daemon's tree, its folder, and the branches its context keeps.
pub(super) struct RebuiltWorktree {
    /// The tree.
    pub(super) worktree_id: WorktreeId,
    /// Its folder, the workspace's recorded root.
    pub(super) fs_root: PathBuf,
    /// The branch it is made on, which its context keeps as its head.
    pub(super) head_branch: String,
    /// The base its context keeps.
    pub(super) base_branch: String,
    /// What is done with the tree at its folder.
    pub(super) step: RebuildStep,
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
        let is_leftover = listed.as_ref().is_some_and(is_rebuild_leftover);
        let is_listed_here = !is_gone
            && !is_leftover
            && workspace.state == WorkspaceState::RootLost
            // git judges the record valid only while the folder's `.git` leads back to it.
            && listed.as_ref().is_some_and(|listed| {
                !listed.is_prunable && listed.branch_name.as_deref() == Some(tree.branch.as_str())
            })
            // A git too old to print `prunable` judges nothing, so the folder's own `.git` must
            // stand too.
            && !is_folder_gone(&self.git,workspace.place.as_ref(),&crate::wsl::join(workspace.place.as_ref(),&fs_root,GIT_ENTRY_NAME))
                .await
                .map_err(ExecutionRootError::Folder)?;
        let step = if is_gone || is_leftover {
            RebuildStep::Rebuild
        } else if is_listed_here {
            self.read_standing_step(&workspace, &fs_root, &tree, listed)
                .await?
        } else {
            return Err(self
                .workspaces
                .refuse_unreached(unreached, None)
                .await
                .into());
        };
        let is_rebuilt = !matches!(step, RebuildStep::Bind);
        let base_branch = self.read_tree_base(tree.worktree_id).await?;
        let rebuilt_root = fs_root.clone();
        let rebuilt = RebuiltWorktree {
            worktree_id: tree.worktree_id,
            step,
            fs_root,
            head_branch: tree.branch.as_str().to_owned(),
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
        // A tree bound as it stands was not rebuilt at this send.
        if is_rebuilt {
            self.workspaces
                .post_worktree_rebuilt(workspace.session_id, tree.branch)
                .await?;
        } else {
            self.drop_adopted_carry_stash(&workspace, &mount, tree.worktree_id)
                .await;
        }
        Ok(())
    }

    // Drops the stash a carry onto `worktree_id`'s tree left in `mount`'s repository, now the
    // tree holding its work is adopted; a stash that cannot be found or dropped only repeats that
    // work, so the failure is logged.
    async fn drop_adopted_carry_stash(
        &self,
        workspace: &WorkspaceRow,
        mount: &AttachedMount,
        worktree_id: WorktreeId,
    ) {
        let place = workspace.place.as_ref();
        match find_carried_stash(&self.git, place, &mount.canonical_root, &worktree_id).await {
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
    /// into it. Either way git's id for the tree is then stamped on its row, marking the rebuild
    /// finished. Fails as the rebuild, the put-back, the id's read or its write fails; a failed
    /// put-back leaves the tree unstamped, so the next send finishes it again.
    pub(super) async fn materialize_rebuilt_tree(
        &self,
        workspace: &WorkspaceRow,
        mount: &AttachedMount,
        rebuilt: RebuiltWorktree,
    ) -> Result<MaterializedRoot, ExecutionRootError> {
        let head = match &rebuilt.step {
            RebuildStep::Rebuild => Some(
                rebuild_tree(
                    &self.git,
                    workspace.place.as_ref(),
                    &mount.canonical_root,
                    &rebuilt.fs_root,
                    &rebuilt.head_branch,
                )
                .await
                .map_err(ExecutionRootError::Rebuild)?,
            ),
            RebuildStep::Finish { head } => Some(head.clone()),
            RebuildStep::Bind => None,
        };
        if let Some(head) = head {
            self.put_back_tree_work(workspace, &rebuilt, &head)
                .await
                .map_err(ExecutionRootError::WorkPutBack)?;
        }
        self.stamp_tree_git_id(workspace, &rebuilt).await?;
        Ok(MaterializedRoot {
            execution_mode: ExecutionMode::ProvisionedWorktree,
            execution_root: rebuilt.fs_root.clone(),
            checkout_root: rebuilt.fs_root,
            head_branch: Some(rebuilt.head_branch),
            base_branch: Some(rebuilt.base_branch),
            worktree_id: Some(rebuilt.worktree_id),
            provenance: RootProvenance::Bound,
            bound_root: None,
            carried_stash: None,
        })
    }

    // Stamps git's id for the tree standing at `rebuilt`'s folder on its row: a rebuild gives the
    // tree a record of its own, and a tree put back by hand may stand under another.
    async fn stamp_tree_git_id(
        &self,
        workspace: &WorkspaceRow,
        rebuilt: &RebuiltWorktree,
    ) -> Result<(), ExecutionRootError> {
        let git_worktree_id =
            read_tree_git_id(&self.git, workspace.place.as_ref(), &rebuilt.fs_root)
                .await
                .map_err(ExecutionRootError::TreeRecord)?;
        self.writer
            .write(vec![stamp_git_worktree_id_statement(
                &rebuilt.worktree_id,
                git_worktree_id.as_deref(),
            )])
            .await
            .map_err(ExecutionRootError::Stamp)?;
        Ok(())
    }

    // What is done with the tree git lists on its branch at `folder`, `listed`: a rebuild a stop
    // cut short after its checkout is finished, since its record still has the rebuild's own
    // spelling and its row was never stamped with it; any other is bound as it stands.
    async fn read_standing_step(
        &self,
        workspace: &WorkspaceRow,
        folder: &Path,
        tree: &TreeBranch,
        listed: Option<ListedWorktree>,
    ) -> Result<RebuildStep, ExecutionRootError> {
        let git_worktree_id = read_tree_git_id(&self.git, workspace.place.as_ref(), folder)
            .await
            .map_err(ExecutionRootError::TreeRecord)?;
        let is_unfinished = git_worktree_id
            .as_deref()
            .is_some_and(|id| is_leftover_name(OsStr::new(id), None, LeftoverKind::Rebuilding))
            && git_worktree_id != tree.git_worktree_id;
        Ok(match listed.and_then(|listed| listed.head_commit) {
            Some(head) if is_unfinished => RebuildStep::Finish { head },
            Some(_) | None => RebuildStep::Bind,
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

    // The newest capture of a run that worked in `rebuilt`'s tree, standing on `head`, written into
    // the tree; nothing where no capture fits. A finish leaves as it stands every path the tree's
    // status lists, which the tree made this send has none of.
    async fn put_back_tree_work(
        &self,
        workspace: &WorkspaceRow,
        rebuilt: &RebuiltWorktree,
        head: &str,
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
        let kept: BTreeSet<PathBuf> = match rebuilt.step {
            RebuildStep::Finish { .. } => read_uncommitted_paths(
                &self.git,
                workspace.place.as_ref(),
                &rebuilt.fs_root,
                IgnoredFiles::Listed,
            )
            .await?
            .into_iter()
            .collect(),
            RebuildStep::Rebuild | RebuildStep::Bind => BTreeSet::new(),
        };
        put_back_uncommitted_work(
            &self.git,
            workspace.place.as_ref(),
            self.snapshots.packing(),
            &rebuilt.fs_root,
            head,
            &captures,
            &kept,
        )
        .await?;
        Ok(())
    }
}
