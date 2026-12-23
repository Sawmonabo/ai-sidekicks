//! File edits preserve provider-owned keys. A failed database write restores the file the
//! editor opened, before the watcher can publish a change.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sidekicks_contracts::agent::definition::refusal::AgentDefinitionUpdateRefusedReason;
use sidekicks_contracts::agent::definition::requests::{
    AgentDefinitionCreateRequest, AgentDefinitionCreateResponse, AgentDefinitionDeleteRequest,
    AgentDefinitionDeleteResponse, AgentDefinitionUpdateRequest, AgentDefinitionUpdateResponse,
};
use sidekicks_contracts::agent::definition::{AgentDefinitionScope, ToolName};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::wire::True;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::file::atomic_write::rewrite_file_in_place;

use super::files::write_file;
use super::{DefinitionRegistry, internal, refused, store_error};
use crate::definition::file::AgentFileRecord;
use crate::definition::file::NEW_AGENT_FILE_MODE;
use crate::definition::file::ours::new_file;
use crate::definition::store::{AgentDefinitionStore, DefinitionOrigin, DefinitionPlace};
use crate::errors::AgentDefinitionRefusal;
use crate::wsl::{self, Descriptors, Work};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::Spawner;

#[derive(Serialize, Deserialize)]
pub(crate) enum Edit {
    Read(PathBuf),
    Create(PathBuf, Box<AgentFileRecord>, AgentDefinitionScope),
    Update(
        PathBuf,
        Box<(DefinitionPlace, AgentFileRecord, AgentFileRecord)>,
    ),
    Restore(PathBuf, String),
    Remove(PathBuf),
}

impl Work for Edit {
    const KIND: wsl::Kind = wsl::Kind::Write;
    type Output = (PathBuf, String);

    async fn run(self, _: Descriptors) -> Result<Self::Output, HandlerError> {
        let path = match self {
            Self::Read(path) => {
                let text = tokio::fs::read_to_string(&path).await.map_err(internal)?;
                return Ok((path, text));
            }
            Self::Create(folder, fields, scope) => {
                let path = available_path(&folder, &fields.name, &mut HashSet::new()).await?;
                make_file(&path, &fields, scope).await?;
                path
            }
            Self::Update(path, edit) => {
                let (place, old, fields) = *edit;
                let before = tokio::fs::read_to_string(&path).await.map_err(internal)?;
                write_file(&path, &place, &old, &fields)
                    .await
                    .map_err(internal)?;
                return Ok((path, before));
            }
            Self::Restore(path, before) => {
                rewrite_file_in_place(&path, before, NEW_AGENT_FILE_MODE)
                    .await
                    .map_err(internal)?;
                path
            }
            Self::Remove(path) => {
                remove_created(std::slice::from_ref(&path)).await?;
                path
            }
        };
        Ok((path, String::new()))
    }
}

pub(in crate::definition) async fn remove(
    spawner: &Spawner,
    place: Option<&WslPlace>,
    path: &Path,
) -> Result<(), HandlerError> {
    wsl::execute(spawner, place, vec![], Edit::Remove(path.to_owned()))
        .await
        .map(drop)
}

