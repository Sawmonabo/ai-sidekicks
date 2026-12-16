//! Whole-folder saves. Every path, name and revision is decided before the journal is opened.

use std::path::{Path, PathBuf};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::skill::{
    SkillCreateRequest, SkillEntryResponse, SkillFileChange, SkillListEntry, SkillNameTakenDetails,
    SkillPathRefusedReason, SkillUpdateRequest, SkillWriteRefusedReason,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::yaml::{FrontMatterEdit, edit_front_matter};

use super::folder::{ENTRY, body_start, entry_text, inventory};
use super::name::{destination, folder_name};
use super::record::{Record, read_records};
use super::refusal::{internal, missing, path_refused, unreadable, write_refused};
use super::{Refresh, SkillLibrary};

mod apply;
mod paths;

pub(super) use apply::is_temporary;

struct Original {
    record: Record,
    revision: NonEmptyText,
}

struct Change {
    source: Option<PathBuf>,
    destination: Option<PathBuf>,
    text: Option<String>,
    keep_body_at: Option<u64>,
}

impl SkillLibrary {
    /// Creates a folder of ours, reusing the first answer for the same creation key.
    pub async fn create(
        &self,
        request: SkillCreateRequest,
    ) -> Result<SkillEntryResponse, HandlerError> {
        let mut roots = self.roots.lock().await;
        let key = request.client_idempotency_key.as_str().to_owned();
        let hash = request_hash(&request)?;
        let records = read_records(&self.reads).await?;
        if let Some(prior) = records
            .values()
            .find(|record| record.key.as_ref() == Some(&key))
        {
            if prior.hash.as_ref() != Some(&hash) {
                return Err(DomainError::new(
                    "This request already created a different skill.",
                    RefusalCode::SkillIdempotencyConflict,
                )
                .into());
            }
            return Ok(SkillEntryResponse {
                skill: self.entry(prior.id)?,
            });
        }
        let folder = destination(
            &roots,
            request.project_id,
            request.name.as_str(),
            true,
            &self.list().skills,
        )
        .await?;
        if let Some(id) = request.project_id
            && !self.attached().await?.iter().any(|project| {
                project.project_id == id && folder.starts_with(&project.canonical_root)
            })
        {
            return Err(DomainError::new(
                "This project is no longer attached.",
                RefusalCode::ProjectNotFound,
            )
            .into());
        }
        let mut record = Record::new(folder.clone(), None, request.project_id);
        let name = folder_name(&folder);
        self.check_name(name, &record.availability(&self.providers))?;
        record.key = Some(key);
        record.hash = Some(hash);
        record.icon = request.icon.flatten();
        let source = format!(
            "---\nname: {}\ndescription: {}\n---\n{}",
            serde_json::to_string(name).map_err(internal)?,
            serde_json::to_string(request.description.as_str()).map_err(internal)?,
            request.body
        );
        let checked = folder.clone();
        let changes = tokio::task::spawn_blocking(move || {
            let files = request
                .files
                .unwrap_or_default()
                .into_iter()
                .map(SkillFileChange::Write)
                .collect();
            paths::ensure_contained(&checked).map_err(|_error| {
                path_refused(folder_name(&checked), SkillPathRefusedReason::EscapesFolder)
            })?;
            let mut changes = paths::check(&checked, &[], files, vec![])?;
            changes.push(Change {
                source: None,
                destination: Some(ENTRY.into()),
                text: Some(source),
                keep_body_at: None,
            });
            Ok::<_, HandlerError>(changes)
        })
        .await
        .map_err(internal)??;
        let id = record.id;
        self.apply(None, record, changes).await?;
        self.reload(&mut roots, Refresh::Files(vec![folder]))
            .await?;
        Ok(SkillEntryResponse {
            skill: self.entry(id)?,
        })
    }

    /// Saves an edit only against the revision that the editor read.
    pub async fn update(
        &self,
        request: SkillUpdateRequest,
    ) -> Result<SkillEntryResponse, HandlerError> {
        let mut roots = self.roots.lock().await;
        let (entry, mut record) = self.editable(request.skill_id).await?;
        if record.orphaned {
            return Err(missing());
        }
        let old = record.folder.clone();
        if record.project.is_some()
            && !self.attached().await?.iter().any(|project| {
                Some(project.project_id) == record.project
                    && old.starts_with(&project.canonical_root)
            })
        {
            return Err(missing());
        }
        let target = if let Some(name) = &request.name
            && name.as_str() != entry.name.as_str()
        {
            if record.provider.is_some() {
                return Err(write_refused(SkillWriteRefusedReason::NameReadOnly));
            }
            let folder = destination(&roots, record.project, name.as_str(), false, &[]).await?;
            if folder != old {
                if tokio::fs::try_exists(&folder).await.map_err(internal)?
                    || self
                        .list()
                        .skills
                        .iter()
                        .any(|row| Self::folder(row) == folder)
                {
                    return Err(name_taken(&folder));
                }
                self.check_name(folder_name(&folder), &record.availability(&self.providers))?;
            }
            folder
        } else {
            old.clone()
        };
        let destination = target.clone();
        let edit_hash = request_hash(&request)?;
        let id = record.id;
        let prepared = tokio::task::spawn_blocking(move || {
            if paths::ensure_contained(&record.folder).is_err() {
                return Err(write_refused(SkillWriteRefusedReason::FolderChanged));
            }
            let (files, revision) = inventory(&record)?;
            if record.last_update.as_deref()
                == Some(format!("{}:{}", edit_hash, revision.as_str()).as_str())
            {
                return Ok(None);
            }
            if revision != request.expected_revision {
                return Err(write_refused(SkillWriteRefusedReason::FolderChanged));
            }
            let mut changes =
                paths::check(&record.folder, &files, request.files, request.removed_paths)?;
            let new_name = (destination != record.folder).then(|| folder_name(&destination));
            let description = (entry.description.as_deref().unwrap_or_default()
                != request.description)
                .then_some(request.description.as_str());
            if new_name.is_some() || description.is_some() || request.body.is_some() {
                changes.push(entry_change(&entry, new_name, description, request.body)?);
            }
            let original = Original {
                record: record.clone(),
                revision,
            };
            record.icon = request.icon;
            record.last_update = Some(edit_hash);
            Ok::<_, HandlerError>(Some((original, changes, record)))
        })
        .await
        .map_err(internal)??;
        let Some((original, changes, mut record)) = prepared else {
            self.reload(&mut roots, Refresh::Files(vec![old])).await?;
            return Ok(SkillEntryResponse {
                skill: self.entry(id)?,
            });
        };
        record.folder = target.clone();
        self.apply(Some(original), record, changes).await?;
        self.reload(&mut roots, Refresh::Files(vec![old, target]))
            .await?;
        Ok(SkillEntryResponse {
            skill: self.entry(id)?,
        })
    }
}

fn request_hash(request: &impl serde::Serialize) -> Result<String, HandlerError> {
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, request).map_err(internal)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn name_taken(path: &Path) -> HandlerError {
    let Ok(folder_path) = FilesystemPath::new(path.to_string_lossy().into_owned()) else {
        return path_refused(folder_name(path), SkillPathRefusedReason::EscapesFolder);
    };
    DomainError::new(
        format!("A skill already uses {}.", path.display()),
        RefusalCode::SkillNameTaken,
    )
    .with_detail(SkillNameTakenDetails {
        folder_path,
        place: None,
    })
    .into()
}

fn entry_change(
    entry: &SkillListEntry,
    name: Option<&str>,
    description: Option<&str>,
    body: Option<String>,
) -> Result<Change, HandlerError> {
    let source = entry_text(SkillLibrary::folder(entry))?;
    let start = body_start(&source);
    let mut edits = Vec::new();
    if let Some(name) = name {
        edits.push(FrontMatterEdit::Set {
            key: "name",
            value: name.into(),
        });
    }
    if let Some(description) = description {
        edits.push(FrontMatterEdit::Set {
            key: "description",
            value: description.into(),
        });
    }
    let mut header = source[..start].to_owned();
    if !edits.is_empty() {
        if header.is_empty() {
            header.push_str("---\n---\n");
        }
        header = edit_front_matter(&header, &edits, None).map_err(|_error| unreadable())?;
    }
    let keep_body_at = body.is_none().then_some(start as u64);
    if let Some(text) = body {
        header.push_str(&text);
    }
    Ok(Change {
        source: Some(ENTRY.into()),
        destination: Some(ENTRY.into()),
        text: Some(header),
        keep_body_at,
    })
}
