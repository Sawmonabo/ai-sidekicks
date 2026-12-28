//! The workspace service: the one owner of the `workspaces` table's lifecycle. A bind lands a
//! session's workspace on an attached mount; the list reads each workspace's health, moving a
//! ready one whose root is gone to `rootLost`; the write gate refuses a run a workspace cannot
//! take; and the preparation bracket's rows move a workspace through `preparing` to `ready` or
//! `rootLost`.
//!
//! - Every transition writes its row in its event's prelude, so the row and the event commit
//!   together; each is a compare-and-swap expecting one row, so a row that moved refuses the write,
//!   event and all.
//! - `fs_root` is an approval's scope: only a completed preparation writes a path. A transfer
//!   has already prepared and verified its folder at bind time.
//! - A bind records the folder it admitted (`boundRoot`, never cleared, rewritten by a move into
//!   another tree) and that folder's checkout (`checkoutRoot`, rewritten by every completed
//!   preparation).
//! - No workspace is held for a run: two sessions' runs may work in one folder at once.
//! - A bind and a completed preparation each hold the checkout they write until the write
//!   commits; while the retired-tree cleanup deletes a folder holding it, each waits for that to
//!   end and is admitted again.
//!
//! - A workflow run started on a named project works in a workspace of its own on that project's
//!   mount, which the session's reads leave out.
//!
//! - A run-owned workspace's moves write its row alone, never an event into its chat's log, so a
//!   start that made no run, or one a stop cut, leaves nothing there once its workspace is deleted.
//!
//! The writes that share another row's write are not here: a detach's archive and a managed
//! mount's deletion, a re-attach's move to the new mount, a session purge's delete, and a
//! run-owned workspace's archive at its run's end and its delete with its run.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension, Row, named_params};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::folders::RepoMountRootResolutionReason;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountHealth, RepoMountId, RepoMountState, VcsType, WorkspaceId,
    WorkspaceState,
};
use sidekicks_contracts::repo::workspace::{WorkspaceBindRequest, WorkspaceBindResponse};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::session_directory::read_session_state_through;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::log_service::{EventAppendError, EventLogAppendReceipt};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventEmitError, SessionEventLinkage,
};

use crate::errors::{WorkspaceRefusal, WorkspaceServiceInvariantError};
use crate::event_emitter::{EmitWorkspaceEventInput, WorkspaceEventEmitter};
use crate::git::worktree::occupancy::MountOccupancyReader;
use crate::git::worktree::rows::{LIVE_WORKTREE_STATE_PREDICATE, outside_reserved_trees};
use crate::projector::{HealthProjectionError, RepoMountHealthRow};
use crate::repo::errors::RepoRefusal;
use crate::repo::mount::health::{MountHealthProbeError, probe_repo_mount_health};
use crate::repo::root_resolver::RepoRootResolver;
use crate::row_guards::{
    BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH, CHECKOUT_TREE_METADATA_PATH,
    COMMON_DIR_METADATA_PATH, assert_mode_offered, expect_single_row_changed,
};
use crate::run_setup_gates::execution_root::context::run_workspace_delete_sql;
use crate::trust_envelope::{
    AdmittedExecutionRoot, WorkspaceExecutionRootCandidate, validate_execution_root,
};

pub mod binding;
pub(crate) mod checkout;
pub(crate) mod list;
pub(crate) mod preparation;

/// The statements the service's reads keep prepared on each read connection: a session's live
/// workspace, the attached mount, the managed folder hold, the attached roots, the mount's live
/// trees, a workspace, a run's workspace (`SELECT_WORKFLOW_RUN_WORKSPACE_SQL`), the workspace
/// list, any bound checkout's owner and the session state read.
pub const WORKSPACE_SERVICE_STATEMENT_CAPACITY: usize = 10;

// A session's own live workspace on one mount; `idx_workspaces_live_session_mount` holds it to one
// row, and an archived workspace is history and a run-owned one its run's, so neither counts.
static LIVE_WORKSPACE_OF_SESSION_ON_MOUNT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "session_id = @session_id AND repo_mount_id = @repo_mount_id AND state <> '{}'
     AND workflow_run_id IS NULL",
        <&'static str>::from(WorkspaceState::Archived)
    )
});

