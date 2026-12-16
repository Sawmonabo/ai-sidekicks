//! The `repo_mounts` table's attach, read and detach, and a chat's managed mount rows. An attached
//! mount belongs to the machine and serves one project: attach stamps the daemon's machine id and
//! the root's place, writes no workspace and appends no event. A managed mount is a chat's
//! workspace folder, written at that chat's create with the chat's hold on it, held by every chat
//! working in it, and deleted with its last holder; it also keeps the count of the files in it.
//!
//! - A repository is attached once per machine and place: its identity is its git common folder,
//!   kept on the mount as `metadata.commonDir` and compared inside the insert, with the active-root
//!   index as the backstop for one root; the read before it only refuses early.
//! - Attach resolves first and inserts second, so the project writer can write the project row and
//!   its mount in one write.
//! - Detach checks for running agents in the project, archives and flips the mount in one write,
//!   then appends `workspace.archived` events, so a crash leaves the rows durable and the events
//!   missing. A managed mount is never detached.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::folders::{
    RepoMountAttachRequest, RepoMountAttachResponse, RepoMountRootResolutionReason,
};
use sidekicks_contracts::repo::mount::{RepoMountHealth, RepoMountId, RepoMountState, VcsType};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_std::settle_all::SettleFailures;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError, sqlite_error_code};
use sidekicks_store::events::session::appender::SessionEventEmitError;

use crate::event_emitter::WorkspaceEventEmitter;
use crate::git::worktree::occupancy::MountOccupancyReader;
use crate::projector::{HealthProjectionError, RepoMountHealthRow};
use crate::repo::errors::{RepoRefusal, refuse_distribution};
use crate::repo::mount::attach_notice::ProjectAttachNotice;
use crate::repo::mount::health::{MountHealthProbeError, probe_repo_mount_health};
use crate::repo::root_resolver::{RepoRootResolver, vcs_type_of};
use crate::row_guards::{COMMON_DIR_METADATA_PATH, ROOT_COMMIT_METADATA_PATH};
use crate::schema::MountOrigin;
use crate::service::root_mismatch;

pub(crate) mod detach;
pub mod held_folders;

/// The statements the service's reads keep prepared on each read connection.
pub const REPO_MOUNT_SERVICE_STATEMENT_CAPACITY: usize = 6;

// An attached mount of a repository the machine has no active mount of in that place, compared by
// identity anchor inside the write; zero rows refuses it.
static INSERT_ATTACHED_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    let attached = <&'static str>::from(RepoMountState::Attached);
    let origin = <&'static str>::from(MountOrigin::Attached);
    format!(
        "INSERT INTO repo_mounts (
    id, machine_id, local_path, canonical_root, place, vcs_type, origin, project_id, lineage_id,
    state, attached_at, updated_at, metadata
  )
  SELECT @id, @machine_id, @local_path, @canonical_root, @place, @vcs_type, '{origin}',
         @project_id, @id, '{attached}', @now, @now,
         json_set('{{}}', '{COMMON_DIR_METADATA_PATH}', @common_dir,
                  '{ROOT_COMMIT_METADATA_PATH}', @root_commit)
   WHERE NOT EXISTS (
     SELECT 1 FROM repo_mounts
      WHERE machine_id = @machine_id
        AND coalesce(place, '') = coalesce(@place, '')
        AND state = '{attached}'
        AND json_extract(metadata, '{COMMON_DIR_METADATA_PATH}') = @common_dir)"
    )
});

// A chat's managed mount; the daemon chose its folder, so it carries no identity anchor.
static INSERT_MANAGED_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO repo_mounts (
    id, machine_id, local_path, canonical_root, place, vcs_type, origin, managed_session_id,
    lineage_id, state, attached_at, updated_at
  ) VALUES (
    @id, @machine_id, @canonical_root, @canonical_root, @place, '{}', '{}', @managed_session_id,
    @id, '{}', @now, @now
  )",
        <&'static str>::from(VcsType::Git),
        <&'static str>::from(MountOrigin::Managed),
        <&'static str>::from(RepoMountState::Attached),
    )
});

