//! Intent lives in the daemon database. A private backup stays beside the original,
//! and is useful only when its handle, parent and bytes match the recorded evidence.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{ConditionalWrite, EntryIdentity, HeldFolder, open_file_identity};
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::DatabaseWriter;
use tokio_util::sync::CancellationToken;

use super::scan::{Root, parent_folder};
use super::source::{Edit, read_selected, remove_selected, still_selected};
use super::{DefinitionRegistry, internal};
use crate::definition::store::{AgentDefinitionStore, DefinitionPlace};
use crate::library_writes::Operation;
use crate::skill::SkillLibrary;
use crate::wsl;

/// The entry identity and content digest required before a staged file can be removed.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Staged {
    identity: EntryIdentity,
    digest: String,
}

impl Staged {
    pub(super) fn new(identity: EntryIdentity, bytes: &[u8]) -> Self {
        Self {
            identity,
            digest: blake3::hash(bytes).to_hex().to_string(),
        }
    }

    fn matches(&self, selected: &FileSnapshot) -> io::Result<bool> {
        Ok(open_file_identity(selected.file())? == self.identity
            && blake3::hash(&selected.bytes).to_hex().as_str() == self.digest)
    }
}

/// The original file and its private folder, replacement and access evidence.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Backup {
    pub(super) target: Staged,
    pub(super) folder: EntryIdentity,
    pub(super) file: Staged,
    pub(super) access: String,
}

/// The disk facts recorded before the host authorizes a change.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Evidence {
    /// A new entry can be removed only if it is still the staged file.
    Create {
        /// The original parent directory identity.
        parent: EntryIdentity,
        /// The staged entry authorized for publication.
        target: Staged,
    },
    /// Recovery can restore the original or discard the verified backup.
    Replace {
        /// The original parent directory identity.
        parent: EntryIdentity,
        /// Identities and digests for the original and replacement.
        backup: Backup,
    },
    /// Recovery checks whether the original entry survived an interrupted deletion.
    Delete {
        /// The original parent directory identity.
        parent: EntryIdentity,
        /// Fingerprint of the entry selected for deletion.
        revision: String,
        /// The record to detach if the original file is gone.
        definition_id: AgentDefinitionId,
    },
}

/// The confirmed outcome of an edit or recovery on the owning disk.
#[derive(Serialize, Deserialize)]
pub(crate) enum Receipt {
    /// Publication succeeded with this source revision.
    Published(String),
    /// The selected source was removed and its directory flushed.
    Removed,
    /// Recovery finished without requiring a record change.
    Settled,
    /// The selected source is gone and its record must be orphaned.
    Detached,
}

pub(super) fn access(parent: &HeldFolder, file: &FileSnapshot) -> io::Result<String> {
    let access = parent
        .replacement_access(file.file())?
        .ok_or(io::ErrorKind::PermissionDenied)?;
    let mut digest = blake3::Hasher::new();
    serde_json::to_writer(&mut digest, &access)?;
    Ok(digest.finalize().to_hex().to_string())
}

pub(super) fn private_copy(held: &HeldFolder, folder: &Path) -> io::Result<Option<FileSnapshot>> {
    held.verify_private_run_folder(folder)?;
    FileSnapshot::read_isolated_checked(held, &folder.join("original"), MAX_MESSAGE_BYTES, |file| {
        held.verify_private_file(folder, file)
    })
}

#[derive(Serialize, Deserialize)]
struct Journal {
    place: DefinitionPlace,
    path: PathBuf,
    evidence: Option<Evidence>,
}

impl Operation for Journal {
    const KIND: &'static str = "definition";
}

pub(super) fn backup_path(folder: &Path, id: &str, distribution: Option<&WslPlace>) -> PathBuf {
    wsl::child(distribution, folder, &format!(".sidekicks-{id}.bak"))
}

#[derive(Clone)]
struct Selection {
    library: Option<Arc<SkillLibrary>>,
    writer: Arc<DatabaseWriter>,
    place: DefinitionPlace,
    base: PathBuf,
    path: PathBuf,
}

/// The host keeps the caller's token and the selected location, even on guest writes.
#[derive(Clone)]
pub(crate) struct Approval {
    pub(super) id: String,
    stop: CancellationToken,
    selection: Arc<Selection>,
}

impl Approval {
    pub(in crate::definition) fn new(
        library: Option<Arc<SkillLibrary>>,
        writer: Arc<DatabaseWriter>,
        place: DefinitionPlace,
        base: &Path,
        path: &Path,
        stop: &CancellationToken,
    ) -> Self {
        Self {
            id: mint_uuid_v7().to_string(),
            stop: stop.clone(),
            selection: Arc::new(Selection {
                library,
                writer,
                place,
                base: base.to_owned(),
                path: path.to_owned(),
            }),
        }
    }

    /// Whether the caller has withdrawn approval.
    pub(crate) fn canceled(&self) -> bool {
        self.stop.is_cancelled()
    }

