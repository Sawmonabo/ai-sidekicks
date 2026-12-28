//! Whole-folder saves. Every path, name and revision is decided before the journal is opened.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::skill::{
    SkillCreateRequest, SkillEntryResponse, SkillFileChange, SkillListEntry, SkillNameTakenDetails,
    SkillPathRefusedReason, SkillUpdateRequest, SkillWriteRefusedReason,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::yaml::{FrontMatterEdit, edit_front_matter};
use tokio::sync::OwnedMutexGuard;

use super::folder::{ENTRY, body_start, checked_file, inventory, read_entry_prefix};
use super::name::{destination, folder_name};
use super::record::{Record, read_creation};
use super::refusal::{internal, missing, path_refused, unreadable, write_refused};
use super::{Refresh, Root, SkillLibrary};
use crate::wsl::{self, Descriptors, Work};

mod apply;
mod paths;

pub(crate) use apply::{Apply, Finish, Publish, Reserve};
pub(super) use apply::{Pending, is_temporary};

#[derive(Serialize, Deserialize)]
struct Original {
    record: Record,
    revision: NonEmptyText,
}

#[derive(Serialize, Deserialize)]
struct Change {
    source: Option<PathBuf>,
    destination: Option<PathBuf>,
    text: Option<String>,
    keep_body_at: Option<u64>,
}

impl SkillLibrary {
    /// Creates a folder of ours, reusing the first answer for the same creation key.
    pub async fn create(
        self: &Arc<Self>,
        request: SkillCreateRequest,
    ) -> Result<SkillEntryResponse, HandlerError> {
        let place = self.project_place(request.project_id).await?;
        let roots = Arc::clone(&self.roots).lock_owned().await;
        let key = request.client_idempotency_key.as_str().to_owned();
        let hash = request_hash(&request)?;
        if let Some((id, previous)) = read_creation(&self.reads, key.clone()).await? {
            if previous != hash {
                return Err(DomainError::new(
                    "This request already created a different skill.",
                    RefusalCode::SkillIdempotencyConflict,
                )
                .into());
            }
            return Ok(SkillEntryResponse {
                skill: self.entry(id)?,
            });
        }
        let folder = destination(
            self,
            &roots,
            request.project_id,
            request.name.as_str(),
            true,
            &self.list().skills,
        )
        .await?;
        if let Some(id) = request.project_id
            && !self.attached(place.as_ref()).await?.iter().any(|project| {
                project.project_id == id && folder.starts_with(&project.canonical_root)
            })
        {
            return Err(DomainError::new(
                "This project is no longer attached.",
                RefusalCode::ProjectNotFound,
            )
            .into());
        }
        let mut record = Record::new(folder.clone(), place.clone(), None, request.project_id);
        self.apply_switches(&mut record, request.availability_changes.as_ref())?;
        let name = folder_name(&folder);
        self.check_name(name, &record.availability(&self.descriptors))?;
        record.key = Some(key);
        record.hash = Some(hash);
        record.icon = request.icon.flatten();
        let source = format!(
            "---\nname: {}\ndescription: {}\n---\n{}",
            serde_json::to_string(name).map_err(internal)?,
            serde_json::to_string(request.description.as_str()).map_err(internal)?,
            request.body
        );
        let prepare = Prepare {
            record,
            pending: Vec::new(),
            edit: Edit::Create {
                files: request.files.unwrap_or_default(),
                source,
            },
        };
        self.save(roots, prepare, vec![folder]).await
    }

