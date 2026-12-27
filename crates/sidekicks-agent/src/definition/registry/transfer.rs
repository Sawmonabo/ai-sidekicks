//! A portable definition includes hooks and memory scope. Neither an account nor the memory
//! folder's contents cross the machine boundary.

use std::collections::HashSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::agent::definition::refusal::AgentDefinitionExportWriteFailedDetails;
use sidekicks_contracts::agent::definition::requests::{
    AgentDefinitionExportRequest, AgentDefinitionExportResponse, AgentDefinitionImportRequest,
    AgentDefinitionImportResponse, SkippedImportFile, SkippedImportFileReason,
};
use sidekicks_contracts::agent::definition::{
    AGENT_REASON_MAX_LEN, AgentDefinitionScope, ToolName,
};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::HeldFolder;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio_util::sync::CancellationToken;

use super::files::without_accounts;
use super::source::{Edit, read_selected};
use super::write::{after_rollback, check};
use super::{DefinitionRegistry, internal, refused, store_error};
use crate::definition::file::ours::{new_file, read_own_agent_file};
use crate::definition::store::{AgentDefinitionStore, DefinitionOrigin, DefinitionPlace};
use crate::errors::AgentDefinitionRefusal;

/// Writes each saved definition in its portable form without account bindings. The id
/// distinguishes definitions with the same name in different projects and distributions.
pub async fn export_library(
    pool: &DatabaseReadPool,
    stop: &CancellationToken,
    write: impl Fn(&Path, &[u8]) -> std::io::Result<()> + Send + Sync + 'static,
) -> Result<(), HandlerError> {
    let write = Arc::new(write);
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
        let name = PathBuf::from(format!("{after}.md"));
        let write = Arc::clone(&write);
        let canceled = stop.clone();
        tokio::task::spawn_blocking(move || {
            let text = portable_text(&name, &saved.fields)?;
            if !canceled.is_cancelled() {
                write(&name, text.as_bytes()).map_err(internal)?;
            }
            Ok::<_, HandlerError>(())
        })
        .await
        .map_err(internal)?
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
        stop: &CancellationToken,
    ) -> Result<AgentDefinitionExportResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        check(stop)?;
        let folder = PathBuf::from(request.folder.as_str());
        let mut selected = Vec::new();
        let mut paths = HashSet::new();
        let blocked = self.recover(None, &self.roots().await?).await?;
        for &id in request.definition_ids.as_slice() {
            check(stop)?;
            let saved = AgentDefinitionStore::read_existing(&self.store.pool, id)
                .await
                .map_err(store_error)?;
            let mut record = saved.fields;
            without_accounts(&mut record.bindings);
            let path = self
                .available_path(&folder, &record.name, &mut paths, &blocked, None)
                .await
                .map_err(export_error)?;
            selected.push((path, record));
        }
        let count = selected.len();
        let committed = CancellationToken::new();
        for (index, (path, record)) in selected.into_iter().enumerate() {
            export_file(
                &folder,
                &path,
                &record,
                if index == 0 { stop } else { &committed },
            )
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
        stop: &CancellationToken,
    ) -> Result<AgentDefinitionImportResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        check(stop)?;
        let place = DefinitionPlace {
            distribution: None,
            origin: DefinitionOrigin::Ours,
            project_id: None,
        };
        let blocked = self.settle(&place).await?;
        let root = self.current_root(&place, None, None).await?;
        let mut names = AgentDefinitionStore::for_scan(&self.store.pool)
            .await
            .map_err(store_error)?
            .into_iter()
            .filter(|row| row.place == place && !row.is_orphaned)
            .map(|row| fold_name(row.fields.name.as_str()))
            .collect();
        let input = PathBuf::from(request.folder.as_str());
        let held = tokio::task::spawn_blocking(move || {
            HeldFolder::open_stored(&input, &input).map(Arc::new)
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        let mut entries = tokio::fs::read_dir(request.folder.as_str())
            .await
            .map_err(internal)?;
        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(internal)? {
            check(stop)?;
            if entry.file_type().await.map_err(internal)?.is_file() {
                paths.push(entry.path());
            }
        }
        paths.sort();
        let providers = self.providers();
        let mut selected = Vec::new();
        let mut skipped = Vec::new();
        let mut targets = HashSet::new();
        for path in paths {
            check(stop)?;
            let parent = held.clone();
            let input = path.clone();
            let source = tokio::task::spawn_blocking(move || read_selected(&parent, &input))
                .await
                .map_err(internal)?;
            let record = match source {
                Ok(Some(file)) => std::str::from_utf8(&file.bytes)
                    .ok()
                    .and_then(|text| read_own_agent_file(text, &providers).ok()),
                Ok(None) => None,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::InvalidData | std::io::ErrorKind::FileTooLarge
                    ) =>
                {
                    None
                }
                Err(error) => return Err(internal(error)),
            };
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
            let target = self
                .available_path(&root.folder, &record.name, &mut targets, &blocked, None)
                .await?;
            without_accounts(&mut record.bindings);
            let text = self.render_new(&place, &target, &record)?;
            selected.push((target, record, text));
        }
        let mut rows = Vec::new();
        let mut batch = Vec::new();
        let committed = CancellationToken::new();
        let result = async {
            for (path, record, text) in selected {
                let token = if rows.is_empty() { stop } else { &committed };
                let (revision, disposition) = self
                    .publish_file(&root, &path, text, None, token)
                    .await?
                    .ok_or_else(|| {
                        refused(AgentDefinitionRefusal::NameConflict {
                            name: record.name.clone(),
                            existing_definition_id: None,
                        })
                    })?;
                let (row, insert) =
                    AgentDefinitionStore::insert(place.clone(), &path, Some(revision), record, &[])
                        .map_err(store_error)?;
                rows.push(row);
                batch.extend([insert, disposition]);
            }
            if !batch.is_empty() {
                self.store.writer.write(batch).await.map_err(internal)?;
            }
            Ok::<_, HandlerError>(())
        }
        .await;
        if let Err(error) = result {
            return Err(after_rollback(error, self.settle(&place).await.map(drop)));
        }
        if !rows.is_empty() {
            self.publish().await?;
        }
        let visibility = self.library.visibility();
        let definitions = rows
            .into_iter()
            .map(|row| self.entry(row, &visibility, &root.base))
            .collect::<Result<_, _>>()?;
        Ok(AgentDefinitionImportResponse {
            definitions,
            skipped,
        })
    }
}

