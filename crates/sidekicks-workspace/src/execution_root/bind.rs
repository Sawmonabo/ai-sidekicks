//! What a preparation materializes inside its bracket: the folder a `boundRoot` workspace binds,
//! read and never changed, a new worktree, a tree the daemon made that a move roots in, or a
//! deleted tree made again; the branch context each one writes; and the `lastError` a failed
//! preparation records.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use futures::future::BoxFuture;
use notify::Watcher;
use rusqlite::named_params;
use rusqlite::types::Value;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, VcsType, WorkspaceId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::{BranchContextId, WorktreeId};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{parse_stored_json_object, text_column};

use super::rebuild::{RebuildAdoption, RebuiltWorktree};
use super::{ExecutionRootError, ExecutionRootService};
use crate::errors::{WorkspaceServiceInvariantError, WorkspaceServiceInvariantKind};
use crate::folder::canonical_path::folder_key;
use crate::git::turn_snapshot::capture::CheckoutCaptureInput;
use crate::git::worktree::carry::CarriedStash;
use crate::git::worktree::creation::{CreateWorktreeInput, NameCollision, WorktreeNameRequest};
use crate::git::worktree::reads::read_current_branch;
use crate::git::worktree::rows::{
    newest_branch_context_join, outside_reserved_trees, standing_worktree_state_predicate,
};
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};
use crate::row_guards::{BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH};
use crate::service::{AttachedMount, WorkspaceRow};

// What `branch_contexts.head_branch` records while the bound checkout's HEAD is detached: git's
// own name for it, which no branch can take.
const DETACHED_HEAD_NAME: &str = "HEAD";

// The daemon's trees on the mount that stand ready to work in, each with the branches its newest
// context recorded, which a workspace moving in carries over; the tree's own stand in before any.
static SELECT_STANDING_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT tree.id, tree.fs_root,
        COALESCE(newest.base_branch, tree.base_ref),
        COALESCE(newest.head_branch, tree.branch_name), tree.git_registration
   FROM worktrees AS tree
   {newest}
  WHERE tree.repo_mount_id = @repo_mount_id AND {standing}
    AND tree.git_registration IS NOT NULL AND tree.pending_rebuild IS NULL",
        newest = newest_branch_context_join("tree"),
        standing = standing_worktree_state_predicate("tree"),
    )
});

// One row per (worktree, workspace): a workspace binding a tree again refreshes its own row, and a
// first binding inserts one beside the tree's rows for other workspaces. The conflict target
// repeats the partial index's `WHERE`, as SQLite requires; `@id` is dropped on the update arm, so
// the row's own id is returned.
static UPSERT_WORKTREE_CONTEXT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO branch_contexts (
    id, workspace_id, worktree_id, base_branch, head_branch, created_at, updated_at
  )
  SELECT @id, @workspace_id, @worktree_id, @base_branch, @head_branch, @now, @now
    FROM worktrees AS tree JOIN workspaces AS workspace
      ON workspace.repo_mount_id = tree.repo_mount_id
   WHERE workspace.id = @workspace_id AND tree.id = @worktree_id AND {standing}
     AND tree.git_registration = @registration AND tree.fs_root = @root
     AND tree.pending_rebuild IS @pending
  ON CONFLICT (worktree_id, workspace_id) WHERE worktree_id IS NOT NULL
  DO UPDATE SET base_branch = excluded.base_branch,
                head_branch = excluded.head_branch,
                updated_at = excluded.updated_at
  RETURNING id",
        standing = standing_worktree_state_predicate("tree"),
    )
});

// A `boundRoot` preparation's row: rows accumulate, so it never meets another.
static INSERT_BOUND_CONTEXT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO branch_contexts (
    id, workspace_id, worktree_id, base_branch, head_branch, created_at, updated_at
  )
  SELECT @id, @workspace_id, NULL, @base_branch, @head_branch, @now, @now
    FROM workspaces
   WHERE id = @workspace_id AND repo_mount_id = @repo_mount_id AND {}",
        outside_reserved_trees("@execution_root"),
    )
});

// The member names under the metadata paths' `$.`, so each key and its path are one fact.
const BOUND_ROOT_METADATA_KEY: &str = BOUND_ROOT_METADATA_PATH.split_at(2).1;
const CHECKOUT_ROOT_METADATA_KEY: &str = CHECKOUT_ROOT_METADATA_PATH.split_at(2).1;

