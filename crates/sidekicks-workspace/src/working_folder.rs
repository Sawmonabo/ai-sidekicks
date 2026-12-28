//! A session's working folder: the root of its newest workspace in a state that carries a live
//! root, and the repository it belongs to while its mount is attached. The `@` file search lists
//! it, every shell of the session starts in it, taking its project's own environment rows, and the
//! worktree watch watches it.

use std::path::PathBuf;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{
    RepoMountId, RepoMountState, VcsType, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use strum::VariantArray;

use crate::projector::is_probe_bearing;
use crate::row_guards::{
    CHECKOUT_ROOT_METADATA_PATH, CHECKOUT_TREE_METADATA_PATH, COMMON_DIR_METADATA_PATH,
};

/// The own environment rows of the project a mount serves.
const PROJECT_ENVIRONMENT_ROWS_SQL: &str = "SELECT project.environment_rows
    FROM repo_mounts AS mount
    JOIN projects AS project ON project.id = mount.project_id
   WHERE mount.id = ?";

// The session's shape, the root of its newest workspace of its own whose state carries a live root,
// the session's place, and that workspace's mount and its lineage while it is attached.
// A recorded chat mount selects only the managed folder this session still holds.
static WORKING_FOLDER_SQL: LazyLock<String> = LazyLock::new(|| {
    let probe_bearing_states = sql_list_of(
        WorkspaceState::VARIANTS
            .iter()
            .copied()
            .filter(|&state| is_probe_bearing(state))
            .map(<&'static str>::from),
    );
    let attached = <&'static str>::from(RepoMountState::Attached);
    let project = <&'static str>::from(crate::schema::MountOrigin::Attached);
    format!(
        "SELECT sessions.shape, workspace.fs_root, sessions.place,
         mount.id, mount.canonical_root, mount.managed_session_id, mount.lineage_id, mount.vcs_type,
         json_extract(workspace.metadata, '{CHECKOUT_ROOT_METADATA_PATH}'),
         workspace.id, workspace.updated_at,
         json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}'),
         json_extract(workspace.metadata, '{CHECKOUT_TREE_METADATA_PATH}'),
         CASE WHEN mount.origin='{project}' AND mount.place IS sessions.place THEN mount.project_id END
    FROM sessions
    LEFT JOIN workspaces AS workspace
      ON workspace.id = (SELECT id FROM workspaces
                          WHERE session_id = sessions.id AND fs_root IS NOT NULL
                            AND state IN ({probe_bearing_states})
                            AND (?2 IS NULL OR repo_mount_id = ?2)
                            AND workflow_run_id IS NULL
                          ORDER BY created_at DESC, id DESC
                          LIMIT 1)
    LEFT JOIN repo_mounts AS mount
      ON mount.id = workspace.repo_mount_id AND mount.state = '{attached}'
   WHERE sessions.id = ?1
     AND (?2 IS NULL OR (mount.managed_session_id IS NOT NULL AND mount.place IS sessions.place
       AND EXISTS (SELECT 1 FROM current_managed_folders AS holder
                   WHERE holder.session_id = sessions.id AND holder.repo_mount_id = mount.id)))"
    )
});

/// A session's shape, its working folder, `None` while no workspace root is in place, and the
/// place the folder is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionWorkingFolder {
    /// What the session is bound to.
    pub shape: SessionShape,
    /// The root its shells start in and its file search lists.
    pub working_folder: Option<PathBuf>,
    /// Where the session works: `None` on macOS and Linux, Windows itself or a WSL 2
    /// distribution on Windows, so every git call on the folder runs there.
    pub place: Option<Place>,
    /// The repository the folder belongs to, `None` while no folder is in place or its mount is
    /// no longer attached.
    pub repository: Option<WorkingFolderRepository>,
}

/// The attached repository mount a session's working folder belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingFolderRepository {
    /// The session workspace that supplied the working folder.
    pub workspace_id: WorkspaceId,
    /// The stored revision. Moving the workspace can preserve its id.
    pub workspace_updated_at: WireInstant,
    /// The mount.
    pub repo_mount_id: RepoMountId,
    /// The project attached to this mount, absent for a managed chat folder.
    pub project_id: Option<sidekicks_contracts::project::ProjectId>,
    /// The repository's own checkout, resolved at attach.
    pub repository_root: PathBuf,
    /// The stable managed folder key used by the workspace watch. Chats can share a mount.
    pub managed_session_id: Option<SessionId>,
    /// The mount's lineage, which the folder's capture folder is named for.
    pub lineage_id: RepoMountId,
    /// Whether Git owns this folder or it is a plain project.
    pub vcs_type: VcsType,
    /// The top of this workspace's own checkout, including a linked worktree.
    pub checkout_root: Option<PathBuf>,
    /// The registered shared Git directory, absent on plain projects.
    pub(crate) common: Option<PathBuf>,
    /// The original owner of an attached or service-created worktree.
    pub(crate) checkout_tree: Option<WorktreeId>,
}

impl WorkingFolderRepository {
    /// Only managed mounts have a managed folder key.
    pub fn is_project(&self) -> bool {
        self.managed_session_id.is_none()
    }

    /// Watch Git at the checkout top, where branch changes and registered
    /// moves are observed. Shells and searches keep their execution folder.
    pub fn watch_folder(&self, folder: PathBuf) -> PathBuf {
        if self.vcs_type == VcsType::Git {
            self.checkout_root.clone().unwrap_or(folder)
        } else {
            folder
        }
    }

