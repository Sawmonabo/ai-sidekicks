//! The switcher's list: a project's own checkout and every tree git lists for its repository but
//! one a rebuild cut short left half made, each with its base, its distance from its upstream, its
//! removal risks and the sessions standing in it, from one read so no row shows
//! a tree free that another read calls occupied. A tree this daemon made carries its record; one
//! the person made carries none. A record git no longer lists (a tree that failed before git made
//! it) still has its row, with no figures to read.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, VcsType};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_contracts::worktree::lifecycle::{
    NewWorktreeSuggestion, RepoRootStatus, WorktreeId, WorktreeRemovalRisks, WorktreeState,
    WorktreeStatusReadRequest, WorktreeStatusReadResponse,
};
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::processor_bound::map_with_processor_bound;
use sidekicks_std::settle_all::SettleFailures;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};

use crate::folder::canonical_path::folder_key;
use crate::git::process::{GitError, GitRunner, read_git_common_folder};
use crate::git::worktree::fetch::read_counts_as_of;
use crate::git::worktree::occupancy::{MountOccupancy, MountOccupancyReader, OccupancyReadError};
use crate::git::worktree::projector::{
    WorktreeRecordRow, WorktreeStatusProjectionError, WorktreeStatusReading, WorktreeStatusRow,
    project_worktree_status_read,
};
use crate::git::worktree::reads::{
    LinkedTreeRecordError, ListedWorktree, commit_count, read_branch_figures,
    read_listed_worktrees, tree_name_of,
};
use crate::git::worktree::risks::{RemovalRiskReadError, read_removal_risks};
use crate::git::worktree::rows::{is_standing, reserved_tree_roots};
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};
use crate::git::worktree::uncommitted::has_uncommitted_work;
use crate::repo::errors::RepoRefusal;
use crate::row_guards::COMMON_DIR_METADATA_PATH;
use crate::trust_envelope::same_location;

static SELECT_PROJECT_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, canonical_root, place, json_extract(metadata, '{COMMON_DIR_METADATA_PATH}')
           FROM repo_mounts
          WHERE project_id = ? AND state = '{}' AND vcs_type = '{}'",
        <&'static str>::from(RepoMountState::Attached),
        <&'static str>::from(VcsType::Git)
    )
});

// The base is the one the tree's first branch context recorded when the tree was prepared.
static SELECT_WORKTREE_RECORDS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT wt.id, wt.repo_mount_id, wt.created_by_session_id, wt.created_by_run_id, wt.state,
       wt.created_at, wt.updated_at,
       COALESCE((SELECT bc.base_branch FROM branch_contexts AS bc
         WHERE bc.worktree_id = wt.id
         ORDER BY bc.created_at
         LIMIT 1), wt.base_ref),
       wt.branch_name, wt.fs_root, wt.git_registration
  FROM worktrees AS wt
 WHERE wt.repo_mount_id = ? AND wt.state <> '{}'
 ORDER BY wt.created_at, wt.id",
        <&'static str>::from(WorktreeState::Retired)
    )
});

/// The distinct statements the status read keeps prepared on each read connection.
pub const WORKTREE_STATUS_READER_STATEMENT_CAPACITY: usize = 5;

const SELECT_SESSION_EXISTS_SQL: &str = "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = ?)";

/// The one daemon function that names and creates a tree, answering what the new-worktree form
/// opens with for a session of the project.
pub trait NewWorktreeSuggestionSource: Send + Sync {
    /// The suggestion for `session_id` on `repo_mount_id`. Fails with the naming's failure.
    fn suggest_new_worktree<'a>(
        &'a self,
        repo_mount_id: &'a RepoMountId,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<NewWorktreeSuggestion, Box<dyn Error + Send + Sync>>>;
}