static SELECT_LIVE_WORKSPACE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, execution_mode, state FROM workspaces WHERE {}",
        *LIVE_WORKSPACE_OF_SESSION_ON_MOUNT
    )
});

// `SELECT … FROM repo_mounts` rather than `VALUES` re-tests inside the write that the mount is
// still attached, that the session still exists and that no other bind gave it a live workspace of
// its own on the mount since the reads: zero rows refuses the write and its initial workspace event.
// A run-owned workspace stands beside the session's own.
static BIND_WORKSPACE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO workspaces (
    id, session_id, repo_mount_id, execution_mode, fs_root, state, metadata, workflow_run_id,
    created_at, updated_at
  )
  SELECT @id, @session_id, @repo_mount_id, @execution_mode, CASE WHEN @prepared THEN @bound_root END,
         CASE WHEN @prepared THEN '{ready}' ELSE '{preparing}' END,
         json_patch(json_object('{bound}', @bound_root, '{checkout}', @checkout_root),
                    json_object('{owner}', @bound_tree)),
         @workflow_run_id, @now, @now
    FROM repo_mounts
   WHERE id = @repo_mount_id AND state = '{attached}'
     AND canonical_root = @mount_root AND local_path = @local_path AND place IS @place
     AND json_extract(metadata, '{COMMON_DIR_METADATA_PATH}') IS @common
     AND (managed_session_id IS NULL OR EXISTS (SELECT 1 FROM managed_folder_holds
         WHERE repo_mount_id = @repo_mount_id AND session_id = @session_id))
     AND {admitted} AND {verified}
     AND EXISTS (SELECT 1 FROM sessions WHERE id = @session_id)
     AND (@workflow_run_id IS NOT NULL OR NOT EXISTS (SELECT 1 FROM workspaces WHERE {live}))",
        preparing = <&'static str>::from(WorkspaceState::Preparing),
        ready = <&'static str>::from(WorkspaceState::Ready),
        attached = <&'static str>::from(RepoMountState::Attached),
        live = *LIVE_WORKSPACE_OF_SESSION_ON_MOUNT,
        admitted = outside_reserved_trees("@bound_root"),
        verified = checkout::BOUND_OWNER_GUARD.as_str(),
        bound = BOUND_ROOT_METADATA_PATH.split_at(2).1,
        checkout = CHECKOUT_ROOT_METADATA_PATH.split_at(2).1,
        owner = CHECKOUT_TREE_METADATA_PATH.split_at(2).1,
    )
});

// Attached only: a detached mount is no bind target, and `repoMount.notFound` says so.
static SELECT_ATTACHED_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, local_path, canonical_root, place, managed_session_id,
        json_extract(metadata, '{COMMON_DIR_METADATA_PATH}'), lineage_id, vcs_type
   FROM repo_mounts
  WHERE id = @repo_mount_id AND state = '{}'",
        <&'static str>::from(RepoMountState::Attached)
    )
});

// Whether the session holds the managed mount.
const SELECT_MANAGED_FOLDER_HOLD_SQL: &str = "SELECT EXISTS (SELECT 1 FROM managed_folder_holds
  WHERE repo_mount_id = @repo_mount_id AND session_id = @session_id)";

/// The canonical root of every attached mount: the trust envelope's attached roots, and the roots
/// the retired-tree cleanup leaves in place.
pub(crate) static SELECT_ATTACHED_MOUNT_ROOTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT canonical_root FROM repo_mounts WHERE state = '{}' AND place IS @place ORDER BY canonical_root",
        <&'static str>::from(RepoMountState::Attached)
    )
});

// The trees the daemon made for a mount and keeps on disk, admitted by provenance.
static SELECT_LIVE_WORKTREE_ROOTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT fs_root FROM worktrees
  WHERE repo_mount_id = @repo_mount_id AND {}
  ORDER BY fs_root",
        *LIVE_WORKTREE_STATE_PREDICATE
    )
});

// A workspace with the place of its mount, where its root is, and whether a workflow run owns it.
const SELECT_WORKSPACE_SQL: &str = "SELECT workspace.id, workspace.session_id,
        workspace.repo_mount_id, workspace.execution_mode, workspace.fs_root, workspace.state,
        workspace.metadata, mount.place, workspace.workflow_run_id IS NOT NULL
   FROM workspaces AS workspace
   JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
  WHERE workspace.id = @workspace_id";