    /// The session's own checkout, falling back to the mount for an in-place workspace.
    pub fn checkout(&self) -> &std::path::Path {
        self.checkout_root
            .as_deref()
            .unwrap_or(&self.repository_root)
    }
}

/// Why a session's working folder could not be read.
#[derive(Debug, thiserror::Error)]
pub enum WorkingFolderReadError {
    /// The session is not one this daemon holds (`session.notFound`).
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The read failed, or the stored shape names no shape.
    #[error("the read of a session's working folder failed")]
    Database(#[from] rusqlite::Error),
}

/// Reads the working folder of `session_id` on `reader`. Fails with
/// [`WorkingFolderReadError::Refused`] (`session.notFound`) for a session this daemon holds no row
/// for, and with [`WorkingFolderReadError::Database`] when the read fails.
pub fn read_working_folder(
    reader: &Connection,
    session_id: &SessionId,
) -> Result<SessionWorkingFolder, WorkingFolderReadError> {
    read_folder(reader, session_id, None)
        .optional()?
        .ok_or_else(|| session_not_found(session_id).into())
}

/// Read the chat folder a run recorded, even after conversion to a project. Fails
/// if this session no longer holds the named managed mount or its root is unavailable.
pub fn read_held_chat_folder(
    reader: &Connection,
    session_id: &SessionId,
    mount: RepoMountId,
) -> rusqlite::Result<SessionWorkingFolder> {
    let mut folder = read_folder(reader, session_id, Some(mount))?;
    // The held folder retains the scope it had before conversion.
    folder.shape = SessionShape::Chat;
    Ok(folder)
}

fn read_folder(
    reader: &Connection,
    session_id: &SessionId,
    chat_mount: Option<RepoMountId>,
) -> rusqlite::Result<SessionWorkingFolder> {
    let chat_mount = chat_mount.map(|mount| mount.text());
    reader
        .prepare_cached(WORKING_FOLDER_SQL.as_str())?
        .query_row(
            (
                session_id.text().as_str(),
                chat_mount.as_ref().map(UuidText::as_str),
            ),
            |row| {
                Ok(SessionWorkingFolder {
                    shape: text_column(row, 0, closed_word)?,
                    working_folder: row.get::<_, Option<String>>(1)?.map(PathBuf::from),
                    place: place_column(row, 2)?,
                    repository: match optional_text_column(row, 3, |text| RepoMountId::new(&text))?
                    {
                        Some(repo_mount_id) => Some(WorkingFolderRepository {
                            repo_mount_id,
                            project_id: optional_text_column(row, 13, |text| {
                                sidekicks_contracts::project::ProjectId::new(&text)
                            })?,
                            repository_root: PathBuf::from(row.get::<_, String>(4)?),
                            managed_session_id: optional_text_column(row, 5, |text| {
                                SessionId::new(&text)
                            })?,
                            lineage_id: text_column(row, 6, |text| RepoMountId::new(&text))?,
                            vcs_type: text_column(row, 7, closed_word)?,
                            checkout_root: row.get::<_, Option<String>>(8)?.map(PathBuf::from),
                            workspace_id: text_column(row, 9, |text| WorkspaceId::new(&text))?,
                            workspace_updated_at: text_column(row, 10, WireInstant::try_from)?,
                            common: row.get::<_, Option<String>>(11)?.map(PathBuf::from),
                            checkout_tree: optional_text_column(row, 12, |text| {
                                WorktreeId::new(&text)
                            })?,
                        }),
                        None => None,
                    },
                })
            },
        )
}

/// Why a project's environment rows could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ProjectEnvironmentReadError {
    /// The attached project folder's mount, or the project it serves, has no row.
    #[error("the project of an attached mount has no row")]
    ProjectMissing,
    /// The read failed, or the stored rows do not read as environment rows.
    #[error("the project's environment rows could not be read")]
    Database(#[from] rusqlite::Error),
}

/// The environment rows of the project `folder`'s repository belongs to, read on `reader`; none
/// for a folder outside a project. Fails with [`ProjectEnvironmentReadError::ProjectMissing`] when
/// the project folder's mount or its project has no row, and with
/// [`ProjectEnvironmentReadError::Database`] when the read fails.
pub fn read_project_environment_rows(
    reader: &Connection,
    folder: &SessionWorkingFolder,
) -> Result<Vec<EnvironmentRow>, ProjectEnvironmentReadError> {
    let Some(repository) = folder
        .repository
        .as_ref()
        .filter(|repository| repository.is_project())
    else {
        return Ok(Vec::new());
    };
    read_mount_environment_rows(reader, repository.repo_mount_id)
}

/// The environment rows of the project mount `repo_mount_id` serves, read on `reader`. Fails with
/// [`ProjectEnvironmentReadError::ProjectMissing`] when the mount or its project has no row, and
/// with [`ProjectEnvironmentReadError::Database`] when the read fails.
pub fn read_mount_environment_rows(
    reader: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Vec<EnvironmentRow>, ProjectEnvironmentReadError> {
    reader
        .prepare_cached(PROJECT_ENVIRONMENT_ROWS_SQL)?
        .query_row([repo_mount_id.text().as_str()], |row| {
            text_column(row, 0, |text| {
                serde_json::from_str::<Vec<EnvironmentRow>>(&text)
            })
        })
        .optional()?
        .ok_or(ProjectEnvironmentReadError::ProjectMissing)
}
