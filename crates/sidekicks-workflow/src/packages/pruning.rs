//! Installed versions survive only while current or pinned by an unfinished run. The durable
//! locks stay with the version, including after a soft delete.

use std::collections::HashSet;

use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::workflow_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use sidekicks_store::database::stored_column::unsigned_integer_column;

use super::CodePackages;
use crate::engine::ports::PortError;

// A deleted workflow has no current version. A parked run is unfinished even when its status
// is failed, so Resume keeps using its installed packages.
const KEPT_VERSIONS: &str = "SELECT MAX(v.version_number)
    FROM workflow_versions v JOIN workflow_definitions d ON d.id = v.definition_id
    WHERE d.id = ?1 AND d.deleted_at IS NULL
    HAVING COUNT(*) > 0
  UNION
    SELECT v.version_number FROM workflow_runs r JOIN workflow_versions v
        ON v.id = r.workflow_version_id
    WHERE r.finished_at IS NULL AND v.definition_id = ?1";

impl CodePackages {
    /// Removes old installations after a save or run end, and the whole workflow folder after
    /// deletion and its last run. Fails on a database or filesystem error.
    pub(crate) async fn prune(
        &self,
        pool: &DatabaseReadPool,
        definition: WorkflowDefinitionId,
    ) -> Result<(), PortError> {
        let _hold = self.folders.acquire(definition).await;
        let keep = pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare(KEPT_VERSIONS)?;
                let versions = statement.query_map([definition.text().as_str()], |row| {
                    unsigned_integer_column(row, 0)
                })?;
                Ok::<_, PortError>(versions.collect::<rusqlite::Result<HashSet<_>>>()?)
            })
            .await?;
        self.remove_versions(definition, &keep).await?;
        if let Some(host) = self.tools.host() {
            let request = crate::wsl::Request::Prune(definition, keep);
            for (place, _) in sidekicks_platforms::wsl::statuses(host) {
                sidekicks_platforms::wsl::request_if_running::<()>(host, &place, &request).await?;
            }
        }
        Ok(())
    }

    /// Removes only installation folders. Run files remain until their runs are deleted.
    pub(crate) async fn remove_versions(
        &self,
        definition: WorkflowDefinitionId,
        keep: &HashSet<u64>,
    ) -> Result<(), PortError> {
        let root = workflow_folder(&self.data_folder, &definition);
        if keep.is_empty() {
            tokio::fs::remove_dir_all(root.join("versions"))
                .await
                .none_if_missing()?;
            match tokio::fs::remove_dir(root).await.none_if_missing() {
                Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
                result => {
                    result?;
                }
            }
            return Ok(());
        }
        let Some(mut folders) = tokio::fs::read_dir(root.join("versions"))
            .await
            .none_if_missing()?
        else {
            return Ok(());
        };
        while let Some(entry) = folders.next_entry().await? {
            if let Ok(number) = entry.file_name().to_string_lossy().parse::<u64>()
                && !keep.contains(&number)
                && entry.file_type().await?.is_dir()
            {
                tokio::fs::remove_dir_all(entry.path())
                    .await
                    .none_if_missing()?;
            }
        }
        Ok(())
    }
}