/// Why a project's trees could not be read; no message names a path.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeStatusReadError {
    /// The project has no attached repository.
    #[error("project {project_id} has no attached repository to read")]
    NoAttachedRepository {
        /// The project asked for.
        project_id: ProjectId,
    },
    /// The session the read is asked for holds no row.
    #[error("session {session_id} holds no row to suggest a worktree for")]
    UnknownSession {
        /// The session named.
        session_id: SessionId,
    },
    /// git listed no checkout of the repository's own.
    #[error("project {project_id} has no checkout of its own to read")]
    NoCheckout {
        /// The project asked for.
        project_id: ProjectId,
    },
    /// git listed a tree on neither a branch nor a commit.
    #[error("git listed a tree on neither a branch nor a commit")]
    TreeWithoutHead,
    /// The read did not reach the database.
    #[error("the worktree status rows did not reach the database")]
    Pool(#[from] DatabaseReadError),
    /// The rows could not be read.
    #[error("the worktree status rows could not be read")]
    Database(#[from] rusqlite::Error),
    /// A git read failed.
    #[error("the repository's trees could not be read")]
    Git(#[from] GitError),
    /// What a tree holds could not be read, for one tree or several.
    #[error("what the repository's trees hold could not be read")]
    Risks(#[from] SettleFailures<RemovalRiskReadError>),
    /// Who stands in the trees could not be read.
    #[error(transparent)]
    Occupancy(#[from] OccupancyReadError),
    /// A tree's folder could not be resolved (a permission refusal).
    #[error("a tree's folder could not be resolved")]
    Folder(#[source] io::Error),
    /// A folder or a branch git printed is no text the list can carry.
    #[error("a tree's folder or branch cannot be listed")]
    Text(#[source] TextError),
    /// The reading could not be folded onto the answer.
    #[error(transparent)]
    Projection(#[from] WorktreeStatusProjectionError),
    /// The new-worktree form's suggestion could not be made.
    #[error("the new worktree's suggestion could not be made")]
    Suggestion(#[source] Box<dyn Error + Send + Sync>),
}

// A record the read found, with the folder and branch it stands at.
struct RecordWithFolder {
    record: WorktreeRecordRow,
    branch_name: GitRefName,
    folder: PathBuf,
    registration: Option<TreeRegistration>,
}

// What the database says about the project.
struct StatusRows {
    repo_mount_id: RepoMountId,
    repository_root: PathBuf,
    common: Option<PathBuf>,
    place: Option<Place>,
    records: Vec<RecordWithFolder>,
    reserved: Vec<PathBuf>,
    counts_as_of: Option<WireInstant>,
}

/// What the status reader runs with.
pub struct WorktreeStatusReaderDeps {
    /// The daemon's git entry point, running with the repository's own config.
    pub git: GitRunner,
    /// The daemon's read pool.
    pub reads: Arc<DatabaseReadPool>,
    /// The daemon's one occupancy reader, for the sessions in each tree.
    pub occupancy: MountOccupancyReader,
    /// The new-worktree form's suggestion.
    pub new_worktree: Arc<dyn NewWorktreeSuggestionSource>,
}

/// Answers `worktree.status.read` for a project.
pub struct WorktreeStatusReader {
    deps: WorktreeStatusReaderDeps,
}

impl WorktreeStatusReader {
    /// A reader over `deps`.
    pub fn new(deps: WorktreeStatusReaderDeps) -> Self {
        Self { deps }
    }

    /// `worktree.status.read`: the project's checkout and trees, each tree's risks read alongside
    /// the others, with the new-worktree form's suggestion for the session asking. Fails with
    /// [`WorktreeStatusReadError::NoAttachedRepository`] when the project has no attached
    /// repository, [`WorktreeStatusReadError::UnknownSession`] for a session with no row, and
    /// when a read fails, so the list is never drawn from figures the daemon could not read.
    pub async fn read(
        &self,
        request: &WorktreeStatusReadRequest,
    ) -> Result<WorktreeStatusReadResponse, WorktreeStatusReadError> {
        let project_id = request.project_id;
        let session_id = request.session_id;
        let rows = self
            .deps
            .reads
            .read(ReadLength::Short, move |connection| {
                read_rows(connection, &project_id, session_id.as_ref())
            })
            .await?
            .ok_or(WorktreeStatusReadError::NoAttachedRepository { project_id })?;
        let git = &self.deps.git;
        let place = rows.place.as_ref();
        let root = rows.repository_root.as_path();
        let (listed, branch_figures, common) = tokio::try_join!(
            read_listed_worktrees(git, place, root, None),
            read_branch_figures(git, place, root),
            read_git_common_folder(git, place, root, None),
        )?;
        let common = crate::wsl::real_path(git, place, &common)
            .await
            .map_err(WorktreeStatusReadError::Folder)?;
        if !rows
            .common
            .as_ref()
            .is_some_and(|anchor| same_location(place, anchor, &common))
        {
            return Err(WorktreeStatusReadError::NoAttachedRepository { project_id });
        }
        let main_checkout = listed
            .iter()
            .find(|tree| tree.is_main_checkout)
            .ok_or(WorktreeStatusReadError::NoCheckout { project_id })?;
        let distance_by_branch: HashMap<String, (Option<u64>, Option<u64>)> = branch_figures
            .into_iter()
            .map(|branch| (branch.name, (branch.ahead, branch.behind)))
            .collect();
        let mut records: Vec<(PathBuf, Option<RecordWithFolder>)> = Vec::new();
        let mut reserved = std::collections::HashSet::new();
        for path in rows.reserved {
            reserved.insert(
                folder_key(git, place, &path)
                    .await
                    .map_err(WorktreeStatusReadError::Folder)?,
            );
        }
        for record in rows.records {
            records.push((
                folder_key(git, place, &record.folder)
                    .await
                    .map_err(WorktreeStatusReadError::Folder)?,
                Some(record),
            ));
        }
        let occupancy = self
            .deps
            .occupancy
            .read(git, place, &rows.repo_mount_id)
            .await?;

        // Trees git lists, in its order; the checkout itself is the separate root row, a bare
        // repository's own record has no folder to stand in, and a tree a rebuild cut short left
        // half made is the daemon's own, never a place to work.
        let mut listed_trees = Vec::new();
        for tree in &listed {
            if tree.is_main_checkout || tree.is_bare || tree.is_prunable {
                continue;
            }
            let folder = folder_key(git, place, &tree.path)
                .await
                .map_err(WorktreeStatusReadError::Folder)?;
            // Git can reuse a record name. A path match only selects candidates.
            // Drop obsolete rows at a reoccupied path instead of presenting a
            // second, destructive action for somebody else's checkout.
            let candidates: Vec<_> = records
                .iter_mut()
                .filter(|(key, _)| *key == folder)
                .filter_map(|(_, record)| record.take())
                .collect();
            if reserved.contains(&folder) {
                continue;
            }
            let registration = if !candidates.is_empty() {
                read_registration(git, place, &tree.path, RegistrationRead::Check)
                    .await
                    .map_err(|error| match error {
                        LinkedTreeRecordError::Git(error) => WorktreeStatusReadError::Git(error),
                        LinkedTreeRecordError::Resolve(error) => {
                            WorktreeStatusReadError::Folder(error)
                        }
                    })?
            } else {
                None
            };
            let record = candidates.into_iter().find(|candidate| {
                is_standing(candidate.record.state)
                    && registration.is_some()
                    && candidate.registration == registration
            });
            listed_trees.push((tree, folder, record));
        }
        // The same read the removal confirm draws its risks from, so a row and its confirm agree.
        // Each tree's folder and occupants taken first, so the reads hold no borrow of a row.
        let risk_reads: Vec<(PathBuf, Vec<SessionId>)> = listed_trees
            .iter()
            .map(|(tree, folder, _)| (tree.path.clone(), occupants_of(&occupancy, folder)))
            .collect();
        let risks = map_with_processor_bound(
            risk_reads,
            "reading what the trees hold",
            |(tree_path, occupants)| async move {
                read_removal_risks(git, place, &tree_path, occupants).await
            },
        )
        .await?;

        let mut worktrees = Vec::with_capacity(listed_trees.len() + records.len());
        for ((tree, folder, record), risks) in listed_trees.into_iter().zip(risks) {
            let distance = tree
                .branch_name
                .as_ref()
                .and_then(|branch| distance_by_branch.get(branch))
                .copied();
            worktrees.push(WorktreeStatusRow {
                path: path_text(&tree.path)?,
                name: tree_name_of(&tree.path).map_err(WorktreeStatusReadError::Text)?,
                branch_name: branch_name_of(tree)?,
                ahead: distance.and_then(|(ahead, _)| ahead).map(commit_count),
                behind: distance.and_then(|(_, behind)| behind).map(commit_count),
                risks,
                running_session_id: occupancy.running_by_folder.get(&folder).copied(),
                record: record.map(|record| record.record),
            });
        }
        // Records git does not list: trees that failed or are still being made, or whose folder is
        // gone. Their rows stand with their recorded branch and nothing to count.
        for (folder, record) in records {
            let Some(record) = record else { continue };
            if reserved.contains(&folder) {
                continue;
            }
            // An unlisted path may belong to a new occupant or a different repository.
            // Never present a zero-risk removal for an occupied path.
            if crate::wsl::entry_kind(git, place, &record.folder)
                .await
                .map_err(WorktreeStatusReadError::Folder)?
                .is_some()
            {
                continue;
            }
            worktrees.push(WorktreeStatusRow {
                path: path_text(&record.folder)?,
                name: tree_name_of(&record.folder).map_err(WorktreeStatusReadError::Text)?,
                branch_name: record.branch_name,
                ahead: None,
                behind: None,
                risks: WorktreeRemovalRisks {
                    uncommitted_file_count: SafeInt::ZERO,
                    ignored_file_count: SafeInt::ZERO,
                    has_submodule_data: false,
                    unpushed_commit_count: SafeInt::ZERO,
                    occupying_session_ids: occupants_of(&occupancy, &folder),
                },
                running_session_id: occupancy.running_by_folder.get(&folder).copied(),
                record: Some(record.record),
            });
        }

        let new_worktree = match request.session_id {
            Some(session_id) => Some(
                self.deps
                    .new_worktree
                    .suggest_new_worktree(&rows.repo_mount_id, &session_id)
                    .await
                    .map_err(WorktreeStatusReadError::Suggestion)?,
            ),
            None => None,
        };
        Ok(project_worktree_status_read(WorktreeStatusReading {
            repo_mount_id: rows.repo_mount_id,
            repo_root: RepoRootStatus {
                path: path_text(&main_checkout.path)?,
                branch_name: branch_name_of(main_checkout)?,
                has_uncommitted_work: !main_checkout.is_bare
                    && has_uncommitted_work(git, place, &main_checkout.path).await?,
            },
            worktrees,
            counts_as_of: rows.counts_as_of,
            new_worktree,
        })?)
    }
}

impl From<WorktreeStatusReadError> for HandlerError {
    /// A project with no attached repository is refused `project.notFound` and an unknown session
    /// `session.notFound`; every other failure is a fault.
    fn from(error: WorktreeStatusReadError) -> Self {
        match error {
            WorktreeStatusReadError::NoAttachedRepository { project_id } => {
                Self::Refused(RepoRefusal::ProjectNotFound { project_id }.into())
            }
            WorktreeStatusReadError::UnknownSession { session_id } => {
                Self::Refused(session_not_found(&session_id))
            }
            fault @ (WorktreeStatusReadError::NoCheckout { .. }
            | WorktreeStatusReadError::TreeWithoutHead
            | WorktreeStatusReadError::Pool(_)
            | WorktreeStatusReadError::Database(_)
            | WorktreeStatusReadError::Git(_)
            | WorktreeStatusReadError::Risks(_)
            | WorktreeStatusReadError::Occupancy(_)
            | WorktreeStatusReadError::Folder(_)
            | WorktreeStatusReadError::Text(_)
            | WorktreeStatusReadError::Projection(_)
            | WorktreeStatusReadError::Suggestion(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

// The project's attached mount and its records, `None` when it has no attached mount. Refuses a
// named session with no row.
fn read_rows(
    connection: &Connection,
    project_id: &ProjectId,
    session_id: Option<&SessionId>,
) -> Result<Option<StatusRows>, WorktreeStatusReadError> {
    let Some((repo_mount_id, repository_root, place, common)) = connection
        .prepare_cached(SELECT_PROJECT_MOUNT_SQL.as_str())?
        .query_row([project_id.to_string()], |row| {
            Ok((
                text_column(row, 0, |text| RepoMountId::new(&text))?,
                PathBuf::from(row.get::<_, String>(1)?),
                place_column(row, 2)?,
                row.get::<_, Option<String>>(3)?.map(PathBuf::from),
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    if let Some(session_id) = session_id
        && !connection
            .prepare_cached(SELECT_SESSION_EXISTS_SQL)?
            .query_row([session_id.to_string()], |row| row.get::<_, bool>(0))?
    {
        return Err(WorktreeStatusReadError::UnknownSession {
            session_id: *session_id,
        });
    }
    let records = connection
        .prepare_cached(SELECT_WORKTREE_RECORDS_SQL.as_str())?
        .query_map([repo_mount_id.to_string()], |row| {
            Ok(RecordWithFolder {
                record: WorktreeRecordRow {
                    id: text_column(row, 0, |text| WorktreeId::new(&text))?,
                    repo_mount_id: text_column(row, 1, |text| RepoMountId::new(&text))?,
                    created_by_session_id: text_column(row, 2, |text| SessionId::new(&text))?,
                    created_by_run_id: optional_text_column(row, 3, |text| RunId::new(&text))?,
                    state: text_column(row, 4, closed_word)?,
                    created_at: text_column(row, 5, WireInstant::try_from)?,
                    updated_at: text_column(row, 6, WireInstant::try_from)?,
                    base_branch_name: optional_text_column(row, 7, GitRefName::new)?,
                },
                branch_name: text_column(row, 8, GitRefName::new)?,
                folder: PathBuf::from(row.get::<_, String>(9)?),
                registration: optional_text_column(row, 10, TreeRegistration::parse)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(StatusRows {
        counts_as_of: read_counts_as_of(connection, &repo_mount_id)?,
        repo_mount_id,
        repository_root,
        common,
        place,
        records,
        reserved: reserved_tree_roots(connection, repo_mount_id)?,
    }))
}

fn occupants_of(occupancy: &MountOccupancy, folder: &Path) -> Vec<SessionId> {
    occupancy
        .standing_by_folder
        .get(folder)
        .map_or_default(|standing| standing.iter().map(|session| session.session_id).collect())
}

// A detached HEAD has no branch to name, so the row names the commit it stands on.
fn branch_name_of(tree: &ListedWorktree) -> Result<GitRefName, WorktreeStatusReadError> {
    let name = tree
        .branch_name
        .as_ref()
        .or(tree.head_commit.as_ref())
        .ok_or(WorktreeStatusReadError::TreeWithoutHead)?;
    GitRefName::new(name.clone()).map_err(WorktreeStatusReadError::Text)
}

// The folder as the wire carries it.
fn path_text(folder: &Path) -> Result<FilesystemPath, WorktreeStatusReadError> {
    FilesystemPath::new(folder.to_string_lossy().into_owned())
        .map_err(WorktreeStatusReadError::Text)
}