/// What a preparation materializes.
pub(super) enum RootMaterialization {
    /// The folder the bind admitted, as the workspace's metadata records it.
    StoredBoundRoot,
    /// A folder a move binds from now on as a `boundRoot` checkout.
    MovedBoundRoot(PathBuf),
    /// A new worktree cut for the workspace.
    NewWorktree(NewWorktree),
    /// A standing tree the daemon made, which a move roots in.
    ExistingWorktree(ExistingWorktree),
    /// A tree the daemon made whose folder was deleted, made again at its folder.
    RebuiltWorktree(RebuiltWorktree),
}

impl RootMaterialization {
    /// The mode the root is made in.
    pub(super) fn execution_mode(&self) -> ExecutionMode {
        match self {
            Self::StoredBoundRoot | Self::MovedBoundRoot(_) => ExecutionMode::BoundRoot,
            Self::NewWorktree(_) | Self::ExistingWorktree(_) | Self::RebuiltWorktree(_) => {
                ExecutionMode::ProvisionedWorktree
            }
        }
    }

    /// The root a failure parks the workspace on: a rebuilt tree's folder, the workspace's own, so
    /// its next run's setup rebuilds it again; `None` for every other root, which a failure clears.
    pub(super) fn kept_root_on_failure(&self) -> Option<PathBuf> {
        match self {
            Self::RebuiltWorktree(rebuilt) => Some(rebuilt.fs_root.clone()),
            Self::StoredBoundRoot
            | Self::MovedBoundRoot(_)
            | Self::NewWorktree(_)
            | Self::ExistingWorktree(_) => None,
        }
    }
}

/// A new worktree's name and base, and the run and carry that make it.
pub(super) struct NewWorktree {
    /// Its name.
    pub(super) name: WorktreeNameRequest,
    /// What a taken name does.
    pub(super) on_collision: NameCollision,
    /// The base its branch is cut from; `None` takes the mount's HEAD branch.
    pub(super) base_ref: Option<GitRefName>,
    /// The run making it, `None` for a prepare before any run.
    pub(super) run_id: Option<RunId>,
    /// Whether it takes the uncommitted work of the folder the workspace works in now.
    pub(super) carry_uncommitted: bool,
}

/// A standing tree the daemon made, with the branches its newest context recorded.
pub(super) struct ExistingWorktree {
    /// Verified when the move was admitted and again before adoption.
    pub(super) registration: Box<TreeRegistration>,
    /// The tree.
    pub(super) worktree_id: WorktreeId,
    /// Its folder.
    pub(super) fs_root: PathBuf,
    /// The base its newest context recorded, else the tree's own.
    pub(super) base_branch: String,
    /// The branch its newest context recorded, else the tree's own.
    pub(super) head_branch: String,
}

/// How a root came to be. Only a created one is undone: a bound root is the person's own checkout,
/// and a tree moved into already had its owner.
pub(super) enum RootProvenance {
    /// This preparation made it.
    Created,
    /// Its registration and notice commit when the workspace adopts it.
    Rebuilt(Box<RebuildAdoption>),
    /// It stood before this preparation.
    Bound,
}

/// What a materialization made, before its branch context and the bracket's close.
pub(super) struct MaterializedRoot {
    /// The registration required before adopting any daemon checkout.
    pub(super) registration: Option<Box<TreeRegistration>>,
    /// The mode it was made in.
    pub(super) execution_mode: ExecutionMode,
    /// The folder runs work in.
    pub(super) execution_root: PathBuf,
    /// The top level of the working tree it sits in.
    pub(super) checkout_root: PathBuf,
    /// The branch the context records as its head.
    pub(super) head_branch: Option<String>,
    /// The branch the context records as its base.
    pub(super) base_branch: Option<String>,
    /// The tree, for a worktree root.
    pub(super) worktree_id: Option<WorktreeId>,
    /// Whether this preparation made it.
    pub(super) provenance: RootProvenance,
    /// The folder a moved `boundRoot` workspace binds from now on.
    pub(super) bound_root: Option<PathBuf>,
    /// The stash holding work carried onto a new tree, dropped once the tree is adopted.
    pub(super) carried_stash: Option<CarriedStash>,
}

/// The project files before a chat copies into them or a session starts its first turn.
pub trait SessionStartCapture: Send + Sync {
    /// Saves the folder once per session and lineage. Fails if the mount moved or capture failed.
    fn capture_session_start<'a>(
        &'a self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        execution_root: &'a Path,
        checkout_root: &'a Path,
    ) -> BoxFuture<'a, std::io::Result<()>>;
}

