//! The reads of a run's workspace: the workspace a run binds in, with its mount's facts, and the
//! daemon's standing tree at a worktree workspace's recorded root with the branch it is on.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountId, RepoMountState, VcsType, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::session::directory::SessionRequestHead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};

use super::{ExecutionRootSetupGate, cause_of_root, failed};
use crate::git::worktree::creation::rebuild::PendingRebuild;
use crate::git::worktree::occupancy::{repository_mounts_of, workspace_tree_id};
use crate::git::worktree::rows::{
    made_worktree_state_predicate, newest_branch_context_join, standing_worktree_state_predicate,
};
use crate::git::worktree::tree_records::ownership::TreeRegistration;
use crate::row_guards::{
    BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH, CHECKOUT_TREE_METADATA_PATH,
    COMMON_DIR_METADATA_PATH, PENDING_CARRY_METADATA_PATH, PREPARING_WORKTREE_METADATA_PATH,
};
use crate::run_setup_gates::RunSetupGateError;
use crate::service::{WorkspaceService, root_mismatch};

// A failed setup leaves no running event. Keep the pin until a lead actually starts,
// including when a restart or a lost reply forces another preparation.
static PENDING_REQUEST_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT session_id, project_id, execution_mode, request_head FROM session_create_requests
          WHERE session_id = @session_id AND request_head IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM session_events AS started
                             JOIN runs ON runs.run_id = started.run_id
                            WHERE started.session_id = @session_id AND started.type = '{running}'
                              AND runs.parent_run_id IS NULL)",
        running = SessionEventType::AgentRunRunning.as_str(),
    )
});

/// The review a transferred or temporarily unbound session still needs on its first run.
/// Fails if the stored selection cannot be read.
pub fn pending_request_head(
    reader: &Connection,
    session: SessionId,
) -> rusqlite::Result<Option<Box<SessionRequestHead>>> {
    reader
        .query_row(
            &PENDING_REQUEST_SQL,
            named_params! { "@session_id": session.text().as_str() },
            |row| text_column(row, 3, |text| serde_json::from_str(&text)),
        )
        .optional()
}

impl<W: Watcher + Send + 'static> ExecutionRootSetupGate<W> {
    /// A project detach between enqueue and admission cannot turn a request into an unbound run.
    pub(super) async fn allow_unbound_run(
        &self,
        session: SessionId,
    ) -> Result<(), RunSetupGateError> {
        let pinned = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, RunBindingReadError>(pending_request_head(connection, session)?.is_some())
            })
            .await
            .map_err(failed)?;
        if pinned {
            return Err(self.refuse_no_live_workspace(session).await);
        }
        Ok(())
    }
}

/// The session's live workspace the run names, else its newest, when a detach left an older one
/// archived, among the session's own or, for a run-owned workspace, its run's; with its mount's
/// anchor, place and whether the mount is a chat's own, and the tree its preparation is making.
pub(crate) static SELECT_RUN_WORKSPACE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT workspace.id, workspace.repo_mount_id, workspace.execution_mode, workspace.state,
        workspace.fs_root, json_extract(workspace.metadata, '{CHECKOUT_ROOT_METADATA_PATH}'),
        json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}'), mount.place,
        mount.managed_session_id IS NOT NULL,
        json_extract(workspace.metadata, '{PREPARING_WORKTREE_METADATA_PATH}'),
        mount.vcs_type, mount.canonical_root,
        CASE WHEN selected.pending_link IS NOT NULL THEN selected.repo_mount_id END,
        json_extract(workspace.metadata, '{CHECKOUT_TREE_METADATA_PATH}'),
        (SELECT pending_worktree_id FROM sessions
          WHERE id = workspace.session_id AND pending_working_folder_workspace_id = workspace.id),
        json_extract(workspace.metadata, '{BOUND_ROOT_METADATA_PATH}'),
        CASE WHEN home.id IS NOT NULL AND {made} AND selected.git_registration IS NOT NULL
             THEN selected.fs_root END,
        CASE WHEN json_type(workspace.metadata, '{PENDING_CARRY_METADATA_PATH}') = 'object'
              AND json_type(workspace.metadata, '{PENDING_CARRY_METADATA_PATH}.claimed') IS NULL
             THEN workspace.metadata END,
        draft.request_head,
        draft.request_head IS NOT NULL AND (draft.project_id IS NOT mount.project_id
             OR draft.execution_mode <> workspace.execution_mode)
   FROM workspaces AS workspace
   JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
   LEFT JOIN ({pending}) AS draft ON draft.session_id = workspace.session_id
    AND workspace.workflow_run_id IS NULL
   LEFT JOIN worktrees AS selected ON selected.id = {owner}
    AND selected.repo_mount_id IN ({mounts})
   LEFT JOIN repo_mounts AS home ON home.id = selected.repo_mount_id AND home.state = '{attached}'
  WHERE workspace.session_id = @session_id AND workspace.state <> '{archived}'
    AND (workspace.workflow_run_id IS @workflow_run_id
      OR (@workspace_id IS NOT NULL AND workspace.workflow_run_id IS NULL))
    AND (@workspace_id IS NULL OR workspace.id = @workspace_id)
  ORDER BY workspace.created_at DESC, workspace.id DESC
  LIMIT 1",
        archived = <&'static str>::from(WorkspaceState::Archived),
        pending = *PENDING_REQUEST_SQL,
        owner = workspace_tree_id("workspace"),
        made = made_worktree_state_predicate("selected"),
        attached = <&'static str>::from(RepoMountState::Attached),
        mounts = repository_mounts_of("workspace.repo_mount_id"),
    )
});