impl DefinitionRegistry {
    /// Creates a product-owned file at the requested scope. Existing files are never overwritten.
    pub async fn create(
        &self,
        request: AgentDefinitionCreateRequest,
    ) -> Result<AgentDefinitionCreateResponse, HandlerError> {
        let distribution = self.library.project_place(request.project_id).await?;
        let _guard = self.writes.lock().await;
        let place = DefinitionPlace {
            distribution: distribution.clone(),
            origin: DefinitionOrigin::Ours,
            project_id: request.project_id,
        };
        let root = self
            .roots()
            .await?
            .into_iter()
            .find(|root| root.place == place)
            .ok_or_else(|| {
                DomainError::new(
                    "This project is no longer attached.",
                    RefusalCode::ProjectNotFound,
                )
            })?;
        let fields = AgentFileRecord {
            name: request.name,
            description: request.description.unwrap_or_default(),
            icon: request.icon.flatten(),
            accent_hue: request.accent_hue.flatten(),
            bindings: request.bindings.into(),
            instructions: request.instructions.unwrap_or_default(),
            goal: request.goal.flatten(),
            tool_allowlist: request.tool_allowlist.flatten(),
            turn_cap: request.turn_cap.flatten(),
            hooks: request.hooks.flatten(),
            memory_scope: request.memory_scope.flatten(),
        };
        self.store
            .refuse_held_name(&place, &fields.name, &fold_name(fields.name.as_str()), None)
            .await
            .map_err(store_error)?;
        let scope = request.scope.unwrap_or(AgentDefinitionScope::Global);
        let (path, _) = wsl::execute(
            &self.library.spawner,
            distribution.as_ref(),
            vec![],
            Edit::Create(root.folder, Box::new(fields.clone()), scope),
        )
        .await?;
        let row = match self.store.create(place, &path, fields).await {
            Ok(row) => row,
            Err(error) => {
                remove(&self.library.spawner, distribution.as_ref(), &path).await?;
                return Err(store_error(error));
            }
        };
        self.publish().await?;
        Ok(AgentDefinitionCreateResponse {
            definition: self.entry(row, &self.library.visibility())?,
        })
    }

    /// Applies a patch, replacing the bindings and hooks whole. A reattachment keeps the
    /// original record's identity while taking the new provider file's fields.
    pub async fn update(
        &self,
        request: AgentDefinitionUpdateRequest,
    ) -> Result<AgentDefinitionUpdateResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        let definition_id = request.definition_id;
        let row = AgentDefinitionStore::read_existing(&self.store.pool, definition_id)
            .await
            .map_err(store_error)?;
        if matches!(row.place.origin, DefinitionOrigin::Plugin(_)) {
            return Err(refused(AgentDefinitionRefusal::UpdateRefused {
                definition_id,
                reason: AgentDefinitionUpdateRefusedReason::PluginReadOnly,
            }));
        }
        let distribution = row.place.distribution.as_ref();
        let picked = request
            .reattach_file_path
            .as_ref()
            .map(|path| {
                wsl::picked(path.as_str(), distribution)
                    .ok_or_else(|| internal("Choose a file in the same agent folder."))
            })
            .transpose()?;
        let reattach = picked.as_deref();
        let (old, path, discovered) = if let Some(path) = reattach {
            if !row.is_orphaned {
                return Err(refused(AgentDefinitionRefusal::UpdateRefused {
                    definition_id,
                    reason: AgentDefinitionUpdateRefusedReason::NotOrphaned,
                }));
            }
            if path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
                || !self
                    .roots()
                    .await?
                    .iter()
                    .any(|root| root.place == row.place && root.contains(path))
            {
                return Err(internal("Choose a file in the same agent folder."));
            }
            let old = self
                .read_fields(path, &row.place, None, Some(&row.fields))
                .await
                .map_err(|_load_errors| refused(AgentDefinitionRefusal::Unreadable))?;
            let discovered = AgentDefinitionStore::list(&self.store.pool, None)
                .await
                .map_err(store_error)?
                .into_iter()
                .find(|saved| {
                    !saved.is_orphaned && saved.place == row.place && saved.source_path == path
                });
            (old, path, discovered)
        } else {
            (row.fields.clone(), row.source_path.as_path(), None)
        };
        let fields = AgentFileRecord {
            name: request.name.unwrap_or_else(|| old.name.clone()),
            description: request
                .description
                .unwrap_or_else(|| old.description.clone()),
            icon: request.icon.unwrap_or_else(|| old.icon.clone()),
            accent_hue: request.accent_hue.unwrap_or(old.accent_hue),
            instructions: request
                .instructions
                .unwrap_or_else(|| old.instructions.clone()),
            goal: request.goal.unwrap_or_else(|| old.goal.clone()),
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
        let backup = if old != fields && (!row.is_orphaned || reattach.is_some()) {
            let (_, before) = wsl::execute(
                &self.library.spawner,
                distribution,
                vec![],
                Edit::Update(
                    path.to_owned(),
                    Box::new((row.place.clone(), old, fields.clone())),
                ),
            )
            .await?;
            Some(before)
        } else {
            None
        };
        let result = if reattach.is_some() {
            self.store
                .reattach(definition_id, path, fields, discovered.as_ref())
                .await
        } else {
            self.store.update(definition_id, fields).await
        };
        let updated = match result {
            Ok(saved) => saved,
            Err(error) => {
                if let Some(before) = backup {
                    wsl::execute(
                        &self.library.spawner,
                        distribution,
                        vec![],
                        Edit::Restore(path.to_owned(), before),
                    )
                    .await?;
                }
                return Err(store_error(error));
            }
        };
        self.publish().await?;
        Ok(AgentDefinitionUpdateResponse {
            definition: self.entry(updated, &self.library.visibility())?,
        })
    }

