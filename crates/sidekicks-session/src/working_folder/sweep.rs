//! The sweep out of a removed tree: every session standing in it, on any mount of its repository,
//! moved to its own mount's checkout and every pending move into it cleared, one
//! `session.sweptToCheckout` per session either touched, naming the mount the session works on.
//! A session whose own workspace has a run still bound in the tree, by the one test the tree's
//! removal refuses on, is passed over until that run's end, which sweeps it.
//!
//! - Who stands in the tree is the occupancy's own read, and each session is read again under its
//!   workspace's hold, so a session that moved out since is left where it chose.
//! - A move that completes sweeps its session again, so a session that moved into a tree removed
//!   meanwhile is swept at once.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::Path;
use std::sync::LazyLock;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use notify::Watcher;
use rusqlite::{OptionalExtension, named_params};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId, WorkspaceState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::worktree::events::SessionSweptToCheckoutPayload;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_std::settle_all::settle_all;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::appender::{SessionEventEmitError, SessionEventLinkage};
use sidekicks_workspace::execution_root::WorkspacePreparationHold;
use sidekicks_workspace::git::worktree::occupancy::{
    StandingWorkspace, read_standing_in_repository, read_sweep_checkout, repository_mounts_of,
    workspace_tree_id,
};
use sidekicks_workspace::git::worktree::removal::{WorktreeSessionSweep, WorktreeSweep};
use sidekicks_workspace::git::worktree::rows::read_unreleased_runs;

use super::pending::{CLEAR_INDEX, PendingClear, PendingClearCause};
use super::{SessionSweepFailure, SessionWorkingFolderError, SessionWorkingFolders, canonical};
use sidekicks_contracts::place::Place;
use sidekicks_store::database::statement::place_value;
use sidekicks_store::database::stored_column::place_column;

// Every pending move, with the mount of the session's own workspace it moves, whose row goes only
// with its session or its managed mount's last holder.
const SELECT_EVERY_PENDING_SQL: &str = "SELECT session.id, workspace.repo_mount_id
   FROM sessions AS session
   JOIN workspaces AS workspace ON workspace.id = session.pending_working_folder_workspace_id
  WHERE session.pending_working_folder IS NOT NULL AND session.place IS @place
    AND session.pending_worktree_id = @tree";

// Follow the exact registered selection. An unrelated personal checkout or
// a put-back of the tree under a fresh id can reuse its path immediately.
static SELECT_REMOVED_TREE_OF_SESSION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT tree.id, tree.repo_mount_id, tree.fs_root
   FROM workspaces AS workspace
   JOIN worktrees AS tree
     ON tree.state = '{retired}'
    AND tree.id = {tree}
    AND tree.repo_mount_id IN ({repository})
  WHERE workspace.session_id = @session_id AND workspace.state <> '{archived}'
    AND workspace.workflow_run_id IS NULL
  ORDER BY tree.updated_at DESC, tree.id DESC
  LIMIT 1",
        retired = <&'static str>::from(WorktreeState::Retired),
        tree = workspace_tree_id("workspace"),
        repository = repository_mounts_of("workspace.repo_mount_id"),
        archived = <&'static str>::from(WorkspaceState::Archived),
    )
});