// The founding chat's hold on its managed mount, written in the mount's own insert.
const INSERT_FOUNDING_HOLD_SQL: &str =
    "INSERT INTO managed_folder_holds (repo_mount_id, session_id) VALUES (@id, @session_id)";

// A chat's hold on the managed folder a planning chat holds, written only while the planning chat
// holds that folder and is not marked for purge; zero rows refuses the write.
static INSERT_HANDED_OFF_HOLD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO managed_folder_holds (repo_mount_id, session_id)
  SELECT hold.repo_mount_id, @session_id
    FROM managed_folder_holds AS hold
    JOIN sessions AS planning ON planning.id = hold.session_id
   WHERE hold.repo_mount_id = @repo_mount_id AND hold.session_id = @planning_session_id
     AND planning.state <> '{}'",
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

// Every chat holding the managed folder made for a chat.
const SELECT_FOLDER_HOLDERS_SQL: &str = "SELECT hold.session_id
     FROM managed_folder_holds AS hold
     JOIN repo_mounts AS mount ON mount.id = hold.repo_mount_id
    WHERE mount.managed_session_id = @session_id
    ORDER BY hold.session_id";

// A chat's document count, written only when it moved, so an unchanged count changes no row.
const UPDATE_DOCUMENT_COUNT_SQL: &str = "UPDATE repo_mounts SET document_count = @count
    WHERE managed_session_id = @session_id AND document_count <> @count";

// The managed mount made for a chat, whose id names its folder.
const SELECT_MANAGED_MOUNT_ID_SQL: &str =
    "SELECT id FROM repo_mounts WHERE managed_session_id = @session_id";

// The workspaces on the managed mount.
const MANAGED_WORKSPACE_IDS_SQL: &str =
    "SELECT id FROM workspaces WHERE repo_mount_id = @repo_mount_id";

// Each row that names a workspace on the mount goes before it, and each workspace and hold before
// the mount, because every foreign key holds on DELETE too. A chat's run writes no run context, so
// none names a managed workspace.
static DELETE_MANAGED_MOUNT_SQL: LazyLock<[String; 4]> = LazyLock::new(|| {
    [
        format!("DELETE FROM branch_contexts WHERE workspace_id IN ({MANAGED_WORKSPACE_IDS_SQL})"),
        "DELETE FROM workspaces WHERE repo_mount_id = @repo_mount_id".to_owned(),
        "DELETE FROM managed_folder_holds WHERE repo_mount_id = @repo_mount_id".to_owned(),
        "DELETE FROM repo_mounts WHERE id = @repo_mount_id".to_owned(),
    ]
});

// Unscoped by state: a read must answer for a `detached` mount.
static SELECT_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, machine_id, local_path, canonical_root, place, vcs_type, origin, state,
          attached_at, json_extract(metadata, '{COMMON_DIR_METADATA_PATH}')
     FROM repo_mounts
    WHERE id = @repo_mount_id"
    )
});

// The machine's attached mount in the place at the root (the active-root index's predicate) or
// with the identity anchor, a mount at the root first.
static SELECT_ACTIVE_MOUNT_OF_REPOSITORY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, project_id
     FROM repo_mounts
    WHERE machine_id = @machine_id
      AND coalesce(place, '') = coalesce(@place, '')
      AND state = '{}'
      AND (canonical_root = @canonical_root
           OR json_extract(metadata, '{COMMON_DIR_METADATA_PATH}') = @common_dir)
    ORDER BY canonical_root = @canonical_root DESC, id ASC
    LIMIT 1",
        <&'static str>::from(RepoMountState::Attached)
    )
});

// The root of the managed folder a chat holds: the one made for it, or the one a plan handed it.
const SELECT_MANAGED_ROOT_SQL: &str = "SELECT mount.canonical_root
     FROM managed_folder_holds AS hold
     JOIN repo_mounts AS mount ON mount.id = hold.repo_mount_id
    WHERE hold.session_id = @session_id";

