//! File edits preserve provider-owned keys. On database failure restore only our own publication.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sidekicks_contracts::agent::definition::refusal::AgentDefinitionUpdateRefusedReason;
use sidekicks_contracts::agent::definition::requests::{
    AgentDefinitionCreateRequest, AgentDefinitionCreateResponse, AgentDefinitionDeleteResponse,
    AgentDefinitionSelection, AgentDefinitionUpdateRequest, AgentDefinitionUpdateResponse,
};
use sidekicks_contracts::agent::definition::{
    AgentDefinitionId, AgentDefinitionScope, ProviderLoadError, ProviderLoadErrors, ToolName,
};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::text::NulFreeText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{MAX_ATOMIC_FILE_NAME_BYTES, PathRules};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::statement::WriteStatement;
use tokio_util::sync::CancellationToken;

use super::files::edited_file;
use super::recovery::Receipt;
use super::scan::{Root, withheld};
use super::source::{Edit, Read, Source};
use super::{DefinitionRegistry, file_error, internal, refused, store_error, unreadable};
use crate::definition::file::AgentFileRecord;
use crate::definition::file::ours::{new_file, portable_native};
use crate::definition::store::{
    AgentDefinitionStore, Commit, DefinitionOrigin, DefinitionPlace, StoredDefinition,
};
use crate::errors::AgentDefinitionRefusal;
use crate::wsl;

// Keep provider diagnostics with the refusal without printing file contents in its message.
#[derive(Debug, thiserror::Error)]
#[error("The agent file failed to load (provider count {}).", .0.len())]
struct LoadFailures(Vec<ProviderLoadError>);

fn load_errors(errors: Vec<ProviderLoadError>) -> HandlerError {
    unreadable(LoadFailures(errors))
}

pub(super) fn check(stop: &CancellationToken) -> Result<(), HandlerError> {
    if stop.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    Ok(())
}

pub(super) fn after_rollback(
    error: HandlerError,
    rollback: Result<(), HandlerError>,
) -> HandlerError {
    match rollback {
        Ok(()) => error,
        Err(failure) => internal(CleanupFailures::new(
            error,
            vec![failure],
            "saving the definition",
        )),
    }
}

fn changed(definition_id: AgentDefinitionId) -> HandlerError {
    refused(AgentDefinitionRefusal::UpdateRefused {
        definition_id,
        reason: AgentDefinitionUpdateRefusedReason::SourceChanged,
    })
}

fn require_editable(row: &StoredDefinition) -> Result<(), HandlerError> {
    if matches!(row.place.origin, DefinitionOrigin::Plugin(_)) {
        return Err(refused(AgentDefinitionRefusal::UpdateRefused {
            definition_id: row.definition_id,
            reason: AgentDefinitionUpdateRefusedReason::PluginReadOnly,
        }));
    }
    Ok(())
}

impl DefinitionRegistry {
    async fn selected(
        &self,
        selection: AgentDefinitionSelection,
    ) -> Result<StoredDefinition, HandlerError> {
        let row = AgentDefinitionStore::read_existing(&self.store.pool, selection.definition_id)
            .await
            .map_err(store_error)?;
        if row.updated_at.timestamp() != selection.expected_updated_at.timestamp()
            || row.is_orphaned != selection.expected_orphaned
            || row.source_path.to_str() != Some(selection.expected_source_path.as_str())
        {
            return Err(changed(selection.definition_id));
        }
        Ok(row)
    }

    pub(super) async fn read_source(
        &self,
        base: &Path,
        folder: &Path,
        path: &Path,
        place: &DefinitionPlace,
    ) -> Result<Option<Source>, HandlerError> {
        wsl::read_definition(
            &self.library.spawner,
            place.distribution.as_ref(),
            Read(base.to_owned(), folder.to_owned(), path.to_owned()),
        )
        .await
    }

