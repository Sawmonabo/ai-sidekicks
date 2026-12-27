//! Installed versions survive only while current or pinned by an unfinished run. The durable
//! locks stay with the version, including after a soft delete.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;
use std::sync::LazyLock;

use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_platforms::{HeldFolder, wsl};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::data_folder::workflow_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, json_list_value, text_binding,
};
use sidekicks_store::database::stored_column::{text_column, unsigned_integer_column};
use sidekicks_store::database::writer::DatabaseWriter;

use super::CodePackages;
use crate::engine::ports::PortError;

// A deleted workflow has no current version. A parked run is unfinished even when its status
// is failed, so Resume keeps using its installed packages.
fn kept_versions_sql(definition: &str) -> String {
    format!(
        "SELECT MAX(v.version_number)
    FROM workflow_versions v JOIN workflow_definitions d ON d.id = v.definition_id
    WHERE d.id = {definition} AND d.deleted_at IS NULL
    HAVING COUNT(*) > 0
  UNION
    SELECT v.version_number FROM workflow_runs r JOIN workflow_versions v
        ON v.id = r.workflow_version_id
    WHERE r.finished_at IS NULL AND v.definition_id = {definition}"
    )
}

static KEPT_VERSIONS: LazyLock<String> = LazyLock::new(|| kept_versions_sql("?1"));

// The host holds the definition's installation lock from selection through acknowledgment.
// Both statements use the same version set sent to the guest.
const RETIRED: &str = "version_id IN (
    SELECT id FROM workflow_versions WHERE definition_id = @definition
    AND version_number NOT IN (SELECT value FROM json_each(@keep)))";
static GUESTS: LazyLock<String> = LazyLock::new(|| {
    format!("SELECT DISTINCT distro FROM workflow_package_installations WHERE {RETIRED}")
});
static FORGET: LazyLock<String> = LazyLock::new(|| {
    format!("DELETE FROM workflow_package_installations WHERE distro = @distro AND {RETIRED}")
});

impl CodePackages {
    /// Select definitions with retired installations on the connected distributions in ?1.
    pub(crate) fn retired_definitions_sql() -> String {
        format!(
            "SELECT DISTINCT version.definition_id
               FROM workflow_package_installations AS installation
               JOIN workflow_versions AS version ON version.id = installation.version_id
              WHERE installation.distro IN (SELECT value FROM json_each(?1))
                AND version.version_number NOT IN ({})",
            kept_versions_sql("version.definition_id")
        )
    }

    /// Register an approved guest installation while holding its definition's folder lock.
    /// Fail before starting the installer if its location cannot be persisted.
    pub(crate) async fn record_installation(
        writer: &DatabaseWriter,
        version: WorkflowVersionId,
        place: &WslPlace,
    ) -> Result<(), PortError> {
        writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO workflow_package_installations (version_id, distro)
                     VALUES (@version, @distro) ON CONFLICT(version_id, distro) DO NOTHING",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@version", version.text().as_str()),
                    text_binding("@distro", place.distro.as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        Ok(())
    }

    /// Removes old installations after a save or run end, and the whole workflow folder after
    /// deletion and its last run. Fails on a database or filesystem error.
    pub(crate) async fn prune(
        &self,
        pool: &DatabaseReadPool,
        writer: &DatabaseWriter,
        definition: WorkflowDefinitionId,
    ) -> Result<(), PortError> {
        let _hold = self.folders.acquire(definition).await;
        let (keep, guests) = pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare(&KEPT_VERSIONS)?;
                let versions = statement.query_map([definition.text().as_str()], |row| {
                    unsigned_integer_column(row, 0)
                })?;
                let keep = versions.collect::<rusqlite::Result<HashSet<u64>>>()?;
                let mut guests = connection.prepare_cached(&GUESTS)?;
                let rows = guests.query_map(
                    rusqlite::named_params! {
                        "@definition": definition.text().as_str(),
                        "@keep": json_list_value(&keep),
                    },
                    |row| {
                        let distro = text_column(row, 0, |text| {
                            DistroName::new(text)
                                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
                        })?;
                        Ok(WslPlace { distro })
                    },
                )?;
                Ok::<_, PortError>((keep, rows.collect::<rusqlite::Result<Vec<_>>>()?))
            })
            .await?;
        let mut result = self.remove_versions(definition, &keep).await;
        let request = crate::wsl::Request::Prune(definition, keep.clone());
        for place in guests {
            let removed = match self.tools.host() {
                Some(host) => wsl::request_if_running::<()>(host, &place, &request).await,
                None => Ok(None),
            };
            // One offline distribution must not keep another from making progress.
            let confirmed = match removed {
                Ok(Some(())) => writer
                    .write(vec![WriteStatement {
                        sql: Cow::Borrowed(&FORGET),
                        bindings: StatementBindings::Named(vec![
                            text_binding("@definition", definition.text().as_str()),
                            text_binding("@distro", place.distro.as_str()),
                            json_list_binding("@keep", &keep),
                        ]),
                        expected_row_count: None,
                    }])
                    .await
                    .map(|_| ())
                    .map_err(PortError::from),
                Ok(None) => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "The distribution still has workflow packages to remove.",
                )
                .into()),
                Err(error) => Err(error.into()),
            };
            result = result.and(confirmed);
        }
        result
    }

    /// Removes only installation folders. Run files remain until their runs are deleted.
    pub(crate) async fn remove_versions(
        &self,
        definition: WorkflowDefinitionId,
        keep: &HashSet<u64>,
    ) -> Result<(), PortError> {
        let data = self.data_folder.clone();
        let keep = keep.clone();
        let unpinned = run_on_blocking_thread(move || {
            let workflow = data.select(&workflow_folder(data.path(), &definition))?;
            if !workflow.is_present() {
                return Ok(None);
            }
            let versions = data.select(&workflow.path().join("versions"))?;
            workflow.verify()?;
            if keep.is_empty() {
                versions.remove()?;
                return Ok(Some(workflow));
            }
            if versions.is_present() {
                let selected = HeldFolder::open_stored(data.path(), versions.path())?;
                versions.verify()?;
                for entry in selected.entry_names()? {
                    let name = entry?;
                    if let Ok(number) = name.to_string_lossy().parse::<u64>()
                        && !keep.contains(&number)
                    {
                        let child = data.select(&versions.path().join(&name))?;
                        versions.verify()?;
                        child.remove()?;
                    }
                }
            }
            Ok(None)
        })
        .await?;
        if let Some(workflow) = unpinned {
            workflow.remove_empty_workflow().await?;
        }
        Ok(())
    }
}