impl<W: Watcher + Send + Sync + 'static> SessionWorkingFolders<W> {
    /// Moves every session standing in the removed tree to its mount's own checkout and clears
    /// every pending move to it, as the module doc says. Each session is tried, each under its own
    /// workspace's hold, and the failures answered together. Under `held`, the caller's hold of
    /// one workspace, only that workspace moves, since taking another's while holding one could
    /// wait on a holder waiting on this one.
    pub(super) async fn sweep(
        &self,
        sweep: &WorktreeSweep,
        held: Option<&WorkspacePreparationHold<'_>>,
    ) -> Result<(), SessionWorkingFolderError> {
        let mount_id = sweep.repo_mount_id;
        let location = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionWorkingFolderError>(
                    reader
                        .prepare_cached("SELECT place FROM repo_mounts WHERE id = ?")?
                        .query_row([mount_id.text().as_str()], |row| place_column(row, 0))?,
                )
            })
            .await?;
        let place = location.as_ref();
        let git = self.execution_roots.git();
        let folder = canonical(git, place, Path::new(sweep.folder.as_str())).await?;
        let mut pending_sessions = self.pending_into(place, sweep.worktree_id).await?;
        let mut standing = Vec::new();
        for workspace in self.read_standing(sweep.repo_mount_id).await? {
            // A workflow run's own workspace stays on the root its run recorded.
            if workspace.is_run_owned
                || held.is_some_and(|hold| hold.workspace_id() != workspace.workspace_id)
            {
                continue;
            }
            if workspace.worktree_id == Some(sweep.worktree_id) {
                standing.push(workspace);
            }
        }
        let bound = self
            .read_bound_in_tree(sweep, place, &folder, &standing)
            .await?;

        let mut outcomes = Vec::new();
        for workspace in standing {
            if bound.contains(&workspace.workspace_id) {
                // Its pending move to the tree is cleared with its sweep, in one event.
                pending_sessions.remove(&workspace.session_id);
                continue;
            }
            let is_pending_cleared = pending_sessions.remove(&workspace.session_id).is_some();
            let session_id = workspace.session_id;
            let swept = self
                .sweep_session(
                    sweep,
                    SweptOn {
                        session_id,
                        repo_mount_id: workspace.repo_mount_id,
                    },
                    Some(SweptMove {
                        workspace_id: workspace.workspace_id,
                        held,
                    }),
                    is_pending_cleared,
                )
                .await;
            outcomes.push(swept.map_err(|failure| sweep_failure(session_id, failure)));
        }
        for (session_id, repo_mount_id) in pending_sessions {
            let swept = self
                .sweep_session(
                    sweep,
                    SweptOn {
                        session_id,
                        repo_mount_id,
                    },
                    None,
                    true,
                )
                .await;
            outcomes.push(swept.map_err(|failure| sweep_failure(session_id, failure)));
        }
        settle_all(outcomes, "sweeping the sessions out of a removed worktree")?;
        Ok(())
    }

    /// Sweeps `session_id` out of the removed tree its own live workspace stands in, if any, as the
    /// sweep of that tree does under `held`.
    pub(super) async fn sweep_session_from_removed_tree(
        &self,
        session_id: SessionId,
        held: Option<&WorkspacePreparationHold<'_>>,
    ) -> Result<(), SessionWorkingFolderError> {
        if let Some(sweep) = self.read_removed_tree_of(session_id).await? {
            self.sweep(&sweep, held).await?;
        }
        Ok(())
    }

    // The removed tree the session's own live workspace stands in, if any.
    async fn read_removed_tree_of(
        &self,
        session_id: SessionId,
    ) -> Result<Option<WorktreeSweep>, SessionWorkingFolderError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_REMOVED_TREE_OF_SESSION_SQL)?
                    .query_row(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| {
                            Ok(WorktreeSweep {
                                worktree_id: text_column(row, 0, |text| WorktreeId::new(&text))?,
                                repo_mount_id: text_column(row, 1, |text| RepoMountId::new(&text))?,
                                folder: text_column(row, 2, FilesystemPath::new)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    // Moves the session's workspace to the checkout `moved` names, when it still stands in the
    // exact tree under its hold, then records its sweep as `swept_on` names it,
    // clearing its pending move into the tree when `is_pending_cleared` and the move still waits
    // there; a move a request replaced since the sweep read it is left to that request, and so is a
    // session that moved out.
    async fn sweep_session(
        &self,
        sweep: &WorktreeSweep,
        swept_on: SweptOn,
        moved: Option<SweptMove<'_, '_>>,
        is_pending_cleared: bool,
    ) -> Result<(), SessionWorkingFolderError> {
        let is_moved = match moved {
            Some(moved) => {
                if let Some(held) = moved.held {
                    self.move_if_standing(held, swept_on.repo_mount_id, sweep.worktree_id)
                        .await?
                } else {
                    let hold = self
                        .execution_roots
                        .hold_preparation(moved.workspace_id)
                        .await;
                    self.move_if_standing(&hold, swept_on.repo_mount_id, sweep.worktree_id)
                        .await?
                }
            }
            None => false,
        };
        let mut clear = None;
        if is_pending_cleared {
            // A requested alias may be gone or point elsewhere now. The guarded
            // clear still names the exact original checkout and request.
            if let Some(Some(pending)) = self.read_pending(swept_on.session_id).await?
                && pending.tree == Some(sweep.worktree_id)
            {
                clear = Some(PendingClear::of(
                    swept_on.session_id,
                    &pending,
                    PendingClearCause::Unnamed,
                )?);
            }
        }
        if !is_moved && clear.is_none() {
            return Ok(());
        }
        let is_clearing = clear.is_some();
        match self.record_sweep(sweep, swept_on, clear).await {
            Err(error) if is_clearing && error.refused_statement_index() == Some(CLEAR_INDEX) => {
                if is_moved {
                    self.record_sweep(sweep, swept_on, None).await?;
                }
                Ok(())
            }
            recorded => Ok(recorded?),
        }
    }

    // Appends the session's `session.sweptToCheckout` naming the mount it works on, after `clear`
    // and the event saying no move waits in the same write when given.
    async fn record_sweep(
        &self,
        sweep: &WorktreeSweep,
        swept_on: SweptOn,
        clear: Option<PendingClear>,
    ) -> Result<(), SessionEventEmitError> {
        let payload = SessionSweptToCheckoutPayload {
            session_id: swept_on.session_id,
            repo_mount_id: swept_on.repo_mount_id,
            worktree_id: sweep.worktree_id,
            pending_move_cleared: clear.is_some().then(True::default),
        };
        let linkage = match clear {
            Some(clear) => SessionEventLinkage {
                transactional_prelude: vec![clear.statement],
                preceding_events: vec![clear.event],
                ..SessionEventLinkage::default()
            },
            None => SessionEventLinkage::default(),
        };
        self.worktree_events
            .emit_session_swept_to_checkout(payload, linkage)
            .await?;
        Ok(())
    }

    // Which of the `standing` workspaces have a run bound in the swept tree, whose folder resolves
    // to `folder`, tested as the tree's removal tests it; only their own runs are tested.
    async fn read_bound_in_tree(
        &self,
        sweep: &WorktreeSweep,
        place: Option<&Place>,
        folder: &Path,
        standing: &[StandingWorkspace],
    ) -> Result<BTreeSet<WorkspaceId>, SessionWorkingFolderError> {
        let standing_ids = standing
            .iter()
            .map(|workspace| workspace.workspace_id)
            .collect::<BTreeSet<_>>();
        let runs = self
            .reads
            .read(ReadLength::Short, |connection| {
                Ok::<_, SessionWorkingFolderError>(read_unreleased_runs(connection)?)
            })
            .await?;
        let mut bound = BTreeSet::new();
        for run in runs {
            if standing_ids.contains(&run.workspace_id)
                && run
                    .is_in_tree(self.execution_roots.git(), place, sweep.worktree_id, folder)
                    .await
                    .map_err(SessionWorkingFolderError::Folder)?
            {
                bound.insert(run.workspace_id);
            }
        }
        Ok(bound)
    }

    // A newer request to another registered tree at this path must survive the sweep.
    async fn pending_into(
        &self,
        place: Option<&Place>,
        tree: WorktreeId,
    ) -> Result<BTreeMap<SessionId, RepoMountId>, SessionWorkingFolderError> {
        let place = place_value(place);
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_EVERY_PENDING_SQL)?
                    .query_map(
                        named_params! {
                            "@place": place,
                            "@tree": tree.text().as_str(),
                        },
                        |row| {
                            Ok((
                                text_column(row, 0, |text| SessionId::new(&text))?,
                                text_column(row, 1, |text| RepoMountId::new(&text))?,
                            ))
                        },
                    )?
                    .collect::<rusqlite::Result<BTreeMap<_, _>>>()?)
            })
            .await
    }

    // The live workspaces standing in a folder on any mount of the repository `repo_mount_id`
    // holds.
    async fn read_standing(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<Vec<StandingWorkspace>, SessionWorkingFolderError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(read_standing_in_repository(connection, repo_mount_id)?)
            })
            .await
    }

    // Recheck the original id and mount after acquiring the workspace.
    async fn move_if_standing(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        mount: RepoMountId,
        tree: WorktreeId,
    ) -> Result<bool, SessionWorkingFolderError> {
        let workspace_id = hold.workspace_id();
        let checkout = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, SessionWorkingFolderError>(read_sweep_checkout(
                    connection,
                    workspace_id,
                    mount,
                    tree,
                )?)
            })
            .await?;
        let Some(checkout) = checkout else {
            return Ok(false);
        };
        self.execution_roots
            .move_to_folder_held(hold, &checkout)
            .await?;
        Ok(true)
    }
}

/// The session a sweep records and the mount it works on.
#[derive(Clone, Copy)]
struct SweptOn {
    session_id: SessionId,
    repo_mount_id: RepoMountId,
}

/// A sweep's move of one workspace to its mount's checkout, under `held` when the caller holds the
/// workspace's hold, else under the sweep's own.
struct SweptMove<'a, 'lock> {
    workspace_id: WorkspaceId,
    held: Option<&'a WorkspacePreparationHold<'lock>>,
}

impl<W: Watcher + Send + Sync + 'static> WorktreeSessionSweep for SessionWorkingFolders<W> {
    /// Sweeps every session standing in the removed tree, and every pending move into it.
    fn sweep_to_repo_root<'a>(
        &'a self,
        sweep: &'a WorktreeSweep,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.sweep(sweep, None).await?;
            Ok(())
        }
        .boxed()
    }
}

fn sweep_failure(session_id: SessionId, failure: SessionWorkingFolderError) -> SessionSweepFailure {
    SessionSweepFailure {
        session_id,
        failure: Box::new(failure),
    }
}