impl<W: Watcher + Send + 'static> SessionStartCapture for ExecutionRootService<W> {
    fn capture_session_start<'a>(
        &'a self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        execution_root: &'a Path,
        checkout_root: &'a Path,
    ) -> BoxFuture<'a, std::io::Result<()>> {
        Box::pin(async move {
            let mount = self
                .workspaces
                .require_attached_mount(repo_mount_id)
                .await
                .map_err(std::io::Error::other)?;
            let checkout = CheckoutCaptureInput {
                owner_folder: session_storage_folder(&self.data_folder, &session_id),
                execution_root: execution_root.to_owned(),
                checkout_root: checkout_root.to_owned(),
                lineage_id: mount.lineage_id,
                captured_at: jiff::Timestamp::now(),
                is_plain: mount.vcs_type == VcsType::None,
            };
            self.snapshots
                .capture_session_start(
                    mount.place.as_ref(),
                    &checkout,
                    mount.common_folder_anchor.as_deref(),
                )
                .await
        })
    }
}

impl<W: Watcher + Send + 'static> ExecutionRootService<W> {
    /// The registered tree at this folder. Returns none for a personal checkout.
    /// Fails on conflicting claims or an unreadable registration.
    pub(super) async fn find_standing_worktree_at(
        &self,
        repo_mount_id: RepoMountId,
        place: Option<&Place>,
        folder: &Path,
    ) -> Result<Option<ExistingWorktree>, ExecutionRootError> {
        let target = folder_key(&self.git, place, folder)
            .await
            .map_err(ExecutionRootError::Folder)?;
        let trees = self
            .reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(&SELECT_STANDING_WORKTREES_SQL)?
                    .query_map(
                        named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
                        |row| {
                            Ok(ExistingWorktree {
                                worktree_id: text_column(row, 0, |text| WorktreeId::new(&text))?,
                                fs_root: PathBuf::from(row.get::<_, String>(1)?),
                                base_branch: row.get(2)?,
                                head_branch: row.get(3)?,
                                registration: Box::new(text_column(
                                    row,
                                    4,
                                    TreeRegistration::parse,
                                )?),
                            })
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(ExecutionRootError::from)
            })
            .await?;
        let mut candidate = None;
        for tree in trees {
            if folder_key(&self.git, place, &tree.fs_root)
                .await
                .map_err(ExecutionRootError::Folder)?
                == target
                && candidate.replace(tree).is_some()
            {
                return Err(ExecutionRootError::Folder(std::io::Error::other(
                    "more than one worktree is recorded at the same folder",
                )));
            }
        }
        let Some(tree) = candidate else {
            return Ok(None);
        };
        let current = read_registration(&self.git, place, folder, RegistrationRead::Check)
            .await
            .map_err(ExecutionRootError::TreeRecord)?;
        Ok((current.as_ref() == Some(tree.registration.as_ref())).then_some(tree))
    }

    /// Makes or reads `materialization`'s root for `workspace` on `mount`. Fails with an
    /// unreadable-row invariant for a folder the workspace's metadata does not record, a
    /// bound-root invariant when git cannot name a bound folder's branch or working tree, and as
    /// the worktree creation or rebuild fails.
    pub(super) async fn materialize(
        &self,
        workspace: &WorkspaceRow,
        mount: &AttachedMount,
        materialization: RootMaterialization,
    ) -> Result<MaterializedRoot, ExecutionRootError> {
        match materialization {
            RootMaterialization::StoredBoundRoot => {
                let folder = stored_root(workspace, BOUND_ROOT_METADATA_KEY, "bound folder")?;
                self.read_bound_root(workspace, mount.vcs_type, folder, None)
                    .await
            }
            RootMaterialization::MovedBoundRoot(folder) => {
                self.read_bound_root(workspace, mount.vcs_type, folder.clone(), Some(folder))
                    .await
            }
            RootMaterialization::NewWorktree(new) => {
                self.create_worktree_root(workspace, mount, new).await
            }
            RootMaterialization::ExistingWorktree(tree) => Ok(MaterializedRoot {
                registration: Some(tree.registration),
                execution_mode: ExecutionMode::ProvisionedWorktree,
                execution_root: tree.fs_root.clone(),
                checkout_root: tree.fs_root,
                head_branch: Some(tree.head_branch),
                base_branch: Some(tree.base_branch),
                worktree_id: Some(tree.worktree_id),
                provenance: RootProvenance::Bound,
                bound_root: None,
                carried_stash: None,
            }),
            RootMaterialization::RebuiltWorktree(rebuilt) => {
                self.materialize_rebuilt_tree(workspace, mount, rebuilt)
                    .await
            }
        }
    }

    // `boundRoot`: `folder` on the branch it is on, inside the working tree git names for it, its
    // base anchored to that branch since nothing is cut.
    async fn read_bound_root(
        &self,
        workspace: &WorkspaceRow,
        vcs_type: VcsType,
        folder: PathBuf,
        bound_root: Option<PathBuf>,
    ) -> Result<MaterializedRoot, ExecutionRootError> {
        let (checkout_root, head_branch) = if vcs_type == VcsType::None {
            (folder.clone(), None)
        } else {
            let unreadable = |source: Box<dyn std::error::Error + Send + Sync>| {
                invariant(
                    workspace.id,
                    WorkspaceServiceInvariantKind::BoundRootUnreadable,
                    "gave git no branch or working tree",
                    Some(source),
                )
            };
            let branch = read_current_branch(&self.git, workspace.place.as_ref(), &folder)
                .await
                .map_err(|failure| unreadable(Box::new(failure)))?;
            let checkout_root = self
                .resolver
                .read_working_tree_root(workspace.place.as_ref(), &folder)
                .await
                .map_err(|failure| unreadable(Box::new(failure)))?
                .ok_or_else(|| unreadable("git names no working tree around the folder".into()))?;
            (
                checkout_root,
                Some(branch.unwrap_or_else(|| DETACHED_HEAD_NAME.to_owned())),
            )
        };
        Ok(MaterializedRoot {
            registration: None,
            execution_mode: ExecutionMode::BoundRoot,
            execution_root: folder,
            checkout_root,
            base_branch: head_branch.clone(),
            head_branch,
            worktree_id: None,
            provenance: RootProvenance::Bound,
            bound_root,
            carried_stash: None,
        })
    }

    // `provisionedWorktree`: a new tree cut for this workspace, carrying the uncommitted work of
    // the checkout the workspace works in now when asked.
    async fn create_worktree_root(
        &self,
        workspace: &WorkspaceRow,
        mount: &AttachedMount,
        new: NewWorktree,
    ) -> Result<MaterializedRoot, ExecutionRootError> {
        let carry_uncommitted_from = if new.carry_uncommitted {
            Some(stored_root(
                workspace,
                CHECKOUT_ROOT_METADATA_KEY,
                "folder to carry uncommitted work from",
            )?)
        } else {
            None
        };
        // Named on the workspace before git makes it, so a preparation a stop cuts short adopts
        // this tree at the next send rather than making another.
        let worktree_id =
            WorktreeId::try_from(mint_uuid_v7()).expect("a minted UUID is a worktree id");
        self.workspaces
            .record_preparing_tree(workspace.id, worktree_id)
            .await?;
        let created = self
            .creator
            .create(CreateWorktreeInput {
                worktree_id,
                repo_mount_id: mount.id,
                session_id: workspace.session_id,
                run_id: new.run_id,
                name: new.name,
                on_collision: new.on_collision,
                base_ref: new.base_ref,
                carry_uncommitted_from,
                actor: None,
                correlation_id: None,
            })
            .await?;
        Ok(MaterializedRoot {
            registration: Some(Box::new(created.registration)),
            execution_mode: ExecutionMode::ProvisionedWorktree,
            execution_root: created.fs_root.clone(),
            checkout_root: created.fs_root,
            // The name made, not the one asked: a derived name may have taken an ordinal.
            head_branch: Some(created.branch_name.as_str().to_owned()),
            base_branch: Some(created.base_ref.as_str().to_owned()),
            worktree_id: Some(created.worktree_id),
            provenance: RootProvenance::Created,
            bound_root: None,
            carried_stash: created.carried_stash,
        })
    }

    /// Writes the workspace's branch context for `materialized`: refreshed in place for a tree the
    /// workspace bound before, a new row otherwise. Fails as the write fails.
    pub(super) async fn write_branch_context(
        &self,
        workspace: &WorkspaceRow,
        materialized: &MaterializedRoot,
    ) -> Result<BranchContextId, ExecutionRootError> {
        let workspace_id = workspace.id;
        let branch_context_id = BranchContextId::try_from(mint_uuid_v7())
            .expect("a minted UUID is a branch context id");
        let mut bindings = vec![
            text_binding("@id", branch_context_id.text().as_str()),
            text_binding("@workspace_id", workspace_id.text().as_str()),
            nullable_text_binding("@base_branch", materialized.base_branch.as_deref()),
            nullable_text_binding("@head_branch", materialized.head_branch.as_deref()),
            text_binding("@now", WireInstant::now().as_str()),
        ];
        let Some(worktree_id) = materialized.worktree_id else {
            bindings.extend([
                text_binding("@repo_mount_id", workspace.repo_mount_id.text().as_str()),
                text_binding(
                    "@execution_root",
                    &materialized.execution_root.to_string_lossy(),
                ),
                text_binding(
                    "@checkout_root",
                    &materialized.checkout_root.to_string_lossy(),
                ),
            ]);
            self.writer
                .write(vec![WriteStatement {
                    sql: Cow::Borrowed(INSERT_BOUND_CONTEXT_SQL.as_str()),
                    bindings: StatementBindings::Named(bindings),
                    expected_row_count: Some(1),
                }])
                .await?;
            return Ok(branch_context_id);
        };
        let current = read_registration(
            &self.git,
            workspace.place.as_ref(),
            &materialized.checkout_root,
            RegistrationRead::Check,
        )
        .await
        .map_err(ExecutionRootError::TreeRecord)?;
        let registration = materialized
            .registration
            .as_deref()
            .filter(|owner| Some(*owner) == current.as_ref())
            .ok_or_else(super::rebuild::unverified)?;
        let (prior, pending) = match &materialized.provenance {
            RootProvenance::Rebuilt(rebuilt) => (&rebuilt.original, Some(rebuilt.pending.text())),
            RootProvenance::Created | RootProvenance::Bound => (registration, None),
        };
        bindings.push(text_binding("@registration", &prior.text()));
        bindings.push(nullable_text_binding("@pending", pending.as_deref()));
        bindings.push(text_binding(
            "@root",
            &materialized.execution_root.to_string_lossy(),
        ));
        bindings.push(nullable_text_binding(
            "@worktree_id",
            Some(worktree_id.text().as_str()),
        ));
        let results = self
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(UPSERT_WORKTREE_CONTEXT_SQL.as_str()),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: Some(1),
            }])
            .await?;
        // The writer refuses any count but the one row the upsert returns.
        match results
            .first()
            .and_then(|result| result.rows.first())
            .and_then(|row| row.first())
        {
            Some(Value::Text(id)) => BranchContextId::new(id).map_err(|error| {
                invariant(
                    workspace_id,
                    WorkspaceServiceInvariantKind::BranchContextUnreadable,
                    "kept a branch context whose id is no UUID",
                    Some(Box::new(error)),
                )
            }),
            _ => Err(invariant(
                workspace_id,
                WorkspaceServiceInvariantKind::BranchContextUnreadable,
                "kept a branch context the write did not name",
                None,
            )),
        }
    }
}