// The daemon's standing tree at a root, with the branch its newest context recorded, else its own,
// and its registration.
static SELECT_TREE_BRANCH_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT tree.id, COALESCE(newest.head_branch, tree.branch_name), tree.git_registration,
        tree.pending_rebuild, count(*) OVER ()
   FROM worktrees AS tree
   {newest}
  WHERE tree.repo_mount_id = @mount_id AND tree.fs_root = @execution_root AND {standing}
    AND tree.git_registration IS NOT NULL",
        newest = newest_branch_context_join("tree"),
        standing = standing_worktree_state_predicate("tree"),
    )
});

// The folder of the daemon's standing tree with an id.
static SELECT_STANDING_TREE_ROOT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT fs_root FROM worktrees AS tree
  WHERE tree.repo_mount_id = @mount_id AND tree.id = @worktree_id AND {standing}
    AND tree.git_registration IS NOT NULL",
        standing = standing_worktree_state_predicate("tree"),
    )
});

/// The run's workspace as the binding reads it.
#[derive(Clone, Debug)]
pub(crate) struct RunWorkspace {
    /// The draft pin survives failed setup and expires when the first lead run starts.
    pub(super) request_head: Option<Box<SessionRequestHead>>,
    request_moved: bool,
    /// The exact metadata when adoption may have stopped before stash release.
    pub(crate) carry_metadata: Option<String>,
    /// The workspace.
    pub(crate) id: WorkspaceId,
    /// Its mount.
    pub(crate) repo_mount_id: RepoMountId,
    /// Whether it works in a tree of its own or a bound folder.
    pub(crate) execution_mode: ExecutionMode,
    /// Its state.
    pub(crate) state: WorkspaceState,
    /// The root folder it records, `None` before its first root.
    pub(crate) fs_root: Option<PathBuf>,
    /// The bound folder survives a failed preparation even if it cleared the root.
    pub(crate) bound_root: Option<PathBuf>,
    /// The selected checkout's registered location on a live mount. A rebuild
    /// or link repair keeps the selection until setup can settle it.
    pub(crate) registered_root: Option<PathBuf>,
    /// The checkout around that root, `None` before its first root.
    pub(crate) checkout_root: Option<PathBuf>,
    /// The repository the mount was attached as; `None` on a mount that records none.
    pub(crate) mount_common_folder: Option<PathBuf>,
    /// The selected checkout whose pending move is taken under the workspace hold.
    pub(crate) pending_target: Option<WorktreeId>,
    /// The registered checkout selected by this workspace, in either mode.
    pub(crate) checkout_tree: Option<WorktreeId>,
    /// The issuing mount and checkout whose link write this binding can settle.
    pub(crate) pending_link: Option<(RepoMountId, WorktreeId)>,
    /// The mount's version control at the start of this run.
    pub(crate) vcs_type: VcsType,
    /// The only execution root of a plain project.
    pub(crate) canonical_root: PathBuf,
    /// Where the mount's folder sits.
    pub(crate) place: Option<Place>,
    /// A chat's own folder, whose runs write no context.
    pub(crate) is_managed: bool,
    /// The tree its worktree preparation is making, named before git makes it; `None` when none
    /// is being made.
    pub(crate) preparing_worktree_id: Option<WorktreeId>,
}