    /// Removes the file and record by id, or only the orphaned record. Memory stays in place.
    pub async fn delete(
        &self,
        request: AgentDefinitionDeleteRequest,
    ) -> Result<AgentDefinitionDeleteResponse, HandlerError> {
        let _guard = self.writes.lock().await;
        self.store
            .delete(&self.library.spawner, request.definition_id)
            .await
            .map_err(store_error)?;
        self.publish().await?;
        Ok(AgentDefinitionDeleteResponse {
            deleted: True::default(),
        })
    }
}

/// Names are labels. A rename may have freed a label while its old file still exists.
pub(super) async fn available_path(
    folder: &Path,
    name: &ToolName,
    selected: &mut HashSet<String>,
) -> Result<PathBuf, HandlerError> {
    let stem = name.as_str().replace(['/', '\\', ':'], "-");
    let mut candidate = stem.clone();
    let mut suffix = 1;
    loop {
        let path = folder.join(format!("{candidate}.md"));
        if selected.insert(fold_name(&candidate))
            && !tokio::fs::try_exists(&path).await.map_err(internal)?
        {
            return Ok(path);
        }
        suffix += 1;
        candidate = format!("{stem}-{suffix}");
    }
}

pub(super) async fn make_file(
    path: &Path,
    fields: &AgentFileRecord,
    scope: AgentDefinitionScope,
) -> Result<(), HandlerError> {
    let parent = path
        .parent()
        .ok_or_else(|| internal("An agent file needs a folder."))?;
    tokio::fs::create_dir_all(parent).await.map_err(internal)?;
    let text = new_file(path, fields, scope).map_err(internal)?;
    let target = path.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        sidekicks_platforms::create_file_atomically(
            &target,
            text.as_bytes(),
            NEW_AGENT_FILE_MODE,
            sidekicks_platforms::LeftoverSweep::Unswept,
        )
    })
    .await
    .map_err(internal)?;
    if let Err(error) = result {
        return Err(
            if error.failure.kind() == std::io::ErrorKind::AlreadyExists
                && error.removal_failure.is_none()
            {
                refused(AgentDefinitionRefusal::NameConflict {
                    name: fields.name.clone(),
                    existing_definition_id: None,
                })
            } else {
                internal(error)
            },
        );
    }
    let folder = parent.to_path_buf();
    if let Err(error) =
        tokio::task::spawn_blocking(move || sidekicks_platforms::flush_folder(&folder))
            .await
            .map_err(internal)?
    {
        remove_created(&[path.to_path_buf()]).await?;
        return Err(internal(error));
    }
    Ok(())
}

pub(super) async fn remove_created(paths: &[PathBuf]) -> Result<(), HandlerError> {
    let mut failures = Vec::new();
    for path in paths {
        if let Err(error) = tokio::fs::remove_file(path).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            failures.push(format!("{} ({error})", path.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(internal(failures.join(", ")))
    }
}