    fn journal(&self, evidence: Option<Evidence>) -> Journal {
        Journal {
            place: self.selection.place.clone(),
            path: self.selection.path.clone(),
            evidence,
        }
    }

    /// Reserve this source before handing a guest any work. Only a later
    /// approval containing staged evidence permits publication or unlinking.
    pub(crate) async fn reserve(&self) -> Result<PathBuf, HandlerError> {
        if self.canceled() {
            return Err(HandlerError::Canceled);
        }
        self.journal(None)
            .prepare(
                &self.selection.writer,
                &self.id,
                self.selection.place.distribution.as_ref(),
            )
            .await?;
        Ok(wsl::definition_owner(&self.id))
    }

    /// Record any new evidence and verify the selected project and caller before proceeding.
    /// Return false on cancellation or a changed mount. Propagate database failures.
    pub(crate) async fn check(&self, evidence: Option<Evidence>) -> Result<bool, HandlerError> {
        if self.canceled() {
            return Ok(false);
        }
        let selection = &self.selection;
        if let Some(evidence) = evidence {
            let selected = self.journal(Some(evidence));
            if selection.place.distribution.is_some() {
                self.journal(None)
                    .advance(&selection.writer, &self.id, &selected)
                    .await?;
            } else {
                selected.prepare(&selection.writer, &self.id, None).await?;
            }
        }
        if let Some(id) = selection.place.project_id {
            let projects = selection
                .library
                .as_ref()
                .ok_or_else(|| internal("Missing project library"))?
                .projects();
            let Some(project) = projects.read_project_root(id).await.map_err(internal)? else {
                return Ok(false);
            };
            if project.canonical_root.as_os_str() != selection.base.as_os_str()
                || projects
                    .folder_health()
                    .is_folder_gone(project.repo_mount_id)
                || sidekicks_workspace::wsl::distribution_place(project.place.as_ref())
                    != selection.place.distribution.as_ref()
            {
                return Ok(false);
            }
        }
        Ok(!self.canceled())
    }

    pub(in crate::definition) fn commit(&self, replacement: bool) -> WriteStatement {
        if replacement {
            Journal::commit(&self.id)
        } else {
            Journal::forget(&self.id)
        }
    }
}

impl DefinitionRegistry {
    pub(super) fn approval(&self, root: &Root, path: &Path, stop: &CancellationToken) -> Approval {
        Approval::new(
            Some(self.library.clone()),
            self.store.writer.clone(),
            root.place.clone(),
            &root.base,
            path,
            stop,
        )
    }

    pub(super) async fn recover(
        &self,
        distribution: Option<&WslPlace>,
        roots: &[Root],
    ) -> Result<Vec<PathBuf>, HandlerError> {
        let mut pending = Journal::pending(&self.store.pool, distribution).await?;
        let mut unconfirmed = HashSet::new();
        if distribution.is_some() {
            let mut refresh = false;
            for (id, job, _) in &pending {
                if uuid::Uuid::parse_str(id).is_err() {
                    return Err(internal("Invalid saved agent write"));
                }
                let owner = wsl::definition_owner(id);
                if let Err(error) =
                    sidekicks_platforms::wsl::confirm_writes(&self.library.spawner, Some(&owner))
                        .await
                {
                    tracing::warn!(%error, "Agent write still awaiting guest confirmation");
                    unconfirmed.insert(id.clone());
                } else if job.evidence.is_none() {
                    // Approval can advance a reservation while receipt retirement waits.
                    refresh = true;
                }
            }
            if refresh {
                pending = Journal::pending(&self.store.pool, distribution).await?;
            }
        }
        let mut completed = Vec::new();
        let mut blocked = Vec::new();
        let mut releasing = Vec::new();
        for (id, job, committed) in pending {
            if job.place.distribution.as_ref() != distribution
                || uuid::Uuid::parse_str(&id).is_err()
            {
                return Err(internal("Invalid saved agent write"));
            }
            if matches!(&job.evidence, None | Some(Evidence::Replace { .. }))
                && let Some(folder) = parent_folder(&job.path, distribution.is_some())
            {
                blocked.push(backup_path(folder, &id, distribution));
            }
            if unconfirmed.contains(&id) {
                if !committed {
                    blocked.push(job.path);
                }
                continue;
            }
            let Some(evidence) = job.evidence else {
                // No final approval, so no operation could have changed the source.
                releasing.push(job.path);
                completed.push(Journal::forget(&id));
                continue;
            };
            let Some(root) = roots
                .iter()
                .find(|root| root.place == job.place && root.contains(&job.path))
            else {
                // Detached projects and unavailable volumes keep their intent for reattachment.
                if !committed {
                    blocked.push(job.path);
                }
                continue;
            };
            let approval = self.approval(root, &job.path, &CancellationToken::new());
            let delete = match &evidence {
                Evidence::Delete { definition_id, .. } => Some(*definition_id),
                Evidence::Create { .. } | Evidence::Replace { .. } => None,
            };
            let task = Edit::Recover(
                root.base.clone(),
                job.path.clone(),
                id.clone(),
                evidence,
                committed,
            );
            let result = wsl::edit(&self.library.spawner, distribution, task, approval)
                .await
                .and_then(|receipt| {
                    receipt.ok_or_else(|| internal("The agent folder changed during recovery."))
                });
            if result.is_ok() && !committed {
                releasing.push(job.path.clone());
            }
            match result {
                Ok(Receipt::Settled) => completed.push(Journal::forget(&id)),
                Ok(Receipt::Detached) => {
                    let definition_id =
                        delete.ok_or_else(|| internal("Unexpected agent deletion receipt"))?;
                    completed.push(AgentDefinitionStore::orphan(definition_id, &job.path));
                    completed.push(Journal::forget(&id));
                }
                Ok(_) => return Err(internal("Unexpected agent recovery receipt")),
                // Only a private backup remains. Retry without blocking the saved definition.
                Err(error) if committed => tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Agent backup cleanup deferred"
                ),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "Agent source withheld pending recovery"
                    );
                    blocked.push(job.path);
                }
            }
        }
        if !completed.is_empty()
            && let Err(error) = self.store.writer.write(completed).await
        {
            // SQLite kept the intents. Only unresolved records must wait for the retry.
            blocked.extend(releasing);
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "Agent recovery records retained for retry"
            );
        }
        Ok(blocked)
    }

    pub(super) async fn settle(
        &self,
        place: &DefinitionPlace,
    ) -> Result<Vec<PathBuf>, HandlerError> {
        let roots = self.roots().await?;
        self.recover(place.distribution.as_ref(), &roots).await
    }
}