    pub(super) async fn current_root(
        &self,
        place: &DefinitionPlace,
        path: Option<&Path>,
        id: Option<AgentDefinitionId>,
    ) -> Result<Root, HandlerError> {
        self.roots()
            .await?
            .into_iter()
            .find(|root| &root.place == place && path.is_none_or(|path| root.contains(path)))
            .ok_or_else(|| {
                id.map_or_else(
                    || {
                        DomainError::new(
                            "This project is no longer attached.",
                            RefusalCode::ProjectNotFound,
                        )
                        .into()
                    },
                    changed,
                )
            })
    }

    pub(super) fn render_new(
        &self,
        place: &DefinitionPlace,
        path: &Path,
        fields: &AgentFileRecord,
    ) -> Result<String, HandlerError> {
        let scope = if place.project_id.is_some() {
            AgentDefinitionScope::Project
        } else {
            AgentDefinitionScope::Global
        };
        let text = new_file(path, fields, scope).map_err(file_error)?;
        if text.len() > MAX_MESSAGE_BYTES
            || self
                .read_fields(Ok(&text), path, place, None, Some(fields))
                .map_err(load_errors)?
                != *fields
        {
            return Err(refused(AgentDefinitionRefusal::Unreadable));
        }
        Ok(text)
    }

    pub(super) async fn publish_file(
        &self,
        root: &Root,
        path: &Path,
        text: String,
        expected: Option<String>,
        stop: &CancellationToken,
    ) -> Result<Option<(String, WriteStatement)>, HandlerError> {
        check(stop)?;
        let approval = self.approval(root, path, stop);
        let disposition = approval.commit(expected.is_some());
        let task = Edit::Publish {
            base: root.base.clone(),
            path: path.to_owned(),
            text,
            expected,
            id: approval.id.clone(),
        };
        let revision = wsl::edit(
            &self.library.spawner,
            root.place.distribution.as_ref(),
            task,
            approval,
        )
        .await?;
        match revision {
            Some(Receipt::Published(revision)) => Ok(Some((revision, disposition))),
            None => Ok(None),
            _ => Err(internal("Unexpected agent publication receipt")),
        }
    }

    /// Creates a product-owned file at the requested scope. Existing files are never overwritten.
    pub async fn create(
        &self,
        request: AgentDefinitionCreateRequest,
        stop: &CancellationToken,
    ) -> Result<AgentDefinitionCreateResponse, HandlerError> {
        check(stop)?;
        let distribution = self.library.project_place(request.project_id).await?;
        let _guard = self.writes.lock().await;
        check(stop)?;
        let place = DefinitionPlace {
            distribution: distribution.clone(),
            origin: DefinitionOrigin::Ours,
            project_id: request.project_id,
        };
        let (native, tool_allowlist) = if let Some(selection) = request.copy_native_from {
            let source = self.selected(selection).await?;
            if source.is_orphaned || source.fields.native.is_none() {
                return Err(changed(source.definition_id));
            }
            (
                source.fields.native.map(portable_native),
                request
                    .tool_allowlist
                    .unwrap_or(source.fields.tool_allowlist),
            )
        } else {
            (None, request.tool_allowlist.flatten())
        };
        let fields = AgentFileRecord {
            native,
            name: request.name,
            description: request.description.map_or_default(NulFreeText::into_string),
            icon: request.icon.flatten(),
            accent_hue: request.accent_hue.flatten(),
            bindings: request.bindings.into(),
            instructions: request
                .instructions
                .map_or_default(NulFreeText::into_string),
            goal: request.goal.flatten().map(NulFreeText::into_string),
            tool_allowlist,
            turn_cap: request.turn_cap.flatten(),
            hooks: request.hooks.flatten(),
            memory_scope: request.memory_scope.flatten(),
        };
        self.store
            .refuse_held_name(&place, &fields.name, &fold_name(fields.name.as_str()), None)
            .await
            .map_err(store_error)?;
        let blocked = self.settle(&place).await?;
        let root = self.current_root(&place, None, None).await?;
        let path = self
            .available_path(
                &root.folder,
                &fields.name,
                &mut HashSet::new(),
                &blocked,
                distribution.as_ref(),
            )
            .await?;
        let text = self.render_new(&place, &path, &fields)?;
        let result = async {
            let (revision, disposition) = self
                .publish_file(&root, &path, text, None, stop)
                .await?
                .ok_or_else(|| {
                    refused(AgentDefinitionRefusal::NameConflict {
                        name: fields.name.clone(),
                        existing_definition_id: None,
                    })
                })?;
            self.store
                .create(
                    place.clone(),
                    &path,
                    Some(revision),
                    fields,
                    Commit::Published(disposition),
                )
                .await
                .map_err(store_error)
        }
        .await;
        let row = match result {
            Ok(saved) => saved,
            Err(error) => return Err(after_rollback(error, self.settle(&place).await.map(drop))),
        };
        self.publish().await?;
        Ok(AgentDefinitionCreateResponse {
            definition: self.published(row.definition_id)?,
        })
    }