impl RunWorkspace {
    /// Resolve the reviewed commit on every setup attempt, even if a prior attempt made a tree.
    pub(super) async fn reviewed_base(
        &self,
        workspaces: &WorkspaceService,
    ) -> Result<Option<GitRefName>, RunSetupGateError> {
        let Some(head) = &self.request_head else {
            return Ok(None);
        };
        if self.request_moved {
            return Err(RunSetupGateError::Refused(root_mismatch().into()));
        }
        workspaces
            .load_request_head(self.repo_mount_id, head)
            .await
            .map_err(|error| cause_of_root(error.into()))?;
        Ok(
            (self.execution_mode == ExecutionMode::ProvisionedWorktree).then(|| {
                GitRefName::new(head.head_commit_id.as_str().to_owned()).expect("a hex commit id")
            }),
        )
    }

    /// A bound session follows a registered checkout without claiming its history.
    pub(crate) fn bound_tree(&self) -> Option<WorktreeId> {
        self.checkout_tree
            .filter(|_| self.execution_mode == ExecutionMode::BoundRoot)
    }

    /// The checkout a worktree workspace records while it reads `preparing` with no root: the
    /// project's own checkout for a bind's first preparation, or the tree a bracket cut short
    /// between its begin and its end worked in; `None` for any other workspace.
    pub(crate) fn cut_tree_preparation(&self) -> Option<&Path> {
        let is_cut = self.execution_mode == ExecutionMode::ProvisionedWorktree
            && self.state == WorkspaceState::Preparing
            && self.fs_root.is_none();
        self.checkout_root.as_deref().filter(|_| is_cut)
    }
}

/// The daemon's standing tree at a worktree workspace's recorded root and the branch it is on.
#[derive(Clone, Debug)]
pub(crate) struct TreeBranch {
    /// The tree.
    pub(crate) worktree_id: WorktreeId,
    /// Its branch: its newest branch context's head branch, else the tree's own.
    pub(crate) branch: GitRefName,
    /// The registration established when the tree was made.
    pub(crate) registration: Option<TreeRegistration>,
    /// A verified rebuild interrupted after reserving its private checkout.
    pub(crate) pending: Option<PendingRebuild>,
}

/// Why a read of the binding failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RunBindingReadError {
    /// The database could not be read.
    #[error("the run's workspace rows could not be read")]
    Read(#[from] DatabaseReadError),
    /// A stored row could not be read into its typed facts.
    #[error("a run's workspace row could not be read")]
    Row(#[from] rusqlite::Error),
}

/// The live workspace of `session_id` that `named` names, else the session's newest, in the
/// session's own workspaces or `workflow_run_id`'s; `None` where it holds none. Fails where the
/// rows cannot be read.
pub(crate) fn read_run_workspace(
    connection: &Connection,
    session_id: SessionId,
    named: Option<WorkspaceId>,
    workflow_run_id: Option<WorkflowRunId>,
) -> Result<Option<RunWorkspace>, RunBindingReadError> {
    let named = named.map(|workspace_id| workspace_id.text());
    let workflow_run_id = workflow_run_id.map(|workflow_run_id| workflow_run_id.text());
    Ok(connection
        .prepare_cached(&SELECT_RUN_WORKSPACE_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@workspace_id": named.as_ref().map(UuidText::as_str),
                "@workflow_run_id": workflow_run_id.as_ref().map(UuidText::as_str),
            },
            |row| {
                let checkout_tree = optional_text_column(row, 13, |text| WorktreeId::new(&text))?;
                let preparing_worktree_id =
                    optional_text_column(row, 9, |text| WorktreeId::new(&text))?;
                let owner = optional_text_column(row, 12, |text| RepoMountId::new(&text))?;
                Ok(RunWorkspace {
                    request_head: optional_text_column(row, 18, |text| {
                        serde_json::from_str(&text)
                    })?,
                    request_moved: row.get(19)?,
                    carry_metadata: row.get(17)?,
                    id: text_column(row, 0, |text| WorkspaceId::new(&text))?,
                    repo_mount_id: text_column(row, 1, |text| RepoMountId::new(&text))?,
                    execution_mode: text_column(row, 2, closed_word)?,
                    state: text_column(row, 3, closed_word)?,
                    fs_root: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
                    checkout_root: row.get::<_, Option<String>>(5)?.map(PathBuf::from),
                    mount_common_folder: row.get::<_, Option<String>>(6)?.map(PathBuf::from),
                    place: place_column(row, 7)?,
                    is_managed: row.get(8)?,
                    pending_target: optional_text_column(row, 14, |text| WorktreeId::new(&text))?,
                    checkout_tree,
                    bound_root: row.get::<_, Option<String>>(15)?.map(PathBuf::from),
                    registered_root: row.get::<_, Option<String>>(16)?.map(PathBuf::from),
                    pending_link: owner.zip(preparing_worktree_id.or(checkout_tree)),
                    vcs_type: text_column(row, 10, closed_word)?,
                    canonical_root: PathBuf::from(row.get::<_, String>(11)?),
                    preparing_worktree_id,
                })
            },
        )
        .optional()?)
}

