//! A portable definition includes hooks and memory scope. Neither an account nor the memory
//! folder's contents cross the machine boundary.

use std::collections::HashSet;
use std::error::Error;
use std::path::{Path, PathBuf};

use sidekicks_contracts::agent::definition::refusal::AgentDefinitionExportWriteFailedDetails;
use sidekicks_contracts::agent::definition::requests::{
    AgentDefinitionExportRequest, AgentDefinitionExportResponse, AgentDefinitionImportRequest,
    AgentDefinitionImportResponse, SkippedImportFile, SkippedImportFileReason,
};
use sidekicks_contracts::agent::definition::{
    AGENT_REASON_MAX_LEN, AgentDefinitionScope, ToolName,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio_util::sync::CancellationToken;

use super::files::without_accounts;
use super::write::{available_path, make_file, remove_created};
use super::{DefinitionRegistry, internal, store_error};
use crate::definition::file::ours::{own_agent_folder, read_own_agent_file};
use crate::definition::store::{AgentDefinitionStore, DefinitionOrigin, DefinitionPlace};

/// Writes each saved definition in its portable form without account bindings. The id
/// distinguishes definitions with the same name in different projects and distributions.
pub async fn export_library(
    pool: &DatabaseReadPool,
    folder: &Path,
    stop: &CancellationToken,
) -> Result<(), HandlerError> {
    let mut after = String::new();
    while !stop.is_cancelled() {
        let Some(mut saved) = AgentDefinitionStore::next_for_export(pool, after)
            .await
            .map_err(store_error)?
        else {
            break;
        };
        after = saved.definition_id.text().as_str().to_owned();
        without_accounts(&mut saved.fields.bindings);
        make_file(
            &folder.join(format!("{after}.md")),
            &saved.fields,
            AgentDefinitionScope::Global,
        )
        .await
        .map_err(export_error)?;
    }
    Ok(())
}

impl DefinitionRegistry {
    /// Writes one file per chosen definition after checking every id. Returns the operating
    /// system's cause when a write fails.
    pub async fn export(
        &self,
        request: AgentDefinitionExportRequest,
    ) -> Result<AgentDefinitionExportResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        let folder = PathBuf::from(request.folder.as_str());
        let mut selected = Vec::new();
        let mut paths = HashSet::new();
        for &id in request.definition_ids.as_slice() {
            let saved = AgentDefinitionStore::read_existing(&self.store.pool, id)
                .await
                .map_err(store_error)?;
            let mut record = saved.fields;
            without_accounts(&mut record.bindings);
            let path = available_path(&folder, &record.name, &mut paths)
                .await
                .map_err(export_error)?;
            selected.push((path, record));
        }
        let count = selected.len();
        for (path, record) in selected {
            make_file(&path, &record, AgentDefinitionScope::Global)
                .await
                .map_err(export_error)?;
        }
        Ok(AgentDefinitionExportResponse {
            exported_count: SafeInt::new(count as u64).expect("a nonempty selection"),
        })
    }

    /// Imports all recognized definitions in one transaction. A failed batch removes the
    /// files it created without touching any preexisting file.
    pub async fn import(
        &self,
        request: AgentDefinitionImportRequest,
    ) -> Result<AgentDefinitionImportResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        let place = DefinitionPlace {
            distribution: None,
            origin: DefinitionOrigin::Ours,
            project_id: None,
        };
        let folder = own_agent_folder(self.library.home());
        let mut names = AgentDefinitionStore::list(&self.store.pool, None)
            .await
            .map_err(store_error)?
            .into_iter()
            .filter(|row| row.place == place && !row.is_orphaned)
            .map(|row| fold_name(row.fields.name.as_str()))
            .collect();
        let mut entries = tokio::fs::read_dir(request.folder.as_str())
            .await
            .map_err(internal)?;
        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(internal)? {
            if entry.file_type().await.map_err(internal)?.is_file() {
                paths.push(entry.path());
            }
        }
        paths.sort();
        let providers = self.providers();
        let mut batch = Vec::new();
        let mut rows = Vec::new();
        let mut skipped = Vec::new();
        let mut targets = HashSet::new();
        for path in paths {
            let bytes = tokio::fs::read(&path).await.map_err(internal)?;
            let record = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| read_own_agent_file(text, &providers).ok());
            let Some(mut record) = record else {
                skipped.push(SkippedImportFile {
                    file_name: FreeFormText::new(
                        path.file_name()
                            .expect("a listed file")
                            .to_string_lossy()
                            .into_owned(),
                    )
                    .map_err(internal)?,
                    reason: SkippedImportFileReason::NotAnAgentDefinition,
                });
                continue;
            };
            record.name = unique_name(&record.name, &mut names)?;
            let target = available_path(&folder, &record.name, &mut targets).await?;
            without_accounts(&mut record.bindings);
            let (row, statement) =
                AgentDefinitionStore::insert(place.clone(), &target, record, &[])
                    .map_err(store_error)?;
            rows.push(row);
            batch.push(statement);
        }
        let mut created = Vec::new();
        for row in &rows {
            if let Err(error) =
                make_file(&row.source_path, &row.fields, AgentDefinitionScope::Global).await
            {
                remove_created(&created).await?;
                return Err(error);
            }
            created.push(row.source_path.clone());
        }
        if !batch.is_empty() {
            if let Err(error) = self.store.writer.write(batch).await {
                remove_created(&created).await?;
                return Err(internal(error));
            }
            self.publish().await?;
        }
        let visibility = self.library.visibility();
        let definitions = rows
            .into_iter()
            .map(|row| self.entry(row, &visibility))
            .collect::<Result<_, _>>()?;
        Ok(AgentDefinitionImportResponse {
            definitions,
            skipped,
        })
    }
}

fn unique_name(original: &ToolName, names: &mut HashSet<String>) -> Result<ToolName, HandlerError> {
    let mut candidate = original.clone();
    let mut counter = 1;
    while !names.insert(fold_name(candidate.as_str())) {
        counter += 1;
        let suffix = format!("-{counter}");
        let stem = cut_to_code_points(original.as_str(), PROVIDER_TOOL_NAME_MAX_LEN - suffix.len());
        candidate = ToolName::new(format!("{stem}{suffix}")).map_err(internal)?;
    }
    Ok(candidate)
}

fn export_error(error: HandlerError) -> HandlerError {
    let mut source: &dyn Error = &error;
    while let Some(next) = source.source() {
        source = next;
    }
    let cause = cut_to_code_points(&source.to_string(), AGENT_REASON_MAX_LEN).to_owned();
    let details = AgentDefinitionExportWriteFailedDetails {
        cause: FreeFormText::new(cause.clone()).expect("an operating system error has a message"),
    };
    DomainError::new(cause, RefusalCode::AgentDefinitionExportWriteFailed)
        .with_detail(details)
        .with_source(error)
        .into()
}