/// Why a mount call failed: a refusal the wire carries, or a failure of the store or of the
/// events a committed detach owed.
#[derive(Debug, thiserror::Error)]
pub enum RepoMountServiceError {
    /// The call was refused; nothing was written.
    #[error(transparent)]
    Refused(#[from] RepoRefusal),
    /// The mount table could not be read.
    #[error("the repo mount table could not be read")]
    Read(#[from] DatabaseReadError),
    /// A stored mount row could not be read into its typed facts: a corrupt row or an id the
    /// contracts refuse.
    #[error("a repo mount row could not be read")]
    Row(#[from] rusqlite::Error),
    /// The write was not kept.
    #[error("the repo mount write was not kept")]
    Write(#[from] WriteError),
    /// The health probe and the mount row did not belong together.
    #[error(transparent)]
    HealthProjection(#[from] HealthProjectionError),
    /// The root an attach holds against the retired-tree cleanup could not be resolved.
    #[error("the attached root could not be resolved")]
    Folder(#[source] io::Error),
    /// The detach committed, but appending a `workspace.archived` failed, so the log under-reports
    /// the archived rows; the rows are the truth and a rerun is a no-op.
    #[error(
        "repo mount {repo_mount_id} detached and archived its workspaces, but announcing them \
         failed; the rows are committed"
    )]
    DetachNotificationIncomplete {
        /// The detached mount.
        repo_mount_id: RepoMountId,
        /// Every append that failed.
        #[source]
        source: SettleFailures<SessionEventEmitError>,
    },
    /// The detach committed, but a workspace it archived could not be read into its typed facts,
    /// so none was announced; the rows are the truth and a rerun is a no-op.
    #[error(
        "repo mount {repo_mount_id} detached and archived its workspaces, but they could not be \
         read to announce them; the rows are committed"
    )]
    DetachArchivalsUnread {
        /// The detached mount.
        repo_mount_id: RepoMountId,
        /// Why a workspace row did not read.
        #[source]
        source: rusqlite::Error,
    },
}

/// A path resolved for attach and found unattached, which
/// [`RepoMountService::insert_attached_mount`] keeps; the repository may be attached between the
/// two calls, which the insert refuses then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RepoAttachTarget {
    /// The path as entered, kept as provenance.
    pub(crate) local_path: FilesystemPath,
    /// The resolved root, as the wire carries it and the row keeps it.
    pub(crate) canonical_root: FilesystemPath,
    /// The repository's resolved git common folder, the mount's identity anchor.
    pub(crate) common_folder: Option<PathBuf>,
    /// The first commit of the repository's history, which knows it after its folder moves;
    /// `None` while it has no commit.
    pub(crate) root_commit: Option<String>,
    /// Where the root is; `None` on macOS and Linux.
    pub(crate) place: Option<Place>,
}

/// A folder resolved the way attach resolves it, attaching nothing, which an attach then takes
/// with no second resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFolder {
    /// The resolved root.
    pub canonical_root: PathBuf,
    /// The top level, each link resolved, of the working tree the folder sits in.
    pub working_tree_root: PathBuf,
    /// The path as entered.
    local_path: FilesystemPath,
    /// The repository's resolved git common folder.
    common_folder: Option<PathBuf>,
}

impl ResolvedFolder {
    /// The common repository or plain folder whose attachment would create one project.
    pub fn repository_key(&self) -> &Path {
        self.common_folder
            .as_deref()
            .unwrap_or(&self.canonical_root)
    }
}

/// One mount's stored facts, in any state; the `repoMount.read` reply adds a fresh health
/// verdict, the folder's origin, its project's name and the sessions using it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RepoMountRow {
    /// The mount.
    pub(crate) id: RepoMountId,
    /// The machine whose daemon attached it.
    pub(crate) machine_id: MachineId,
    /// The path as entered.
    pub(crate) local_path: FilesystemPath,
    /// The resolved root, as stored; the health probe compares it byte for byte.
    pub(crate) canonical_root: PathBuf,
    /// Where the root is; `None` on macOS and Linux.
    pub(crate) place: Option<Place>,
    /// Its version-control system.
    pub(crate) vcs_type: VcsType,
    /// Where it came from.
    pub(crate) origin: MountOrigin,
    /// Its state.
    pub(crate) state: RepoMountState,
    /// When it was attached.
    pub(crate) attached_at: WireInstant,
    /// The git common folder recorded at attach; `None` on a managed mount.
    pub(crate) common_folder_anchor: Option<PathBuf>,
}