/// The daemon's standing tree at `workspace`'s recorded root and its branch, read whether or not
/// the folder is on disk; `None` for a bound folder, a workspace with no root yet, or a root where
/// the daemon has no standing tree. Fails where the rows cannot be read.
pub(crate) fn read_tree_branch(
    connection: &Connection,
    workspace: &RunWorkspace,
) -> Result<Option<TreeBranch>, RunBindingReadError> {
    let (ExecutionMode::ProvisionedWorktree, Some(fs_root)) =
        (workspace.execution_mode, &workspace.fs_root)
    else {
        return Ok(None);
    };
    read_tree_at(
        connection,
        workspace.repo_mount_id,
        fs_root,
        workspace.checkout_tree,
    )
}

/// A stopped preparation names the proposed tree before it is made. Only
/// preparations without that name fall back to the previous checkout.
/// Fails on an unreadable tree or registration.
pub(crate) fn read_preparing_tree(
    connection: &Connection,
    workspace: &RunWorkspace,
) -> Result<Option<PathBuf>, RunBindingReadError> {
    let Some(root) = workspace.cut_tree_preparation() else {
        return Ok(None);
    };
    let mount = workspace.repo_mount_id;
    match workspace.preparing_worktree_id {
        Some(id) => read_standing_tree_root(connection, mount, id),
        None => {
            // A newly bound provisioned workspace records its source checkout
            // too. It has no right to adopt that tree without an earlier bind.
            let Some(tree) = read_tree_at(connection, mount, root, workspace.checkout_tree)? else {
                return Ok(None);
            };
            let adopted: bool = connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM branch_contexts
                                 WHERE workspace_id = ? AND worktree_id = ?)",
                [
                    workspace.id.text().as_str(),
                    tree.worktree_id.text().as_str(),
                ],
                |row| row.get(0),
            )?;
            Ok(adopted.then(|| root.to_owned()))
        }
    }
}

/// The folder of the daemon's standing tree `worktree_id`; `None` where it does not stand, not
/// made yet, undone or retired. Fails where the rows cannot be read.
fn read_standing_tree_root(
    connection: &Connection,
    mount: RepoMountId,
    worktree_id: WorktreeId,
) -> Result<Option<PathBuf>, RunBindingReadError> {
    Ok(connection
        .prepare_cached(&SELECT_STANDING_TREE_ROOT_SQL)?
        .query_row(
            named_params! {
                "@mount_id": mount.text().as_str(),
                "@worktree_id": worktree_id.text().as_str(),
            },
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(PathBuf::from))
}

/// The daemon's standing tree whose recorded folder is exactly `folder` and the branch it is on;
/// `None` where it has none there. Fails where the rows cannot be read.
pub(crate) fn read_tree_at(
    connection: &Connection,
    mount: RepoMountId,
    folder: &Path,
    expected: Option<WorktreeId>,
) -> Result<Option<TreeBranch>, RunBindingReadError> {
    let Some(expected) = expected else {
        return Ok(None);
    };
    let execution_root = folder.to_string_lossy().into_owned();
    Ok(connection
        .prepare_cached(&SELECT_TREE_BRANCH_SQL)?
        .query_row(
            named_params! {
                "@mount_id": mount.text().as_str(),
                "@execution_root": execution_root,
            },
            |row| {
                if row.get::<_, i64>(4)? != 1 {
                    return Ok(None);
                }
                Ok(Some(TreeBranch {
                    worktree_id: text_column(row, 0, |text| WorktreeId::new(&text))?,
                    branch: text_column(row, 1, GitRefName::new)?,
                    registration: optional_text_column(row, 2, TreeRegistration::parse)?,
                    pending: optional_text_column(row, 3, PendingRebuild::parse)?,
                }))
            },
        )
        .optional()?
        .flatten()
        .filter(|tree| tree.worktree_id == expected))
}
