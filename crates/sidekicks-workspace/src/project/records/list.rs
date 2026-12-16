//! A project list read combines session activity, folder availability and live run identities.

use super::{
    ListedProject, ListedProjects, PROJECTS_WITH_MOUNTS_SQL, ProjectSessionActivity, stored_json,
    stored_json_text,
};
use crate::project::folder_health::ProjectFolderHealth;
use rusqlite::{Connection, named_params};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::project::{ProjectId, ProjectListEntry, ProjectName, ProjectSessionTally};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::directory::SessionActivity;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use std::collections::HashMap;
use std::sync::LazyLock;

// Each project with its attached mount; `@project_ids` NULL reads every project.
static PROJECT_ROWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT project.id, project.name, project.folder_path, project.state, project.setup,
       project.environment_rows, project.branch_pattern, project.place, project.created_at,
       mount.id, mount.vcs_type
  {}
 WHERE @project_ids IS NULL OR project.id IN (SELECT value FROM json_each(@project_ids))
 ORDER BY project.created_at ASC, project.id ASC",
        *PROJECTS_WITH_MOUNTS_SQL
    )
});

// Each run whose execution root is unreleased, with the project of its workspace's mount, oldest
// first; `run_id` breaks ties between runs started in the same tick.
const RUNNING_SESSIONS_SQL: &str = "
SELECT mount.project_id, run_context.session_id, run_context.run_id
  FROM run_execution_contexts AS run_context
  JOIN workspaces AS workspace ON workspace.id = run_context.workspace_id
  JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
 WHERE run_context.released_at IS NULL
   AND mount.project_id IS NOT NULL
   AND (@project_ids IS NULL
        OR mount.project_id IN (SELECT value FROM json_each(@project_ids)))
 ORDER BY run_context.created_at ASC, run_context.run_id ASC";

/// Reads the project rows, their session tallies and active runs from the same snapshot.
pub(super) fn read_listed(
    connection: &Connection,
    activity: &dyn ProjectSessionActivity,
    folder_health: &dyn ProjectFolderHealth,
    project_ids: Option<&[ProjectId]>,
) -> rusqlite::Result<ListedProjects> {
    let project_ids_json = project_ids.map(|project_ids| {
        serde_json::to_string(project_ids).expect("a list of ids serializes to JSON")
    });
    let sessions = activity.read_session_facts(connection, project_ids)?;
    let mut facts_by_project = HashMap::<ProjectId, ActivityCount>::new();
    for facts in &sessions {
        facts_by_project
            .entry(facts.project_id)
            .or_default()
            .count(facts.activity);
    }
    // A second run can hold another tree without changing the oldest session or the tally.
    // Keep one digest per project so the switcher sees that change without listing every run.
    let mut active_runs = HashMap::<ProjectId, (SessionId, Sha256)>::new();
    let running = connection
        .prepare_cached(RUNNING_SESSIONS_SQL)?
        .query_map(named_params! { "@project_ids": project_ids_json }, |row| {
            let project_id = text_column(row, 0, |text| ProjectId::new(&text))?;
            let session_id = text_column(row, 1, |text| SessionId::new(&text))?;
            let (_, digest) = active_runs
                .entry(project_id)
                .or_insert_with(|| (session_id, Sha256::new()));
            digest.update(row.get::<_, String>(2)?.as_bytes());
            digest.update([0]);
            Ok((project_id, session_id))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let projects = connection
        .prepare_cached(&PROJECT_ROWS_SQL)?
        .query_map(named_params! { "@project_ids": project_ids_json }, |row| {
            let project_id = text_column(row, 0, |text| ProjectId::new(&text))?;
            let activities = facts_by_project.remove(&project_id).unwrap_or_default();
            let place = optional_text_column(row, 7, stored_json)?;
            let repo_mount_id = optional_text_column(row, 9, |text| RepoMountId::new(&text))?;
            let active = active_runs.remove(&project_id);
            Ok(ListedProject {
                created_at: row.get(8)?,
                entry: ProjectListEntry {
                    project_id,
                    repo_mount_id,
                    vcs_type: optional_text_column(row, 10, closed_word)?,
                    name: text_column(row, 1, ProjectName::new)?,
                    folder_path: text_column(row, 2, FilesystemPath::new)?,
                    state: text_column(row, 3, closed_word)?,
                    session_count: SafeInt::from_usize(activities.total),
                    running_session_id: active.as_ref().map(|(oldest, _)| *oldest),
                    active_runs_digest: active.map(|(_, digest)| {
                        Sha256Hex::new(base16ct::lower::encode_string(&digest.finalize()))
                            .expect("a SHA-256 in lowercase hex matches its pattern")
                    }),
                    session_tally: activities.tally(),
                    setup: text_column(row, 4, stored_json)?,
                    environment_rows: text_column(row, 5, stored_json)?,
                    branch_pattern: optional_text_column(row, 6, stored_json_text)?,
                    is_distribution_removed: crate::wsl::distribution_place(place.as_ref())
                        .is_some_and(|distribution| {
                            folder_health.is_distribution_removed(distribution)
                        })
                        .then(True::default),
                    place,
                    is_folder_gone: repo_mount_id
                        .is_some_and(|repo_mount_id| folder_health.is_folder_gone(repo_mount_id))
                        .then(True::default),
                },
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ListedProjects {
        projects,
        sessions,
        running,
    })
}

#[derive(Default)]
struct ActivityCount {
    total: usize,
    running: usize,
    waiting: usize,
    done: usize,
}

impl ActivityCount {
    fn count(&mut self, activity: SessionActivity) {
        self.total += 1;
        match activity {
            SessionActivity::Running => self.running += 1,
            SessionActivity::Waiting => self.waiting += 1,
            SessionActivity::Done => self.done += 1,
            SessionActivity::Failed | SessionActivity::Idle => {}
        }
    }

    fn tally(&self) -> ProjectSessionTally {
        ProjectSessionTally {
            running: SafeInt::from_usize(self.running),
            waiting: SafeInt::from_usize(self.waiting),
            done: SafeInt::from_usize(self.done),
        }
    }
}