    /// Saves an edit only against the revision that the editor read.
    pub async fn update(
        self: &Arc<Self>,
        request: SkillUpdateRequest,
    ) -> Result<SkillEntryResponse, HandlerError> {
        let roots = Arc::clone(&self.roots).lock_owned().await;
        let (entry, mut record) = self.editable(request.skill_id).await?;
        let place = record.place.clone();
        if record.orphaned {
            return Err(missing());
        }
        let old = record.folder.clone();
        if record.project.is_some()
            && !self.attached(place.as_ref()).await?.iter().any(|project| {
                Some(project.project_id) == record.project
                    && old.starts_with(&project.canonical_root)
            })
        {
            return Err(missing());
        }
        self.apply_switches(&mut record, request.availability_changes.as_ref())?;
        let target = if let Some(name) = &request.name
            && name.as_str() != entry.name.as_str()
        {
            if record.provider.is_some() {
                return Err(write_refused(SkillWriteRefusedReason::NameReadOnly));
            }
            let folder =
                destination(self, &roots, record.project, name.as_str(), false, &[]).await?;
            if folder != old
                && (wsl::execute(
                    &self.spawner,
                    place.as_ref(),
                    vec![],
                    wsl::Exists(folder.clone()),
                )
                .await?
                    || self
                        .list()
                        .skills
                        .iter()
                        .any(|row| row.place == place && Self::folder(row) == folder))
            {
                return Err(name_taken(&folder, place));
            }
            if folder != old || folder_name(&folder) != entry.name.as_str() {
                self.check_name(
                    folder_name(&folder),
                    &record.availability(&self.descriptors),
                )?;
            }
            folder
        } else {
            old.clone()
        };
        let prepare = Prepare {
            record,
            pending: self.pending_folders(place.as_ref()).await?,
            edit: Edit::Update(Box::new((entry, request, target.clone()))),
        };
        self.save(roots, prepare, vec![old, target]).await
    }

    async fn save(
        self: &Arc<Self>,
        mut roots: OwnedMutexGuard<Vec<Root>>,
        request: Prepare,
        paths: Vec<PathBuf>,
    ) -> Result<SkillEntryResponse, HandlerError> {
        let id = request.record.id;
        let place = request.record.place.clone();
        let prepared = wsl::execute(&self.spawner, place.as_ref(), vec![], request).await?;
        // Once a write starts, keep admission through settlement and refresh even
        // if the requesting connection disappears during a blocking file call.
        let library = Arc::clone(self);
        tokio::spawn(async move {
            match prepared {
                Prepared::Unchanged => {}
                Prepared::Record(record) => {
                    library
                        .writer
                        .write(vec![record.save()])
                        .await
                        .map_err(internal)?;
                }
                Prepared::Files(plan) => library.apply(*plan).await?,
            }
            library
                .reload(&mut roots, place.as_ref(), Refresh::Files(paths))
                .await?;
            Ok(SkillEntryResponse {
                skill: library.entry(id)?,
            })
        })
        .await
        .map_err(internal)?
    }
}

/// Checks a complete folder edit on the disk that holds it.
#[derive(Serialize, Deserialize)]
pub(crate) struct Prepare {
    record: Record,
    pending: Vec<Pending>,
    edit: Edit,
}

#[derive(Serialize, Deserialize)]
enum Edit {
    Create {
        files: Vec<sidekicks_contracts::skill::SkillFileWrite>,
        source: String,
    },
    Update(Box<(SkillListEntry, SkillUpdateRequest, PathBuf)>),
}

/// Only file edits need a journal on the disk that holds the folder.
#[derive(Serialize, Deserialize)]
pub(crate) enum Prepared {
    /// A retry of the edit already committed.
    Unchanged,
    /// Switches or icon only, even for a read-only directory.
    Record(Box<Record>),
    /// Folder edits and the record that belongs with them.
    Files(Box<Apply>),
}