// The workspace a workflow run owns.
const SELECT_WORKFLOW_RUN_WORKSPACE_SQL: &str =
    "SELECT id FROM workspaces WHERE workflow_run_id = @workflow_run_id";

// The deletes of the workspace one workflow run owns, its branch contexts first, then itself.
static RUN_WORKSPACE_DELETE_SQL: LazyLock<[String; 2]> =
    LazyLock::new(|| run_workspace_delete_sql("@workflow_run_id"));

/// Why a workspace call failed: a refusal the wire carries, or a failure inside the daemon.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceServiceError {
    /// The call was refused with its code; nothing was written.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// A row or a transition broke what the workspace lifecycle holds; no wire code names it.
    #[error(transparent)]
    Invariant(#[from] WorkspaceServiceInvariantError),
    /// The database could not be read.
    #[error("the workspace tables could not be read")]
    Read(#[from] DatabaseReadError),
    /// A stored row could not be read into its typed facts.
    #[error("a workspace or repo mount row could not be read")]
    Row(#[from] rusqlite::Error),
    /// A mount's health probe and its row did not belong together.
    #[error(transparent)]
    HealthProjection(#[from] HealthProjectionError),
    /// The event and the row it carries were not kept.
    #[error("a workspace event was not appended")]
    Append(#[source] SessionEventEmitError),
    /// The folder a workspace is written into could not be resolved (a permission refusal).
    #[error("the folder a workspace is written into could not be resolved")]
    Folder(#[source] io::Error),
}

/// What the workspace service is built from.
pub struct WorkspaceServiceDeps {
    /// The read pool, sized with [`WORKSPACE_SERVICE_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The one seam every workspace event is appended through, each write riding in its event's
    /// prelude.
    pub events: Arc<WorkspaceEventEmitter>,
    /// Asks git for a mount's identity and the working trees the trust envelope admits.
    pub resolver: RepoRootResolver,
    /// The writer a run-owned workspace's rows are written through alone, with no event.
    pub writer: Arc<DatabaseWriter>,
    /// The daemon's one occupancy reader, whose holds keep a workspace's write waiting while the
    /// retired-tree cleanup deletes its folder.
    pub occupancy: MountOccupancyReader,
}

/// Owns every workspace lifecycle transition and the `workspaces` writes that share no other row's
/// write; each transition's legal predecessor states sit in its `UPDATE`'s `WHERE`.
pub struct WorkspaceService {
    reads: Arc<DatabaseReadPool>,
    events: Arc<WorkspaceEventEmitter>,
    resolver: RepoRootResolver,
    writer: Arc<DatabaseWriter>,
    occupancy: MountOccupancyReader,
    /// Where a test holds a `rootLost` move between its row read and its write.
    #[cfg(test)]
    pub(crate) root_lost_pause: PausePoint,
}

/// What a bind lands: the session, the mount, the mode, the folder it names, `None` rooting at
/// the attached working tree, and the workflow run a run-owned workspace serves.
struct WorkspaceBindTarget<'a> {
    session_id: SessionId,
    repo_mount_id: RepoMountId,
    execution_mode: ExecutionMode,
    named_folder: Option<&'a Path>,
    workflow_run_id: Option<WorkflowRunId>,
}

/// A workspace row with the place of its mount.
#[derive(Clone, Debug)]
pub(crate) struct WorkspaceRow {
    /// The workspace.
    pub(crate) id: WorkspaceId,
    /// The session whose log takes its events.
    pub(crate) session_id: SessionId,
    /// Its mount.
    pub(crate) repo_mount_id: RepoMountId,
    /// Its mode.
    pub(crate) execution_mode: ExecutionMode,
    /// Its execution root, `None` while it is being made.
    pub(crate) fs_root: Option<PathBuf>,
    /// Its state as stored.
    pub(crate) state: WorkspaceState,
    /// Its `metadata` JSON object.
    pub(crate) metadata: String,
    /// Its mount's place; `None` on macOS and Linux.
    pub(crate) place: Option<Place>,
    /// Whether a workflow run owns it, so its moves write no event into its chat's log.
    pub(crate) is_run_owned: bool,
}

/// An attached mount's facts a bind and the write gate read.
#[derive(Clone, Debug)]
pub(crate) struct AttachedMount {
    /// The mount.
    pub(crate) id: RepoMountId,
    /// The path as entered at attach, where a bind naming no folder roots.
    pub(crate) local_path: PathBuf,
    /// The resolved root, as stored.
    pub(crate) canonical_root: PathBuf,
    /// Where the root is; `None` on macOS and Linux.
    pub(crate) place: Option<Place>,
    /// The chat a managed mount's folder is made for, `None` for a project's mount.
    pub(crate) managed_session_id: Option<SessionId>,
    /// The git common folder recorded at attach; `None` on a managed mount.
    pub(crate) common_folder_anchor: Option<PathBuf>,
    /// The mount's version control, including plain folders.
    pub(crate) vcs_type: VcsType,
    /// The mount's lineage, which its capture folders are named for.
    pub(crate) lineage_id: RepoMountId,
}

impl WorkspaceService {
    /// The service over `deps`.
    pub fn new(deps: WorkspaceServiceDeps) -> Self {
        Self {
            reads: deps.reads,
            events: deps.events,
            resolver: deps.resolver,
            writer: deps.writer,
            occupancy: deps.occupancy,
            #[cfg(test)]
            root_lost_pause: PausePoint::default(),
        }
    }

    /// The daemon's one occupancy reader, whose write hold every write that puts a workspace in a
    /// folder takes.
    pub(crate) fn occupancy(&self) -> &MountOccupancyReader {
        &self.occupancy
    }

    /// Binds `request`'s session to an attached mount: the workspace lands `preparing` with no
    /// root, recording the folder admitted and its checkout. A session that already has a live
    /// workspace on the mount is answered that workspace as it stands, whatever mode and state,
    /// and nothing is probed or written. Refuses `session.notFound`, `repoMount.notFound` for a
    /// mount not attached, `repoMount.managed` for a chat's managed workspace the session does not
    /// hold, `workspace.modeUnsupported`, `workspace.rootUnavailable` when the mount's folder is
    /// out of reach, `repoMount.rootResolutionFailed` when it holds another repository or git
    /// cannot answer, and `repoMount.outsideTrustEnvelope` for a folder outside the mount's trees.
    pub async fn bind(
        &self,
        request: &WorkspaceBindRequest,
    ) -> Result<WorkspaceBindResponse, WorkspaceServiceError> {
        let named_folder = request
            .directory
            .as_ref()
            .map(|directory| Path::new(directory.as_str()))
            .filter(|directory| !directory.as_os_str().is_empty());
        self.bind_workspace(WorkspaceBindTarget {
            session_id: request.session_id,
            repo_mount_id: request.repo_mount_id,
            execution_mode: request.execution_mode,
            named_folder,
            workflow_run_id: None,
        })
        .await
    }

    /// Binds a workspace workflow run `workflow_run_id` of `session_id` owns, a `boundRoot`
    /// checkout at `folder` on the attached mount `repo_mount_id`, beside any workspace of the
    /// session's own, and answers its id; it lands `preparing` as a bind does. Refuses as
    /// [`WorkspaceService::bind`] does.
    pub async fn bind_run_workspace(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        folder: &Path,
        workflow_run_id: WorkflowRunId,
    ) -> Result<WorkspaceId, WorkspaceServiceError> {
        Ok(self
            .bind_workspace(WorkspaceBindTarget {
                session_id,
                repo_mount_id,
                execution_mode: ExecutionMode::BoundRoot,
                named_folder: Some(folder),
                workflow_run_id: Some(workflow_run_id),
            })
            .await?
            .workspace_id)
    }

    /// Deletes the workspace workflow run `workflow_run_id` owns, with its branch contexts, where
    /// no run row follows its bind, writing nothing into its chat's log; does nothing where it owns
    /// none. Fails as the read or the write fails.
    pub async fn discard_run_workspace(
        &self,
        workflow_run_id: WorkflowRunId,
    ) -> Result<(), WorkspaceServiceError> {
        let owned = self
            .reads
            .read::<_, WorkspaceServiceError>(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_WORKFLOW_RUN_WORKSPACE_SQL)?
                    .query_row(
                        named_params! { "@workflow_run_id": workflow_run_id.text().as_str() },
                        |row| text_column(row, 0, |text| WorkspaceId::new(&text)),
                    )
                    .optional()?)
            })
            .await?;
        if owned.is_none() {
            return Ok(());
        }
        let run_id = text_binding("@workflow_run_id", workflow_run_id.text().as_str());
        let [branch_contexts, workspace] = &*RUN_WORKSPACE_DELETE_SQL;
        let delete = |sql: &'static String, expected_row_count| WriteStatement {
            sql: Cow::Borrowed(sql.as_str()),
            bindings: StatementBindings::Named(vec![run_id.clone()]),
            expected_row_count,
        };
        let deleted = self
            .writer
            .write(vec![
                delete(branch_contexts, None),
                delete(workspace, Some(1)),
            ])
            .await;
        match deleted {
            // Another discard deleted it since the read.
            Err(error) if error.refused_statement_index().is_some() => Ok(()),
            ended => ended
                .map(drop)
                .map_err(|error| WorkspaceServiceError::Append(row_write_failure(error))),
        }
    }

    // The bind of `target`, as `bind` says; a run-owned workspace is always new, since its run is.
    async fn bind_workspace(
        &self,
        target: WorkspaceBindTarget<'_>,
    ) -> Result<WorkspaceBindResponse, WorkspaceServiceError> {
        let WorkspaceBindTarget {
            session_id,
            repo_mount_id,
            execution_mode,
            named_folder: _,
            workflow_run_id,
        } = target;
        if !self.session_exists(session_id).await? {
            return Err(session_not_found(&session_id).into());
        }
        let mount = self.require_attached_mount(repo_mount_id).await?;
        // A managed mount admits only the chats holding it; a hold goes only with its chat's
        // purge, so the read decides.
        if mount.managed_session_id.is_some()
            && !self.holds_managed_mount(session_id, repo_mount_id).await?
        {
            return Err(RepoRefusal::MountManaged { repo_mount_id }.into());
        }
        assert_mode_offered(execution_mode, &mount)?;
        if workflow_run_id.is_none()
            && let Some(bound) = self.read_live_workspace(session_id, repo_mount_id).await?
        {
            return Ok(bound);
        }

        let binding::PendingBinding {
            workspace_id,
            insert,
            hold: _hold,
        } = self
            .prepare_binding(&mount, &target, binding::Arrival::Pending)
            .await?;
        // A session's own workspace's birth event names the mount, the one place a transcript
        // reader learns which mount the workspace is on; a run-owned one writes no event.
        let appended = self
            .write_transition(
                workflow_run_id.is_some(),
                prelude(insert),
                async |linkage| {
                    self.events
                        .emit_workspace_preparing(
                            EmitWorkspaceEventInput {
                                session_id,
                                workspace_id,
                                repo_mount_id: Some(repo_mount_id),
                                actor: None,
                            },
                            linkage,
                        )
                        .await
                },
            )
            .await;
        if appended
            .as_ref()
            .is_err_and(|error| error.refused_statement_index().is_some())
        {
            // A bind of this session to this mount that committed since the reads is the answer;
            // a session purged since is refused; else the mount left `attached` and the move
            // refusal below stands.
            if workflow_run_id.is_none()
                && let Some(bound) = self.read_live_workspace(session_id, repo_mount_id).await?
            {
                return Ok(bound);
            }
            if !self.session_exists(session_id).await? {
                return Err(session_not_found(&session_id).into());
            }
        }
        expect_single_row_changed(appended, workspace_id, "bind", "its repo mount")?;
        Ok(WorkspaceBindResponse {
            workspace_id,
            execution_mode,
            state: WorkspaceState::Preparing,
        })
    }

    /// Admits `folder` for a move of the workspace into another tree, as a bind admits its pick.
    /// Refuses `workspace.notFound`, `repoMount.notFound` for a mount no longer attached,
    /// `workspace.rootUnavailable` when the mount's folder is out of reach,
    /// `repoMount.rootResolutionFailed` when it holds another repository, and
    /// `repoMount.outsideTrustEnvelope` for a folder outside the mount's trees.
    pub(crate) async fn admit_folder(
        &self,
        workspace_id: WorkspaceId,
        folder: &Path,
    ) -> Result<AdmittedExecutionRoot, WorkspaceServiceError> {
        let row = self.require_workspace_row(workspace_id).await?;
        let mount = self.require_attached_mount(row.repo_mount_id).await?;
        self.admit_on_healthy_mount(&mount, folder, Some(&row), false)
            .await
    }

    /// Refuses, writing nothing, a workspace whose mount is not attached (`repoMount.notFound`),
    /// whose mount folder is out of reach (`workspace.rootUnavailable`), or whose mount folder
    /// holds another repository than the one attached there (`repoMount.rootResolutionFailed`,
    /// `rootMismatch`); `workspace.notFound` for no such workspace.
    pub(crate) async fn assert_mount_healthy(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<(), WorkspaceServiceError> {
        let row = self.require_workspace_row(workspace_id).await?;
        let mount = self.require_attached_mount(row.repo_mount_id).await?;
        self.refuse_unhealthy_mount(&mount, Some(workspace_id))
            .await
    }

    // The picked folder admitted on a mount that is reachable and still holds its repository.
    // Reachability comes first: the envelope resolves its candidate, which fails on a vanished
    // root and would refuse `outsideTrustEnvelope` where `rootUnavailable` is the truth.
    async fn admit_on_healthy_mount(
        &self,
        mount: &AttachedMount,
        folder: &Path,
        row: Option<&WorkspaceRow>,
        prepared: bool,
    ) -> Result<AdmittedExecutionRoot, WorkspaceServiceError> {
        self.refuse_unhealthy_mount(mount, row.map(|row| row.id))
            .await?;
        let (attached_mount_roots, provenance_roots) = self.read_envelope_roots(mount).await?;
        let admitted_child = [folder.to_owned()];
        let anchor = if attached_mount_roots.contains(&mount.canonical_root)
            && binding::received_folder(mount, folder, row, prepared)
        {
            folder
        } else {
            &mount.canonical_root
        };
        if let Some(Place::Wsl(place)) = &mount.place {
            if !attached_mount_roots
                .iter()
                .any(|root| root.as_os_str() == mount.canonical_root.as_os_str())
            {
                return Err(root_mismatch().into());
            }
            let check = crate::wsl::Work::Admit {
                anchor: anchor.to_owned(),
                vcs_type: mount.vcs_type,
                directory: Some(folder.to_owned()),
                provenance_roots,
            };
            return Ok(crate::wsl::repository(&self.resolver.git, place, check).await?);
        }
        Ok(validate_execution_root(
            &self.resolver,
            WorkspaceExecutionRootCandidate {
                vcs_type: mount.vcs_type,
                mount_canonical_root: anchor,
                directory: Some(folder),
                attached_mount_roots: if anchor == mount.canonical_root {
                    &attached_mount_roots
                } else {
                    &admitted_child
                },
                provenance_roots: &provenance_roots,
            },
        )
        .await?)
    }

    /// Refuses a mount whose folder is out of reach (`rootUnavailable`, naming the workspace
    /// when there is one) or holds another repository (`rootMismatch`).
    pub(crate) async fn refuse_unhealthy_mount(
        &self,
        mount: &AttachedMount,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<(), WorkspaceServiceError> {
        match self.probe_mount_health(mount).await? {
            RepoMountHealth::Healthy { .. } => Ok(()),
            RepoMountHealth::Unreachable { .. } => {
                Err(WorkspaceRefusal::RootUnavailable { workspace_id }.into())
            }
            RepoMountHealth::IdentityMismatch { .. } => Err(root_mismatch().into()),
        }
    }

    // The mount's health now; git that cannot answer refuses as the resolver refused.
    async fn probe_mount_health(
        &self,
        mount: &AttachedMount,
    ) -> Result<RepoMountHealth, WorkspaceServiceError> {
        let health_row = RepoMountHealthRow {
            canonical_root: &mount.canonical_root,
            place: mount.place.as_ref(),
            common_dir_anchor: mount.common_folder_anchor.as_deref(),
        };
        match probe_repo_mount_health(&self.resolver, &health_row).await {
            Ok(health) => Ok(health),
            Err(MountHealthProbeError::GitUnanswered(refusal)) => Err(refusal.into()),
            Err(MountHealthProbeError::Projection(error)) => Err(error.into()),
        }
    }

    // Every attached mount's root, and the roots the mount itself admits by provenance: a managed
    // mount's folder is the daemon's own, a project's the trees the daemon made for it.
    async fn read_envelope_roots(
        &self,
        mount: &AttachedMount,
    ) -> Result<(Vec<PathBuf>, Vec<PathBuf>), WorkspaceServiceError> {
        let managed_root = mount
            .managed_session_id
            .map(|_| mount.canonical_root.clone());
        let repo_mount_id = mount.id;
        let place = sidekicks_store::database::statement::place_value(mount.place.as_ref());
        self.reads
            .read(ReadLength::Short, move |connection| {
                let attached = read_paths(
                    connection,
                    &SELECT_ATTACHED_MOUNT_ROOTS_SQL,
                    named_params! {"@place":place},
                )?;
                let provenance = match managed_root {
                    Some(managed_root) => vec![managed_root],
                    None => read_paths(
                        connection,
                        &SELECT_LIVE_WORKTREE_ROOTS_SQL,
                        named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
                    )?,
                };
                Ok((attached, provenance))
            })
            .await
    }

    // Whether the directory holds the session.
    async fn session_exists(&self, session_id: SessionId) -> Result<bool, WorkspaceServiceError> {
        Ok(
            read_session_state_through::<WorkspaceServiceError>(&self.reads, session_id)
                .await?
                .is_some(),
        )
    }

    // Whether the session holds the managed mount.
    async fn holds_managed_mount(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
    ) -> Result<bool, WorkspaceServiceError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_MANAGED_FOLDER_HOLD_SQL)?
                    .query_row(
                        named_params! {
                            "@session_id": session_id.text().as_str(),
                            "@repo_mount_id": repo_mount_id.text().as_str(),
                        },
                        |row| row.get(0),
                    )?)
            })
            .await
    }

    // The session's live workspace on the mount as stored, `None` when it has none.
    async fn read_live_workspace(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
    ) -> Result<Option<WorkspaceBindResponse>, WorkspaceServiceError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_LIVE_WORKSPACE_SQL)?
                    .query_row(
                        named_params! {
                            "@session_id": session_id.text().as_str(),
                            "@repo_mount_id": repo_mount_id.text().as_str(),
                        },
                        |row| {
                            Ok(WorkspaceBindResponse {
                                workspace_id: text_column(row, 0, |text| WorkspaceId::new(&text))?,
                                execution_mode: text_column(row, 1, closed_word)?,
                                state: text_column(row, 2, closed_word)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    /// The attached mount `repo_mount_id`. Refuses `repoMount.notFound` for a mount that does not
    /// exist or is not attached; fails as the read fails.
    pub(crate) async fn require_attached_mount(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<AttachedMount, WorkspaceServiceError> {
        let mount = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_attached_mount(connection, repo_mount_id)
            })
            .await?;
        mount.ok_or_else(|| RepoRefusal::MountNotFound { repo_mount_id }.into())
    }

    /// The workspace `workspace_id` with its mount's place, `None` when it does not exist. Fails as
    /// the read fails.
    pub(crate) async fn find_workspace_row(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceRow>, WorkspaceServiceError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_WORKSPACE_SQL)?
                    .query_row(
                        named_params! { "@workspace_id": workspace_id.text().as_str() },
                        workspace_row,
                    )
                    .optional()?)
            })
            .await
    }

    /// Write the transition, including its event unless it belongs to a
    /// workflow run or continues an open preparation. Propagate a failed
    /// append or write, including refusal of a guarded row count.
    pub(crate) async fn write_transition(
        &self,
        without_event: bool,
        linkage: SessionEventLinkage,
        emit: impl AsyncFnOnce(
            SessionEventLinkage,
        ) -> Result<EventLogAppendReceipt, SessionEventEmitError>,
    ) -> Result<(), SessionEventEmitError> {
        if !without_event {
            return emit(linkage).await.map(drop);
        }
        if linkage
            .cancel_before_queue
            .as_ref()
            .is_some_and(AppendCancellation::is_canceled)
        {
            return Err(SessionEventAppendError::Append(EventAppendError::Canceled).into());
        }
        self.writer
            .write(linkage.transactional_prelude)
            .await
            .map(drop)
            .map_err(row_write_failure)
    }

    /// [`WorkspaceService::find_workspace_row`], refusing `workspace.notFound` for none.
    pub(crate) async fn require_workspace_row(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceRow, WorkspaceServiceError> {
        self.find_workspace_row(workspace_id)
            .await?
            .ok_or_else(|| WorkspaceRefusal::NotFound { workspace_id }.into())
    }
}

