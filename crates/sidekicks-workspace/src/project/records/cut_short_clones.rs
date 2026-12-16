//! The read of the clones the last stop cut short, which the clone service's start-time recovery
//! settles before any git runs.

use std::path::PathBuf;
use std::sync::LazyLock;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::{ProjectId, ProjectState};
use sidekicks_platforms::EntryIdentity;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use super::{ProjectReadError, ProjectRecords};
use crate::schema::CloneOutcome;

// A clone recorded running, or holding a staged folder: at the clone service's start no git runs,
// so the last stop cut it short.
static CUT_SHORT_CLONES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, clone_outcome = '{running}', folder_path, clone_staging_folder,
       clone_staging_identity, place
  FROM projects
 WHERE state = '{}' AND (clone_outcome = '{running}' OR clone_staging_folder IS NOT NULL)",
        <&'static str>::from(ProjectState::Cloning),
        running = <&'static str>::from(CloneOutcome::Running)
    )
});

/// A clone the last stop cut short, as the clone service's start-time recovery reads it: one
/// recorded running, or one whose staged folder a recovery left unremoved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CutShortClone {
    /// The disk on which the clone was staged.
    pub(crate) place: Option<Place>,
    /// The cloning project.
    pub(crate) project_id: ProjectId,
    /// Whether it is still recorded running.
    pub(crate) is_running: bool,
    /// The folder the finished clone is renamed to.
    pub(crate) folder_path: PathBuf,
    /// The folder the daemon named for the clone's git, with its identity once it made it;
    /// `None` before it named one.
    pub(crate) staged: Option<(PathBuf, Option<EntryIdentity>)>,
}

impl ProjectRecords {
    /// The clones the last stop cut short, which no git runs for at the clone service's start.
    /// Fails as the read fails.
    pub(crate) async fn read_cut_short_clones(
        &self,
    ) -> Result<Vec<CutShortClone>, ProjectReadError> {
        self.reads
            .read(ReadLength::Short, |connection| {
                Ok(connection
                    .prepare_cached(&CUT_SHORT_CLONES_SQL)?
                    .query_map([], |row| {
                        let staged_folder = row.get::<_, Option<String>>(3)?.map(PathBuf::from);
                        let staged_identity =
                            optional_text_column(row, 4, |text| text.parse::<EntryIdentity>())?;
                        Ok(CutShortClone {
                            place: optional_text_column(row, 5, super::stored_json)?,
                            project_id: text_column(row, 0, |text| ProjectId::new(&text))?,
                            is_running: row.get(1)?,
                            folder_path: PathBuf::from(row.get::<_, String>(2)?),
                            // The row's check sets an identity only beside its folder.
                            staged: staged_folder.map(|folder| (folder, staged_identity)),
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }
}
