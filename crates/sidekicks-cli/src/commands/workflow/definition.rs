//! One library, read through the daemon. Only the daemon reads and writes
//! the portable file, including package locks and the optional canvas.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::ensure;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowTriggerNode, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowDefinitionExport, WorkflowDefinitionExportRequest, WorkflowDefinitionImport,
    WorkflowDefinitionImportRequest, WorkflowDefinitionList, WorkflowDefinitionListRequest,
    WorkflowDefinitionListResponse, WorkflowDefinitionRead, WorkflowDefinitionReadRequest,
    WorkflowDefinitionReadResponse, WorkflowVersionRead,
};
use sidekicks_contracts::workflow::definition::versions::WorkflowVersionReadRequest;

use super::{WorkflowClient, one_line};
use crate::commands::service_path;

/// Keep the trigger and the version that supplied it together through dispatch.
pub(super) struct SavedVersion {
    pub(super) id: WorkflowVersionId,
    pub(super) trigger: WorkflowTriggerNode,
    number: SafeInt<1>,
}

impl WorkflowClient<'_> {
    pub(super) async fn list(&self) -> anyhow::Result<String> {
        let mut request = WorkflowDefinitionListRequest {
            limit: SafeInt::new(100),
            cursor: None,
        };
        let mut cursors = HashSet::new();
        let mut definitions = Vec::new();
        loop {
            let page = self.call::<WorkflowDefinitionList>(&request).await?;
            definitions.extend(page.definitions);
            let Some(next) = page.next_cursor else {
                break;
            };
            ensure!(
                cursors.insert(next.clone()),
                "The service repeated a workflow page"
            );
            request.cursor = Some(next);
        }
        let library = WorkflowDefinitionListResponse {
            definitions,
            next_cursor: None,
        };
        self.render(&library, |library| {
            if library.definitions.is_empty() {
                return Ok("No saved workflows".to_owned());
            }
            let lines = library.definitions.iter().map(|row| {
                format!(
                    "{} · {} · Version {}",
                    row.id,
                    one_line(row.name.as_str()),
                    row.latest_version_number.get()
                )
            });
            Ok(lines.collect::<Vec<_>>().join("\n"))
        })
    }

    pub(super) async fn latest(&self, id: WorkflowDefinitionId) -> anyhow::Result<SavedVersion> {
        let request = WorkflowDefinitionReadRequest {
            definition_id: id,
            version: None,
        };
        let read = self.call::<WorkflowDefinitionRead>(&request).await?;
        let (definition_id, number, version, trigger) = match read {
            WorkflowDefinitionReadResponse::WithWebhookToken(row) => (
                row.id,
                row.version_number,
                row.workflow_version_id,
                row.document.trigger,
            ),
            WorkflowDefinitionReadResponse::WithoutWebhookToken(row) => (
                row.id,
                row.version_number,
                row.workflow_version_id,
                row.document.trigger,
            ),
        };
        ensure!(id == definition_id, "The service returned another workflow");
        Ok(SavedVersion {
            id: version,
            trigger,
            number,
        })
    }

    pub(super) async fn show(&self, id: WorkflowDefinitionId) -> anyhow::Result<String> {
        let saved = self.latest(id).await?;
        let request = WorkflowVersionReadRequest {
            definition_id: id,
            version_number: saved.number,
        };
        let version = self.call::<WorkflowVersionRead>(&request).await?;
        ensure!(
            version.definition_id == id
                && version.workflow_version_id == saved.id
                && version.version_number == saved.number,
            "The service returned another workflow version"
        );
        self.render(&version, |row| Ok(serde_json::to_string_pretty(row)?))
    }

    pub(super) async fn export(
        &self,
        definition_id: WorkflowDefinitionId,
        file: &Path,
        without_layout: bool,
    ) -> anyhow::Result<String> {
        let request = WorkflowDefinitionExportRequest {
            definition_id,
            version: None,
            include_layout: without_layout.then_some(false),
            file_path: service_path(file, self.guest, self.cancel).await?,
        };
        let exported = self.call::<WorkflowDefinitionExport>(&request).await?;
        self.render(&exported, |row| {
            Ok(format!(
                "Exported {} · Version {} · {}",
                row.definition_id,
                row.version_number.get(),
                one_line(request.file_path.as_str())
            ))
        })
    }

    pub(super) async fn import(&self, file: &Path) -> anyhow::Result<String> {
        let request = WorkflowDefinitionImportRequest {
            file_path: service_path(file, self.guest, self.cancel).await?,
        };
        let imported = self.call::<WorkflowDefinitionImport>(&request).await?;
        self.render(&imported, |row| {
            let mut text = format!(
                "Imported {} · Version {}",
                row.definition_id,
                row.version_number.get()
            );
            for warning in &row.package_warnings {
                write!(
                    text,
                    "\nCannot run {} · {}",
                    one_line(warning.node_id.as_str()),
                    one_line(warning.detail.as_str())
                )?;
            }
            Ok(text)
        })
    }
}