impl From<WorkspaceRefusal> for WorkspaceServiceError {
    fn from(refusal: WorkspaceRefusal) -> Self {
        Self::Refused(refusal.into())
    }
}

impl From<RepoRefusal> for WorkspaceServiceError {
    fn from(refusal: RepoRefusal) -> Self {
        Self::Refused(refusal.into())
    }
}

impl From<WorkspaceServiceError> for HandlerError {
    /// A refusal is answered with its code; every other failure is a fault.
    fn from(error: WorkspaceServiceError) -> Self {
        match error {
            WorkspaceServiceError::Refused(refusal) => Self::Refused(refusal),
            fault @ (WorkspaceServiceError::Invariant(_)
            | WorkspaceServiceError::Read(_)
            | WorkspaceServiceError::Row(_)
            | WorkspaceServiceError::HealthProjection(_)
            | WorkspaceServiceError::Append(_)
            | WorkspaceServiceError::Folder(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// The linkage of an event whose one prelude statement writes its row.
pub(crate) fn prelude(statement: WriteStatement) -> SessionEventLinkage {
    SessionEventLinkage {
        transactional_prelude: vec![statement],
        ..SessionEventLinkage::default()
    }
}

/// The refusal of a mount whose folder holds another repository than the one attached there.
pub(crate) fn root_mismatch() -> RepoRefusal {
    RepoRefusal::RootResolutionFailed {
        reason: RepoMountRootResolutionReason::RootMismatch,
        detail: None,
    }
}

/// One workspace row, read by the columns [`SELECT_WORKSPACE_SQL`] selects, in its order.
pub(crate) fn workspace_row(row: &Row<'_>) -> rusqlite::Result<WorkspaceRow> {
    Ok(WorkspaceRow {
        id: text_column(row, 0, |text| WorkspaceId::new(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
        repo_mount_id: text_column(row, 2, |text| RepoMountId::new(&text))?,
        execution_mode: text_column(row, 3, closed_word)?,
        fs_root: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
        state: text_column(row, 5, closed_word)?,
        metadata: row.get(6)?,
        place: place_column(row, 7)?,
        is_run_owned: row.get(8)?,
    })
}

/// A workspace row write that failed, as the emit error a session's own transition fails with, so
/// a caller reads a refused row count alike either way.
pub(crate) fn row_write_failure(error: WriteError) -> SessionEventEmitError {
    SessionEventAppendError::from(EventAppendError::from(error)).into()
}

fn new_workspace_id() -> WorkspaceId {
    WorkspaceId::try_from(mint_uuid_v7()).expect("a minted UUID is a workspace id")
}

/// Reads the mount while attached. An invalid stored fact or a failed query fails the read.
pub(crate) fn read_attached_mount(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Option<AttachedMount>, WorkspaceServiceError> {
    Ok(connection
        .prepare_cached(&SELECT_ATTACHED_MOUNT_SQL)?
        .query_row(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| {
                Ok(AttachedMount {
                    id: text_column(row, 0, |text| RepoMountId::new(&text))?,
                    local_path: PathBuf::from(row.get::<_, String>(1)?),
                    canonical_root: PathBuf::from(row.get::<_, String>(2)?),
                    place: place_column(row, 3)?,
                    managed_session_id: optional_text_column(row, 4, |text| SessionId::new(&text))?,
                    common_folder_anchor: row.get::<_, Option<String>>(5)?.map(PathBuf::from),
                    lineage_id: text_column(row, 6, |text| RepoMountId::new(&text))?,
                    vcs_type: text_column(row, 7, closed_word)?,
                })
            },
        )
        .optional()?)
}

// The one path column a read selects, row by row.
/// The paths in the first column of `sql`'s rows. Fails when the rows cannot be read.
pub(crate) fn read_paths(
    connection: &Connection,
    sql: &str,
    params: &[(&str, &dyn rusqlite::ToSql)],
) -> rusqlite::Result<Vec<PathBuf>> {
    connection
        .prepare_cached(sql)?
        .query_map(params, |row| row.get::<_, String>(0).map(PathBuf::from))?
        .collect()
}

/// A stored root as the wire carries it; a root past the wire's cap fails with [`TextError`].
pub(crate) fn wire_path(path: &Path) -> Result<FilesystemPath, TextError> {
    FilesystemPath::new(path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests;