fn portable_text(
    path: &Path,
    fields: &crate::definition::file::AgentFileRecord,
) -> Result<String, HandlerError> {
    let text = new_file(path, fields, AgentDefinitionScope::Global).map_err(internal)?;
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(refused(AgentDefinitionRefusal::Unreadable));
    }
    Ok(text)
}

// Exports have no database record. Keep ownership only until the file is durable.
async fn export_file(
    base: &Path,
    path: &Path,
    fields: &crate::definition::file::AgentFileRecord,
    stop: &CancellationToken,
) -> Result<(), HandlerError> {
    check(stop)?;
    let text = portable_text(path, fields)?;
    let base = base.to_owned();
    let path = path.to_owned();
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || {
        let id = mint_uuid_v7().to_string();
        let task = Edit::Publish {
            base: base.clone(),
            path: path.clone(),
            text,
            expected: None,
            id: id.clone(),
        };
        let mut staged = None;
        let result = task.apply(|evidence| {
            if evidence.is_some() {
                staged = evidence;
            }
            !stop.is_cancelled()
        });
        match result {
            Ok(Some(_)) => Ok(()),
            Ok(None) if stop.is_cancelled() => Err(HandlerError::Canceled),
            Ok(None) => Err(internal(std::io::Error::from(
                std::io::ErrorKind::AlreadyExists,
            ))),
            Err(error) => {
                let cleanup = staged.map_or(Ok(()), |evidence| {
                    evidence
                        .settle(&base, &path, &id, false, || true)
                        .map(drop)
                        .map_err(internal)
                });
                Err(after_rollback(internal(error), cleanup))
            }
        }
    })
    .await
    .map_err(internal)?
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
    if matches!(error, HandlerError::Canceled | HandlerError::Refused(_)) {
        return error;
    }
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