impl Work for Prepare {
    const KIND: wsl::Kind = wsl::Kind::Prepare;
    type Output = Prepared;
    async fn run(self, _: Descriptors) -> Result<Self::Output, HandlerError> {
        tokio::task::spawn_blocking(move || {
            let Self {
                mut record,
                pending,
                edit,
            } = self;
            let (before, changes) = match edit {
                Edit::Create { files, source } => {
                    let checked = &record.folder;
                    let files = files.into_iter().map(SkillFileChange::Write).collect();
                    paths::ensure_contained(checked).map_err(|_error| {
                        path_refused(folder_name(checked), SkillPathRefusedReason::EscapesFolder)
                    })?;
                    let mut changes = paths::check(checked, &[], files, vec![])?;
                    changes.push(Change {
                        source: None,
                        destination: Some(ENTRY.into()),
                        text: Some(source),
                        keep_body_at: None,
                    });

                    (None, changes)
                }
                Edit::Update(input) => {
                    let (entry, request, destination) = *input;
                    let edit_hash = request_hash(&request)?;
                    if pending.iter().any(|folder| folder.disputed(&record.folder))
                        || paths::ensure_contained(&record.folder).is_err()
                    {
                        return Err(write_refused(SkillWriteRefusedReason::FolderChanged));
                    }
                    let listed = inventory(&record)?;
                    let revision = listed.revision;
                    if record.last_update.as_ref() == Some(&update_key(&edit_hash, &revision)) {
                        return Ok(Prepared::Unchanged);
                    }
                    if revision != request.expected_revision {
                        return Err(write_refused(SkillWriteRefusedReason::FolderChanged));
                    }
                    // Outside edits can leave the front matter and folder with different names.
                    let new_name = request
                        .name
                        .as_ref()
                        .filter(|typed| typed.as_str() != entry.name.as_str())
                        .map(|_| folder_name(&destination))
                        .filter(|name| {
                            destination != record.folder || *name != entry.name.as_str()
                        });
                    let description = (entry.description.as_deref().unwrap_or_default()
                        != request.description)
                        .then_some(request.description.as_str());
                    let has_entry_edit =
                        new_name.is_some() || description.is_some() || request.body.is_some();
                    if !has_entry_edit
                        && request.files.is_empty()
                        && request.removed_paths.is_empty()
                    {
                        // The icon contributes to the folder revision, the switches do not.
                        let revision = if record.icon == request.icon {
                            revision
                        } else {
                            record.icon = request.icon;
                            inventory(&record)?.revision
                        };
                        record.last_update = Some(update_key(&edit_hash, &revision));
                        return Ok(Prepared::Record(Box::new(record)));
                    }
                    let mut changes = paths::check(
                        &record.folder,
                        &listed.files,
                        request.files,
                        request.removed_paths,
                    )?;
                    if has_entry_edit {
                        let (text, keep_body_at) = edited_entry(
                            &mut checked_file(&record.folder, ENTRY)?,
                            new_name,
                            description,
                            request.body.as_deref(),
                        )?;
                        changes.push(Change {
                            source: Some(ENTRY.into()),
                            destination: Some(ENTRY.into()),
                            text: Some(text),
                            keep_body_at,
                        });
                    }
                    let original = Original {
                        record: record.clone(),
                        revision,
                    };
                    record.icon = request.icon;
                    record.last_update = Some(edit_hash);

                    record.folder = destination;
                    (Some(original), changes)
                }
            };
            Ok(Prepared::Files(Box::new(Apply::plan(
                before, record, changes,
            )?)))
        })
        .await
        .map_err(internal)?
    }
}

fn update_key(hash: &str, revision: &NonEmptyText) -> String {
    format!("{hash}:{}", revision.as_str())
}

fn request_hash(request: &impl serde::Serialize) -> Result<String, HandlerError> {
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, request).map_err(internal)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn name_taken(path: &Path, place: Option<WslPlace>) -> HandlerError {
    let Ok(folder_path) = FilesystemPath::new(path.to_string_lossy().into_owned()) else {
        return path_refused(folder_name(path), SkillPathRefusedReason::EscapesFolder);
    };
    DomainError::new(
        format!("A skill already uses {}.", path.display()),
        RefusalCode::SkillNameTaken,
    )
    .with_detail(SkillNameTakenDetails { folder_path, place })
    .into()
}

/// The replacement text and, when only the header changed, the saved body to stream after it.
/// A malformed header or an unreadable entry fails the edit.
pub(super) fn edited_entry(
    input: &mut std::fs::File,
    name: Option<&str>,
    description: Option<&str>,
    body: Option<&str>,
) -> Result<(String, Option<u64>), HandlerError> {
    let source = read_entry_prefix(input)?;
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
        // A header-only file can end at the closing fence. Keep new instructions off that line.
        if !header.is_empty() && !header.ends_with('\n') && !text.is_empty() {
            if !header.ends_with('\r') && header.contains("\r\n") {
                header.push('\r');
            }
            header.push('\n');
        }
        header.push_str(text);
    }
    Ok((header, keep_body_at))
}