/// One mount's stored facts with a freshly probed health verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RepoMountRecord {
    /// The stored facts.
    pub(crate) row: RepoMountRow,
    /// Its health, probed for this read.
    pub(crate) health: RepoMountHealth,
}

// The machine's attached mount holding a repository.
struct ActiveMount {
    id: RepoMountId,
    project_id: Option<ProjectId>,
}

/// A stored machine id outside the id's length bounds.
#[derive(Debug, thiserror::Error)]
#[error("the stored machine id is outside its length bounds")]
pub(crate) struct StoredMachineIdInvalid;

/// Owns the `repo_mounts` table's attach, read and detach. The detach also archives the mount's
/// `workspaces` rows and a managed mount's deletion deletes them, because each must share one
/// write with the mount row it follows.
pub struct RepoMountService {
    writer: Arc<DatabaseWriter>,
    reads: Arc<DatabaseReadPool>,
    events: Arc<WorkspaceEventEmitter>,
    resolver: RepoRootResolver,
    machine_id: MachineId,
    occupancy: MountOccupancyReader,
    // Raised once a project's mount is attached, detached or replaced.
    attach_notice: Arc<ProjectAttachNotice>,
    /// Where a test holds a detach between its row read and its write.
    #[cfg(test)]
    pub(crate) detach_pause: PausePoint,
    /// Where a test holds a detach the running check refused, before it reads the running session.
    #[cfg(test)]
    pub(crate) running_read_pause: PausePoint,
}

impl RepoMountService {
    /// The mounts of `machine_id`'s daemon, written through `writer`, read through `reads`, roots
    /// resolved by `resolver`, a detach's archivals appended through `events` and each attach held
    /// against the retired-tree cleanup through the daemon's `occupancy` reader.
    pub fn new(
        writer: Arc<DatabaseWriter>,
        reads: Arc<DatabaseReadPool>,
        events: Arc<WorkspaceEventEmitter>,
        resolver: RepoRootResolver,
        machine_id: MachineId,
        occupancy: MountOccupancyReader,
    ) -> Self {
        Self {
            writer,
            reads,
            events,
            resolver,
            machine_id,
            occupancy,
            attach_notice: Arc::default(),
            #[cfg(test)]
            detach_pause: PausePoint::default(),
            #[cfg(test)]
            running_read_pause: PausePoint::default(),
        }
    }