    /// Applies a patch, replacing the bindings and hooks whole. A reattachment keeps the
    /// original record's identity while taking the new provider file's fields.
    pub async fn update(
        &self,
        request: AgentDefinitionUpdateRequest,
        stop: &CancellationToken,
    ) -> Result<AgentDefinitionUpdateResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        check(stop)?;
        let definition_id = request.definition_id;
        let mut row = self
            .selected(AgentDefinitionSelection {
                definition_id,
                expected_updated_at: request.expected_updated_at,
                expected_orphaned: request.expected_orphaned,
                expected_source_path: request.expected_source_path,
            })
            .await?;
        require_editable(&row)?;
        let blocked = self.settle(&row.place).await?;
        let picked = request
            .reattach_file_path
            .as_ref()
            .map(|path| {
                wsl::picked(path.as_str(), row.place.distribution.as_ref())
                    .ok_or_else(|| changed(definition_id))
            })
            .transpose()?;
        if picked.is_some() && !row.is_orphaned {
            return Err(refused(AgentDefinitionRefusal::UpdateRefused {
                definition_id,
                reason: AgentDefinitionUpdateRefusedReason::NotOrphaned,
            }));
        }
        if picked.is_none() && row.is_orphaned {
            return Err(changed(definition_id));
        }
        let selected = picked.as_deref().unwrap_or(&row.source_path);
        let root = self
            .current_root(&row.place, Some(selected), Some(definition_id))
            .await?;
        let listed = root
            .listed_path(selected)
            .ok_or_else(|| changed(definition_id))?;
        let path = listed.as_path();
        if withheld(path, &blocked, row.place.distribution.is_some()) {
            return Err(changed(definition_id));
        }
        let source = self
            .read_source(&root.base, &root.folder, path, &row.place)
            .await?
            .ok_or_else(|| changed(definition_id))?;
        let discovered = if picked.is_some() {
            AgentDefinitionStore::list(&self.store.pool, None)
                .await
                .map_err(store_error)?
                .into_iter()
                .find(|saved| {
                    !saved.is_orphaned
                        && saved.place == row.place
                        && (saved.source_path.as_os_str() == path.as_os_str()
                            || saved.source_revision.as_deref() == Some(source.revision.as_str()))
                })
        } else {
            None
        };
        let expected = if picked.is_some() {
            discovered.as_ref()
        } else {
            Some(&row)
        };
        if expected
            .is_some_and(|saved| saved.source_revision.as_deref() != Some(source.revision.as_str()))
        {
            return Err(changed(definition_id));
        }
        // Only a pristine scan of the moved file may yield its provisional id.
        // Never silently drop a second record's independent edits or sidecar.
        if let Some(other) = &discovered {
            let original = self
                .read_fields(
                    Ok(source
                        .text
                        .as_deref()
                        .ok_or_else(|| refused(AgentDefinitionRefusal::Unreadable))?),
                    path,
                    &row.place,
                    None,
                    None,
                )
                .map_err(load_errors)?;
            if other.source_path.as_os_str() != path.as_os_str()
                || other.created_at != other.updated_at
                || other.fields != original
            {
                return Err(changed(definition_id));
            }
        }
        let parsed = source.text.as_deref().and_then(|text| {
            self.read_fields(Ok(text), path, &row.place, None, Some(&row.fields))
                .ok()
        });
        if picked.is_some() && parsed.is_none() {
            return Err(refused(AgentDefinitionRefusal::Unreadable));
        }
        let old = parsed
            .as_ref()
            .filter(|_| picked.is_some())
            .unwrap_or(&row.fields);
        let mut fields = AgentFileRecord {
            native: old.native.clone(),
            name: request.name.unwrap_or_else(|| old.name.clone()),
            description: request
                .description
                .map_or_else(|| old.description.clone(), NulFreeText::into_string),
            icon: request.icon.unwrap_or_else(|| old.icon.clone()),
            accent_hue: request.accent_hue.unwrap_or(old.accent_hue),
            instructions: request
                .instructions
                .map_or_else(|| old.instructions.clone(), NulFreeText::into_string),
            goal: request.goal.map_or_else(
                || old.goal.clone(),
                |goal| goal.map(NulFreeText::into_string),
            ),
            tool_allowlist: request
                .tool_allowlist
                .unwrap_or_else(|| old.tool_allowlist.clone()),
            turn_cap: request.turn_cap.unwrap_or(old.turn_cap),
            hooks: request.hooks.unwrap_or_else(|| old.hooks.clone()),
            memory_scope: request.memory_scope.unwrap_or(old.memory_scope),
            bindings: request
                .bindings
                .map_or_else(|| old.bindings.clone(), Into::into),
        };
        if picked.is_none() && fields == row.fields {
            check(stop)?;
            return Ok(AgentDefinitionUpdateResponse {
                definition: self.published(row.definition_id)?,
            });
        }
        // A provider editor can fix a missing field without replacing the rest of the
        // document. Our full-record renderer needs a complete original to do that safely.
        let can_edit =
            parsed.is_some() || matches!(row.place.origin, DefinitionOrigin::Provider(_));
        let original = source.text.as_deref().filter(|_| can_edit);
        let rendered = edited_file(path, original, &row.place, old, &fields)?;
        if let Some(text) = rendered
            .as_deref()
            .or_else(|| original.filter(|_| parsed.is_some()))
        {
            if text.len() > MAX_MESSAGE_BYTES {
                return Err(refused(AgentDefinitionRefusal::Unreadable));
            }
            let reread = self
                .read_fields(Ok(text), path, &row.place, None, Some(&fields))
                .map_err(load_errors)?;
            // The native editor removes an explicit inheritance key when the selected
            // model changes. Keep the parser's distinction between omission and inheritance.
            if let (Some(written), Some(read)) = (&mut fields.native, &reread.native) {
                written.explicit_inherit = read.explicit_inherit;
            }
            if parsed.is_none() {
                fields = reread;
            } else if fields != reread {
                return Err(refused(AgentDefinitionRefusal::Unreadable));
            }
        }
        let except = discovered
            .as_ref()
            .map_or(definition_id, |saved| saved.definition_id);
        self.store
            .refuse_held_name(
                &row.place,
                &fields.name,
                &fold_name(fields.name.as_str()),
                Some(except),
            )
            .await
            .map_err(store_error)?;
        let released = expected
            .filter(|saved| {
                fold_name(saved.fields.name.as_str()) != fold_name(fields.name.as_str())
            })
            .map(|saved| saved.fields.name.clone());
        let place = row.place.clone();
        let path = listed;
        let publishing = rendered.is_some();
        let result = async {
            let commit = if let Some(rendered) = rendered {
                let (revision, disposition) = self
                    .publish_file(&root, &path, rendered, Some(source.revision), stop)
                    .await?
                    .ok_or_else(|| changed(definition_id))?;
                row.source_revision = Some(revision);
                row.load_errors = ProviderLoadErrors::new(Vec::new()).expect("no errors");
                Commit::Published(disposition)
            } else {
                let root = self
                    .current_root(&place, Some(&path), Some(definition_id))
                    .await?;
                let reread = self
                    .read_source(&root.base, &root.folder, &path, &place)
                    .await?
                    .ok_or_else(|| changed(definition_id))?;
                if reread.revision != source.revision {
                    return Err(changed(definition_id));
                }
                row.source_revision = Some(source.revision);
                Commit::Pending(stop)
            };
            if picked.is_some() {
                self.store
                    .reattach(
                        definition_id,
                        &path,
                        row.source_revision.expect("the selection was read"),
                        fields,
                        discovered.as_ref(),
                        commit,
                    )
                    .await
                    .map_err(store_error)
            } else {
                self.store
                    .update(row, fields, commit)
                    .await
                    .map_err(store_error)
            }
        }
        .await;
        let updated = match result {
            Ok(saved) => saved,
            Err(error) if publishing => {
                let recovery = async {
                    self.settle(&place).await?;
                    self.publish().await
                }
                .await;
                return Err(after_rollback(error, recovery));
            }
            Err(error) => return Err(error),
        };
        if publishing && let Err(error) = self.settle(&place).await {
            // The record and publication committed. Retry backup cleanup on the next scan.
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "Agent backup cleanup deferred"
            );
        }
        if let Some(name) = released {
            self.released_name(&updated.place, &updated.source_path, name.as_str())
                .await?;
        }
        self.publish().await?;
        Ok(AgentDefinitionUpdateResponse {
            definition: self.published(updated.definition_id)?,
        })
    }

    /// Removes the file and record by id, or only the orphaned record. Memory stays in place.
    pub async fn delete(
        &self,
        request: AgentDefinitionSelection,
        stop: &CancellationToken,
    ) -> Result<AgentDefinitionDeleteResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        check(stop)?;
        let row = self.selected(request).await?;
        require_editable(&row)?;
        self.settle(&row.place).await?;
        let root = self
            .current_root(
                &row.place,
                (!row.is_orphaned).then_some(row.source_path.as_path()),
                Some(row.definition_id),
            )
            .await?;
        let removal = self
            .store
            .delete(
                &self.library.spawner,
                &row,
                &root.base,
                self.approval(&root, &row.source_path, stop),
            )
            .await
            .map_err(store_error);
        // The unlink can have succeeded even when its flush or receipt failed.
        // Reconcile first and publish the current list even if recovery must retry.
        let refresh = if row.is_orphaned {
            Ok(())
        } else {
            self.released_name(&row.place, &row.source_path, row.fields.name.as_str())
                .await
        };
        let published = self.publish().await;
        let refreshed = match refresh {
            Ok(()) => published,
            Err(error) => Err(after_rollback(error, published)),
        };
        if let Err(error) = removal {
            return Err(after_rollback(error, refreshed));
        }
        refreshed?;
        Ok(AgentDefinitionDeleteResponse {
            deleted: True::default(),
        })
    }

    /// Names are labels. A rename may have freed a label while its old file still exists.
    pub(super) async fn available_path(
        &self,
        folder: &Path,
        name: &ToolName,
        selected: &mut HashSet<String>,
        blocked: &[PathBuf],
        place: Option<&WslPlace>,
    ) -> Result<PathBuf, HandlerError> {
        if withheld(folder, blocked, place.is_some()) {
            return Err(refused(AgentDefinitionRefusal::Unreadable));
        }
        // Every created definition can be exported or copied to another system.
        let stem = PathRules::Windows.safe_file_name(name.as_str());
        let mut number = 1_usize;
        let mut suffix = String::new();
        loop {
            // Keep the full label in the record even if the file needs a shorter stem.
            let limit = MAX_ATOMIC_FILE_NAME_BYTES - ".md".len() - suffix.len();
            let candidate = format!("{}{suffix}", &stem[..stem.floor_char_boundary(limit)]);
            let path = wsl::child(place, folder, &format!("{candidate}.md"));
            if !withheld(&path, blocked, place.is_some())
                && selected.insert(fold_name(&candidate))
                && !wsl::execute(
                    &self.library.spawner,
                    place,
                    vec![],
                    wsl::Exists(path.clone()),
                )
                .await?
            {
                return Ok(path);
            }
            number += 1;
            suffix = format!("-{number}");
        }
    }
}