/// The `lastError` a failed preparation records: a refusal's code and message, else the failure's
/// own message, each free of paths but a failed rebuild's git line, which can name the tree's own
/// folder; the cause underneath, which can name one, stays out.
pub(crate) fn last_error_detail(failure: &ExecutionRootError) -> String {
    if let Some(refusal) = failure.refusal() {
        return format!("{}: {}", refusal.code.as_str(), refusal.message);
    }
    match failure {
        ExecutionRootError::Undone(undone) => last_error_detail(undone.original()),
        ExecutionRootError::Preparation { failure, .. } => last_error_detail(failure),
        ExecutionRootError::Invariant(invariant) => invariant.message.clone(),
        ExecutionRootError::Refused(refusal) => refusal.message.clone(),
        ExecutionRootError::Workspace(_)
        | ExecutionRootError::Creation(_)
        | ExecutionRootError::Rebuild(_)
        | ExecutionRootError::WorkPutBack(_)
        | ExecutionRootError::Read(_)
        | ExecutionRootError::Row(_)
        | ExecutionRootError::Write(_)
        | ExecutionRootError::Stamp(_)
        | ExecutionRootError::Folder(_)
        | ExecutionRootError::TreeList(_)
        | ExecutionRootError::TreeRecord(_)
        | ExecutionRootError::RootText(_) => failure.to_string(),
    }
}

// The folder the workspace's metadata records under `key`; an unreadable-row invariant naming
// `what` when it records none.
fn stored_root(
    workspace: &WorkspaceRow,
    key: &str,
    what: &str,
) -> Result<PathBuf, ExecutionRootError> {
    let members = parse_stored_json_object(&workspace.metadata).map_err(|fault| {
        invariant(
            workspace.id,
            WorkspaceServiceInvariantKind::WorkspaceRowUnprojectable,
            "holds metadata that is no JSON object",
            Some(Box::new(fault)),
        )
    })?;
    members
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| {
            invariant(
                workspace.id,
                WorkspaceServiceInvariantKind::WorkspaceRowUnprojectable,
                &format!("records no {what}"),
                None,
            )
        })
}

fn invariant(
    workspace_id: WorkspaceId,
    kind: WorkspaceServiceInvariantKind,
    what: &str,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
) -> ExecutionRootError {
    WorkspaceServiceInvariantError {
        message: format!("workspace {workspace_id} {what}"),
        kind,
        workspace_id: Some(workspace_id),
        source,
    }
    .into()
}