    /// The mounts of a daemon over the test `database`, roots resolved by `resolver`.
    #[cfg(test)]
    pub(crate) async fn for_test(
        database: &sidekicks_store::database::writer::test_file::TestDatabase,
        resolver: RepoRootResolver,
    ) -> Arc<Self> {
        use sidekicks_store::database::writer::DatabaseWriterOptions;
        use sidekicks_store::events::log_service::{
            EVENT_LOG_STATEMENT_CAPACITY, EventLogService, EventLogServiceDependencies,
        };
        use sidekicks_store::events::session::followers::SessionEventFollowers;

        let writer = Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens the test database"),
        );
        let reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            EVENT_LOG_STATEMENT_CAPACITY + REPO_MOUNT_SERVICE_STATEMENT_CAPACITY,
        ));
        let event_log = Arc::new(EventLogService::new(EventLogServiceDependencies {
            writer: Arc::clone(&writer),
            pool: Arc::clone(&reads),
            followers: Arc::new(SessionEventFollowers::default()),
            projection_statements: None,
            refuse_session_write: None,
            read_damaged_from_sequence: None,
        }));
        Arc::new(Self::new(
            writer,
            Arc::clone(&reads),
            Arc::new(WorkspaceEventEmitter::new(event_log)),
            resolver,
            MachineId::new("machine".to_owned()).expect("the id is short"),
            MountOccupancyReader::new(reads),
        ))
    }

    /// The attach target of `resolved`, once the machine has no active mount of its repository,
    /// writing nothing. Refuses a root that resolved past the wire's path cap
    /// (`repoMount.rootResolutionFailed`, `pathTooLong`), `repoMount.alreadyAttached` naming
    /// the mount that holds the repository, and a first-commit read git cannot answer as the
    /// resolver refuses it.
    pub(crate) async fn attach_target_of(
        &self,
        resolved: &ResolvedFolder,
    ) -> Result<RepoAttachTarget, RepoMountServiceError> {
        let canonical_root = wire_root(&resolved.canonical_root)?;
        let place = None;
        if let Some(holder) = self
            .find_active_mount_of_repository(
                &resolved.canonical_root,
                resolved.common_folder.as_deref(),
                place.clone(),
            )
            .await?
        {
            return Err(already_attached(&holder).into());
        }
        let root_commit = if resolved.common_folder.is_some() {
            self.resolver
                .read_root_commit(place.as_ref(), &resolved.canonical_root)
                .await?
        } else {
            None
        };
        Ok(RepoAttachTarget {
            local_path: resolved.local_path.clone(),
            canonical_root,
            common_folder: resolved.common_folder.clone(),
            root_commit,
            place,
        })
    }

    /// The notice raised each time a project's mount is attached, detached or replaced.
    pub fn attach_notice(&self) -> &Arc<ProjectAttachNotice> {
        &self.attach_notice
    }

    /// Keeps a resolved target as the mount of `project_id`, in one write after
    /// `project_statements` (the project row a new project needs, written with its mount or not
    /// at all), then raises [`Self::attach_notice`]. Refuses `repoMount.alreadyAttached`
    /// when the repository was attached since it was resolved, and, once it waited for the
    /// retired-tree cleanup to delete a folder holding the root, as the resolver refuses the root
    /// or `repoMount.rootResolutionFailed` (`rootMismatch`) when it no longer resolves to the
    /// target; fails with `Folder` when the root cannot be resolved for its hold, and with the
    /// write's failure otherwise.
    pub(crate) async fn insert_attached_mount(
        &self,
        target: &RepoAttachTarget,
        project_id: ProjectId,
        project_statements: Vec<WriteStatement>,
    ) -> Result<RepoMountAttachResponse, RepoMountServiceError> {
        // Held until the write commits, so the cleanup never deletes the root under the mount.
        let written = self
            .occupancy
            .hold_folder_for_write(Path::new(target.canonical_root.as_str()))
            .await
            .map_err(RepoMountServiceError::Folder)?;
        // A root the cleanup deleted meanwhile is resolved again, as the attach first resolved it.
        if written.has_waited {
            let resolution = self
                .resolver
                .resolve_project_root(Path::new(target.local_path.as_str()))
                .await?;
            if resolution.canonical_root != Path::new(target.canonical_root.as_str())
                || resolution.common_folder != target.common_folder
            {
                return Err(root_mismatch().into());
            }
        }
        let repo_mount_id = new_repo_mount_id();
        let vcs_type = vcs_type_of(target.common_folder.as_deref());
        let insert_index = project_statements.len();
        let mut statements = project_statements;
        statements.push(WriteStatement {
            sql: Cow::Borrowed(INSERT_ATTACHED_MOUNT_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", repo_mount_id.text().as_str()),
                text_binding("@machine_id", self.machine_id.as_str()),
                text_binding("@local_path", target.local_path.as_str()),
                text_binding("@canonical_root", target.canonical_root.as_str()),
                (Cow::Borrowed("@place"), place_value(target.place.as_ref())),
                text_binding("@vcs_type", <&'static str>::from(vcs_type)),
                text_binding("@project_id", project_id.text().as_str()),
                nullable_text_binding(
                    "@common_dir",
                    target.common_folder.as_deref().map(stored_path).as_deref(),
                ),
                nullable_text_binding("@root_commit", target.root_commit.as_deref()),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: Some(1),
        });
        if let Err(error) = self.writer.write(statements).await {
            return Err(self
                .refusal_of_insert(
                    error,
                    Path::new(target.canonical_root.as_str()),
                    target.common_folder.as_deref(),
                    target.place.as_ref(),
                    insert_index,
                )
                .await);
        }
        self.attach_notice.raise();
        Ok(RepoMountAttachResponse {
            repo_mount_id,
            state: RepoMountState::Attached,
            vcs_type,
            canonical_root: target.canonical_root.clone(),
            place: target.place.clone(),
        })
    }

    /// The folder at `request`'s path resolved the way attach resolves it, attaching nothing and
    /// reading no mount: its canonical root and its working tree. Refuses a path the resolver
    /// refuses, and a WSL place (`repoMount.distributionNotFound`, no distribution being reachable
    /// here).
    pub async fn resolve_folder(
        &self,
        request: &RepoMountAttachRequest,
    ) -> Result<ResolvedFolder, RepoMountServiceError> {
        refuse_distribution(request.place.as_ref())?;
        let resolution = self
            .resolver
            .resolve_project_root(Path::new(request.local_path.as_str()))
            .await?;
        Ok(ResolvedFolder {
            canonical_root: resolution.canonical_root,
            working_tree_root: resolution.working_tree_root,
            local_path: request.local_path.clone(),
            common_folder: resolution.common_folder,
        })
    }

    /// The folder of the managed workspace the chat holds, made for it or handed to it by a plan,
    /// or `None` when the session holds none. Fails as the read fails.
    pub async fn read_managed_root(
        &self,
        session_id: SessionId,
    ) -> Result<Option<PathBuf>, RepoMountServiceError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_MANAGED_ROOT_SQL)?
                    .query_row(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .map(PathBuf::from))
            })
            .await
    }

    /// Registers a chat's workspace folder `canonical_root` in `place` as its managed mount, with
    /// the chat's hold on it in the same write, before the folder exists: the daemon chose the
    /// root, so nothing is resolved. Refuses
    /// `repoMount.alreadyAttached` when the root, which the session id names, is already
    /// attached; fails with the write's failure otherwise.
    pub(crate) async fn attach_managed(
        &self,
        session_id: SessionId,
        canonical_root: &Path,
        place: Option<&Place>,
    ) -> Result<RepoMountId, RepoMountServiceError> {
        let repo_mount_id = new_repo_mount_id();
        let mount = WriteStatement {
            sql: Cow::Borrowed(INSERT_MANAGED_MOUNT_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", repo_mount_id.text().as_str()),
                text_binding("@machine_id", self.machine_id.as_str()),
                text_binding("@canonical_root", &stored_path(canonical_root)),
                (Cow::Borrowed("@place"), place_value(place)),
                text_binding("@managed_session_id", session_id.text().as_str()),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: None,
        };
        let founding_hold = WriteStatement {
            sql: Cow::Borrowed(INSERT_FOUNDING_HOLD_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", repo_mount_id.text().as_str()),
                text_binding("@session_id", session_id.text().as_str()),
            ]),
            expected_row_count: Some(1),
        };
        if let Err(error) = self.writer.write(vec![mount, founding_hold]).await {
            return Err(self
                .refusal_of_insert(error, canonical_root, None, place, 0)
                .await);
        }
        Ok(repo_mount_id)
    }

    /// Deletes the managed mount row `repo_mount_id` and every row on it, its holds included, in
    /// one write. A mount already gone matches nothing, so a repeat is safe. Fails with the write's
    /// failure.
    pub(crate) async fn delete_managed(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<(), RepoMountServiceError> {
        self.writer
            .write(managed_mount_deletion_statements(repo_mount_id))
            .await?;
        Ok(())
    }

    /// The managed mount made for the chat, `None` when it has none. Fails with the read's failure.
    pub(crate) async fn read_managed_mount_id(
        &self,
        session_id: SessionId,
    ) -> Result<Option<RepoMountId>, RepoMountServiceError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_MANAGED_MOUNT_ID_SQL)?
                    .query_row(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| text_column(row, 0, |text| RepoMountId::new(&text)),
                    )
                    .optional()?)
            })
            .await
    }

    /// Stores `count` as the files in the workspace folder made for the chat; answers every chat
    /// holding the folder once the stored count moved, and none when it did not or the session has
    /// no managed mount. Fails with the write's or the read's failure.
    pub(crate) async fn record_document_count(
        &self,
        session_id: SessionId,
        count: u64,
    ) -> Result<Vec<SessionId>, RepoMountServiceError> {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        let results = self
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(UPDATE_DOCUMENT_COUNT_SQL),
                bindings: StatementBindings::Named(vec![
                    (
                        Cow::Borrowed("@count"),
                        rusqlite::types::Value::Integer(count),
                    ),
                    text_binding("@session_id", session_id.text().as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        if results.first().is_none_or(|result| result.row_count == 0) {
            return Ok(Vec::new());
        }
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_FOLDER_HOLDERS_SQL)?
                    .query_map(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| text_column(row, 0, |text| SessionId::new(&text)),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    /// One mount's stored facts, in any state. Refuses `repoMount.notFound`; fails as the read
    /// fails, and with [`RepoMountServiceError::Row`] for a row the contracts refuse.
    pub(crate) async fn read_row(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<RepoMountRow, RepoMountServiceError> {
        let row = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_mount_row(connection, repo_mount_id)
            })
            .await?;
        row.ok_or_else(|| RepoRefusal::MountNotFound { repo_mount_id }.into())
    }

    /// One mount's facts, in any state, with a freshly probed health verdict, `unreachable` when
    /// the root or git gives no answer in time. Refuses `repoMount.notFound`, and
    /// `repoMount.rootResolutionFailed` (`vcsError`) when git cannot answer for the root otherwise;
    /// fails as [`RepoMountService::read_row`] does.
    pub(crate) async fn read(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<RepoMountRecord, RepoMountServiceError> {
        let row = self.read_row(repo_mount_id).await?;
        let health_row = RepoMountHealthRow {
            canonical_root: &row.canonical_root,
            place: row.place.as_ref(),
            common_dir_anchor: row.common_folder_anchor.as_deref(),
        };
        let health = match probe_repo_mount_health(&self.resolver, &health_row).await {
            Ok(health) => health,
            Err(MountHealthProbeError::GitUnanswered(refusal)) => return Err(refusal.into()),
            Err(MountHealthProbeError::Projection(error)) => return Err(error.into()),
        };
        Ok(RepoMountRecord { row, health })
    }

    // The machine's attached mount in `place` at `canonical_root` or with the anchor
    // `common_folder`, the root's first.
    async fn find_active_mount_of_repository(
        &self,
        canonical_root: &Path,
        common_folder: Option<&Path>,
        place: Option<Place>,
    ) -> Result<Option<ActiveMount>, RepoMountServiceError> {
        let machine_id = self.machine_id.clone();
        let canonical_root = stored_path(canonical_root);
        let common_dir = common_folder.map(stored_path);
        self.reads
            .read(ReadLength::Short, move |connection| {
                read_active_mount(
                    connection,
                    &machine_id,
                    place.as_ref(),
                    &canonical_root,
                    common_dir.as_deref(),
                )
            })
            .await
    }

    // A refused or constraint-failed mount insert as `repoMount.alreadyAttached` when an active
    // mount of the repository explains it; anything else is the write's own failure, since the
    // caller must not be sent to detach a mount that does not exist. The failed write is undone
    // whole, so the read sees the rows as they were.
    async fn refusal_of_insert(
        &self,
        error: WriteError,
        canonical_root: &Path,
        common_folder: Option<&Path>,
        place: Option<&Place>,
        insert_index: usize,
    ) -> RepoMountServiceError {
        let is_insert_refusal = error.refused_statement_index() == Some(insert_index)
            || sqlite_error_code(&error) == Some(rusqlite::ErrorCode::ConstraintViolation);
        if !is_insert_refusal {
            return error.into();
        }
        match self
            .find_active_mount_of_repository(canonical_root, common_folder, place.cloned())
            .await
        {
            Ok(Some(holder)) => already_attached(&holder).into(),
            Ok(None) => error.into(),
            Err(lookup_failure) => {
                tracing::warn!(
                    error = &lookup_failure as &(dyn std::error::Error + 'static),
                    "the holder of a refused mount insert could not be read"
                );
                error.into()
            }
        }
    }
}

/// The statements that delete the managed mount row `repo_mount_id` with every workspace and hold
/// on it and the branch rows naming those workspaces, in foreign-key order; a mount already gone
/// matches nothing. They go in one write, alone or inside the purge's.
pub fn managed_mount_deletion_statements(repo_mount_id: RepoMountId) -> Vec<WriteStatement> {
    DELETE_MANAGED_MOUNT_SQL
        .iter()
        .map(|sql| WriteStatement {
            sql: Cow::Owned(sql.clone()),
            bindings: StatementBindings::Named(vec![text_binding(
                "@repo_mount_id",
                repo_mount_id.text().as_str(),
            )]),
            expected_row_count: None,
        })
        .collect()
}

/// The statement that gives `session_id` a hold on the managed folder `repo_mount_id`, which the
/// planning chat `planning_session_id` holds, for the chat a plan hands off to in that folder. It
/// writes nothing, refusing its write, when the planning chat does not hold the folder or is marked
/// for purge.
pub fn managed_folder_hold_statement(
    repo_mount_id: RepoMountId,
    planning_session_id: SessionId,
    session_id: SessionId,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(INSERT_HANDED_OFF_HOLD_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
            text_binding("@planning_session_id", planning_session_id.text().as_str()),
            text_binding("@session_id", session_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// A resolved root as the wire carries it. Refuses `repoMount.rootResolutionFailed` with reason
/// `pathTooLong` for one past the wire's path cap.
pub(crate) fn wire_root(root: &Path) -> Result<FilesystemPath, RepoRefusal> {
    // A link or junction can resolve to a longer path than the one entered; a resolved path holds
    // no NUL, so passing the cap is the one way it is refused.
    FilesystemPath::new(stored_path(root)).map_err(|_over_cap| RepoRefusal::RootResolutionFailed {
        reason: RepoMountRootResolutionReason::PathTooLong,
        detail: None,
    })
}

/// A freshly minted repository mount id.
pub(crate) fn new_repo_mount_id() -> RepoMountId {
    RepoMountId::try_from(mint_uuid_v7()).expect("a minted UUID is a repo mount id")
}

fn already_attached(holder: &ActiveMount) -> RepoRefusal {
    RepoRefusal::AlreadyAttached {
        conflicting_repo_mount_id: holder.id,
        conflicting_project_id: holder.project_id,
    }
}

// A path as its TEXT column holds it, the form every other path column keeps.
fn stored_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn read_mount_row(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Option<RepoMountRow>, RepoMountServiceError> {
    Ok(connection
        .prepare_cached(&SELECT_MOUNT_SQL)?
        .query_row(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| {
                Ok(RepoMountRow {
                    id: text_column(row, 0, |text| RepoMountId::new(&text))?,
                    machine_id: text_column(row, 1, |text| {
                        MachineId::new(text).ok_or(StoredMachineIdInvalid)
                    })?,
                    local_path: text_column(row, 2, FilesystemPath::new)?,
                    canonical_root: PathBuf::from(row.get::<_, String>(3)?),
                    place: place_column(row, 4)?,
                    vcs_type: text_column(row, 5, closed_word)?,
                    origin: text_column(row, 6, closed_word)?,
                    state: text_column(row, 7, closed_word)?,
                    attached_at: text_column(row, 8, WireInstant::try_from)?,
                    common_folder_anchor: row.get::<_, Option<String>>(9)?.map(PathBuf::from),
                })
            },
        )
        .optional()?)
}

fn read_active_mount(
    connection: &Connection,
    machine_id: &MachineId,
    place: Option<&Place>,
    canonical_root: &str,
    common_dir: Option<&str>,
) -> Result<Option<ActiveMount>, RepoMountServiceError> {
    Ok(connection
        .prepare_cached(&SELECT_ACTIVE_MOUNT_OF_REPOSITORY_SQL)?
        .query_row(
            named_params! {
                "@machine_id": machine_id.as_str(),
                "@place": place_value(place),
                "@canonical_root": canonical_root,
                "@common_dir": common_dir,
            },
            |row| {
                Ok(ActiveMount {
                    id: text_column(row, 0, |text| RepoMountId::new(&text))?,
                    project_id: optional_text_column(row, 1, |text| ProjectId::new(&text))?,
                })
            },
        )
        .optional()?)
}

#[cfg(test)]
mod tests;