impl Evidence {
    pub(super) fn settle(
        &self,
        base: &Path,
        path: &Path,
        id: &str,
        committed: bool,
        mut ready: impl FnMut() -> bool,
    ) -> io::Result<Receipt> {
        let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = HeldFolder::open_stored(base, folder)?;
        let selected = match self {
            Self::Create { parent, .. }
            | Self::Replace { parent, .. }
            | Self::Delete { parent, .. } => *parent,
        };
        if parent.identity()? != selected {
            return Err(io::ErrorKind::NotFound.into());
        }
        match self {
            Self::Delete { revision, .. } => {
                // Never resume an unlink. A lost receipt may have been followed by
                // another file taking this name. Keep its own record independent.
                parent.flush(folder)?;
                if !ready() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let original = match read_selected(&parent, path)? {
                    Some(file) => {
                        super::source::fingerprint(&parent, &file)? == *revision
                            && still_selected(base, path, &parent, &file)?
                    }
                    None => false,
                };
                if !original {
                    return Ok(Receipt::Detached);
                }
            }
            Self::Replace { backup, .. } => {
                backup.settle(base, path, id, &parent, committed, ready)?;
            }
            Self::Create { target, .. } => {
                if !committed
                    && let Some(file) = read_selected(&parent, path)?
                    && open_file_identity(file.file())? == target.identity
                {
                    if !target.matches(&file)? {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if !remove_selected(base, path, &parent, &file, &mut ready)? {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                }
                parent.flush(folder)?;
            }
        }
        Ok(Receipt::Settled)
    }
}

impl Backup {
    fn settle(
        &self,
        base: &Path,
        path: &Path,
        id: &str,
        parent: &HeldFolder,
        committed: bool,
        mut ready: impl FnMut() -> bool,
    ) -> io::Result<()> {
        let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let backup = backup_path(folder, id, None);
        let held = match HeldFolder::open_stored(base, &backup) {
            Ok(held) if held.identity()? == self.folder => Some(held),
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let prior = held
            .as_ref()
            .map(|held| private_copy(held, &backup))
            .transpose()?
            .flatten();
        if let Some(file) = &prior
            && !self.file.matches(file)?
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if !committed {
            let file = read_selected(parent, path)?.ok_or(io::ErrorKind::NotFound)?;
            if access(parent, &file)? != self.access {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if self.target.matches(&file)? {
                let original = prior.as_ref().ok_or(io::ErrorKind::NotFound)?;
                let current = || {
                    Ok(still_selected(base, path, parent, &file)?
                        && access(parent, &file)? == self.access)
                };
                if write_and_flush_while(
                    path,
                    &original.bytes,
                    parent,
                    ConditionalWrite::ReplacePreservingAccess(file.file()),
                    current,
                    || ready() && current().unwrap_or(false),
                )
                .map_err(io::Error::other)?
                .is_none()
                {
                    return Err(io::ErrorKind::Interrupted.into());
                }
            } else if blake3::hash(&file.bytes).to_hex().as_str() != self.file.digest {
                // A later edit belongs to the user. Retain both copies and the intent.
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        parent.flush(folder)?;
        if let Some(held) = held {
            if let Some(saved) = prior
                && !remove_selected(base, &backup.join("original"), &held, &saved, &mut ready)?
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            held.flush(&backup)?;
            held.remove_empty(&backup)?;
            parent.flush(folder)?;
        }
        Ok(())
    }
}
