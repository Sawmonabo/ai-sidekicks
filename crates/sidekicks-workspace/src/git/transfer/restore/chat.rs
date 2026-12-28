//! Initialize a fresh private chat repository before publishing the mount root.
//! Only the receiver's local receipt can authorize removal of its Git metadata.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_platforms::{DirectoryIdentity, FileFacts, HeldFolder, entry_identity};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use tokio_util::sync::CancellationToken;

use super::{
    GIT_OUTPUT_MAX_BYTES, GitRunner, RECEIPT, StagedFolder, TransferError, WorkspacePayload, files,
    journal,
};
use crate::git::GIT_ENTRY_NAME;
use crate::managed::service::init_repository;

#[derive(Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub(super) struct Repository {
    folders: BTreeMap<PathBuf, DirectoryIdentity>,
    files: BTreeMap<PathBuf, (FileFacts, Sha256Hex)>,
}

impl Repository {
    /// Git runs only after the private stage is recoverable. A completed
    /// init records its metadata before publication or a cancellation reply.
    pub(super) async fn prepare(
        git: &GitRunner,
        payload: &WorkspacePayload,
        target: &Path,
    ) -> Result<Option<(StagedFolder, Self)>, TransferError> {
        let parent = target.parent().ok_or(TransferError::Invalid)?.to_owned();
        let owner = payload.clone();
        let stage = tokio::task::spawn_blocking(move || {
            owner.check()?;
            let local = owner.path().parent().ok_or(TransferError::Invalid)?;
            if files::open(local, Path::new(RECEIPT))?.is_some() {
                return Ok::<_, TransferError>(None);
            }
            let stage = StagedFolder::create(&owner, &parent)?;
            Ok(Some(stage))
        })
        .await??;
        let Some(stage) = stage else { return Ok(None) };
        payload.check()?;
        init_repository(git, None, &stage.path).await?;
        // Cancellation after Git exits must still leave a complete rollback proof.
        let mut owner = payload.clone();
        owner.cancel = CancellationToken::new();
        tokio::task::spawn_blocking(move || {
            owner.check()?;
            let selected = HeldFolder::open(&stage.path)?;
            selected.require_identity(&stage.path, stage.identity)?;
            let repository = Self::read(&stage.path, true)?;
            if serde_json::to_vec(&repository)?.len() > journal::CHAT_LIMIT {
                return Err(TransferError::Unsupported);
            }
            selected.flush(&stage.path)?;
            stage.record_chat(&owner, &repository)?;
            Ok(Some((stage, repository)))
        })
        .await?
    }

    fn read(root: &Path, flush: bool) -> Result<Self, TransferError> {
        let selection = CopyRoot::open(root)?;
        let mut result = Self::default();
        let mut pending = vec![PathBuf::from(GIT_ENTRY_NAME)];
        let mut remaining = GIT_OUTPUT_MAX_BYTES as u64;
        while let Some(relative) = pending.pop() {
            let folder = root.join(&relative);
            let held = selection.folder(&folder)?;
            let identity = DirectoryIdentity::read(&folder)?;
            held.require_identity(&folder, identity)?;
            if flush {
                held.restrict_generated_folder(&folder)?;
            } else {
                held.require_retirement_access(&folder)?;
            }
            // An empty, template-free repository has only a handful of entries.
            for entry in selection.folder(&folder)?.entry_names()? {
                if result.files.len() + result.folders.len() + pending.len() >= 128 {
                    return Err(TransferError::Conflict);
                }
                let key = relative.join(entry?);
                if entry_identity(&root.join(&key))?.is_folder {
                    pending.push(key);
                    continue;
                }
                let (file, facts) = files::open(root, &key)?.ok_or(TransferError::Conflict)?;
                remaining = remaining
                    .checked_sub(facts.size)
                    .ok_or(TransferError::Conflict)?;
                if flush {
                    let name = Path::new(key.file_name().ok_or(TransferError::Invalid)?);
                    held.flush_regular_file(&folder, name, facts.identity)?;
                }
                result
                    .files
                    .insert(key, (facts, files::digest(file, facts)?));
            }
            held.require_identity(&folder, identity)?;
            result.folders.insert(relative, identity);
        }
        if flush {
            for (path, identity) in result.folders.iter().rev() {
                let path = root.join(path);
                let held = selection.folder(&path)?;
                held.require_identity(&path, *identity)?;
                held.flush(&path)?;
            }
        }
        Ok(result)
    }

    pub(super) fn verify(&self, root: &Path) -> Result<(), TransferError> {
        if Self::read(root, false)? != *self {
            return Err(TransferError::Conflict);
        }
        Ok(())
    }

    /// Absent entries may have been removed by an interrupted rollback. Never
    /// recursively delete a repository or unlink a modified or unrelated file.
    pub(super) fn undo(&self, root: &Path) -> Result<(), TransferError> {
        let selection = CopyRoot::open(root)?;
        if selection
            .folder_if_present(&root.join(GIT_ENTRY_NAME))?
            .is_none()
        {
            return Ok(());
        }
        let mut remaining = Self::read(root, false)?;
        if remaining
            .folders
            .iter()
            .any(|(key, identity)| self.folders.get(key) != Some(identity))
        {
            return Err(TransferError::Conflict);
        }
        // An interrupted rename may have changed both the name and ctime.
        // Validate the whole listing before resuming any removal.
        for (key, (saved, digest)) in &self.files {
            let folder = key.parent().ok_or(TransferError::Invalid)?;
            let path = root.join(folder);
            let Some(parent) = selection.folder_if_present(&path)? else {
                continue;
            };
            let name = Path::new(key.file_name().ok_or(TransferError::Invalid)?);
            if let Some(actual) = parent.retiring_file_name(&path, name, *saved)?
                && remaining
                    .files
                    .remove(&folder.join(actual))
                    .as_ref()
                    .map(|(_, hash)| hash)
                    != Some(digest)
            {
                return Err(TransferError::Conflict);
            }
        }
        if !remaining.files.is_empty() {
            return Err(TransferError::Conflict);
        }
        for (key, (saved, digest)) in &self.files {
            journal::remove_file(&selection, &root.join(key), *saved, digest)?;
        }
        for (key, identity) in remaining.folders.iter().rev() {
            let path = root.join(key);
            if let Some(held) = selection.folder_if_present(&path)? {
                let parent = path.parent().ok_or(TransferError::Invalid)?;
                let selected = selection.folder(parent)?;
                held.require_identity(&path, *identity)?;
                held.remove_empty_in(&selected, &path)?;
                selected.flush(parent)?;
            }
        }
        Ok(())
    }
}
