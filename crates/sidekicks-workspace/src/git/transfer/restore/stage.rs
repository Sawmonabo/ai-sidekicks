//! At most one unpublished folder is in progress. Reserve its name before
//! creation and record its generation before Git or a publication log can use
//! it. Keep that evidence through a canceled setup or a torn journal append.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{
    ConditionalWrite, DirectoryIdentity, FileFacts, HeldFolder, file_facts_of,
    rename_without_replacing,
};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use tokio_util::sync::CancellationToken;

use super::{
    GIT_OUTPUT_MAX_BYTES, TransferError, WorkspacePayload, chat, files, journal, write_record,
};

const MARKER: &str = "workspace-stage";

#[derive(Serialize, Deserialize)]
struct Holding {
    path: PathBuf,
    parent: DirectoryIdentity,
    identity: Option<DirectoryIdentity>,
    chat: Option<chat::Repository>,
}

impl Holding {
    fn write(
        &self,
        payload: &WorkspacePayload,
        publication: ConditionalWrite<'_>,
    ) -> Result<(), TransferError> {
        let local = payload.path().parent().ok_or(TransferError::Invalid)?;
        write_record(
            payload,
            &local.join(MARKER),
            &HeldFolder::open(local)?,
            self,
            publication,
        )?;
        Ok(())
    }

    fn read(
        payload: &WorkspacePayload,
        parent: &Path,
    ) -> Result<Option<(Self, File, FileFacts)>, TransferError> {
        payload.check()?;
        let local = payload.path().parent().ok_or(TransferError::Invalid)?;
        let Some((file, facts)) = files::open(local, Path::new(MARKER))? else {
            return Ok(None);
        };
        if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
            return Err(TransferError::Invalid);
        }
        let saved: Self = serde_json::from_reader(io::BufReader::new((&file).take(facts.size)))?;
        if file_facts_of(&file)? != facts
            || saved.path.parent() != Some(parent)
            || !saved
                .path
                .file_name()
                .and_then(|part| part.to_str())
                .is_some_and(|part| part.starts_with(".incoming-"))
            || saved.parent.is_ambiguous()
        {
            return Err(TransferError::Conflict);
        }
        HeldFolder::open(parent)?.require_identity(parent, saved.parent)?;
        Ok(Some((saved, file, facts)))
    }
}

/// After replay, either the rename has consumed the stage or only this
/// reservation identifies it. A name without the generation never authorizes
/// cleanup. Unverified Git contents likewise keep both folder and marker.
pub(super) fn settle(payload: &WorkspacePayload, parent: &Path) -> Result<(), TransferError> {
    let Some((holding, file, facts)) = Holding::read(payload, parent)? else {
        return Ok(());
    };
    let root = CopyRoot::open(parent)?;
    let selected = root.folder(parent)?;
    selected.require_identity(parent, holding.parent)?;
    if let Some(child) = root.folder_if_present(&holding.path)? {
        let identity = holding
            .identity
            .filter(|id| !id.is_ambiguous())
            .ok_or(TransferError::Conflict)?;
        child.require_identity(&holding.path, identity)?;
        if let Some(repository) = holding.chat {
            repository.undo(&holding.path)?;
        }
        if root
            .folder(&holding.path)?
            .entry_names()?
            .next()
            .transpose()?
            .is_some()
        {
            return Err(TransferError::Conflict);
        }
        child.remove_empty(&holding.path)?;
    }
    selected.flush(parent)?;
    payload.check()?;
    let local = payload.path().parent().ok_or(TransferError::Invalid)?;
    drop(file);
    journal::remove_local(&CopyRoot::open(local)?, &local.join(MARKER), facts)?;
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct StagedFolder {
    pub(super) path: PathBuf,
    pub(super) identity: DirectoryIdentity,
    parent: DirectoryIdentity,
}

impl StagedFolder {
    pub(super) fn create(payload: &WorkspacePayload, parent: &Path) -> Result<Self, TransferError> {
        settle(payload, parent)?;
        let held = HeldFolder::open(parent)?;
        let generation = DirectoryIdentity::read(parent)?;
        if generation.is_ambiguous() {
            return Err(TransferError::Unsupported);
        }
        held.require_identity(parent, generation)?;
        let name = format!(".incoming-{}", mint_uuid_v7());
        let path = parent.join(&name);
        let mut intent = Holding {
            path: path.clone(),
            parent: generation,
            identity: None,
            chat: None,
        };
        intent.write(payload, ConditionalWrite::Create(0o600))?;
        let (saved, file, _) = Holding::read(payload, parent)?.ok_or(TransferError::Conflict)?;
        if saved.path != path
            || saved.parent != generation
            || saved.identity.is_some()
            || saved.chat.is_some()
        {
            return Err(TransferError::Conflict);
        }
        payload.check()?;
        let child = held.create_held_private_child(parent, name.as_ref())?;
        let identity = DirectoryIdentity::read(&path)?;
        child.require_identity(&path, identity)?;
        // Finish the ownership write even when the request stops after mkdir.
        let mut proof = payload.clone();
        proof.cancel = CancellationToken::new();
        intent.identity = Some(identity);
        if let Err(error) = intent.write(&proof, ConditionalWrite::Replace(&file)) {
            child.remove_empty(&path)?;
            held.flush(parent)?;
            return Err(error);
        }
        held.flush(parent)?;
        if identity.is_ambiguous() {
            child.remove_empty(&path)?;
            held.flush(parent)?;
            return Err(TransferError::Unsupported);
        }
        Ok(Self {
            path,
            identity,
            parent: generation,
        })
    }

    pub(super) fn record_chat(
        &self,
        proof: &WorkspacePayload,
        repository: &chat::Repository,
    ) -> Result<(), TransferError> {
        let parent = self.path.parent().ok_or(TransferError::Invalid)?;
        let (mut holding, file, _) =
            Holding::read(proof, parent)?.ok_or(TransferError::Conflict)?;
        if holding.path != self.path
            || holding.identity != Some(self.identity)
            || holding.parent != self.parent
            || holding.chat.is_some()
        {
            return Err(TransferError::Conflict);
        }
        holding.chat = Some(repository.clone());
        holding.write(proof, ConditionalWrite::Replace(&file))
    }

    // The name in the receipt can point to either side of the atomic rename.
    // Remove a canceled stage only when it is still our original empty directory.
    pub(super) fn finish(
        &self,
        staging: &Path,
        target: &Path,
        abort: bool,
        chat: Option<&super::chat::Repository>,
    ) -> Result<bool, TransferError> {
        let parent = target.parent().ok_or(TransferError::Invalid)?;
        if self.path.parent() != Some(staging) {
            return Err(TransferError::Conflict);
        }
        let root = CopyRoot::open(staging)?;
        let source = root.folder(staging)?;
        source.require_identity(staging, self.parent)?;
        let destination = root.folder(parent)?;
        if let Some(held) = root.folder_if_present(&self.path)? {
            held.require_identity(&self.path, self.identity)?;
            if abort {
                if let Some(chat) = chat {
                    chat.undo(&self.path)?;
                }
                held.remove_empty(&self.path)?;
                source.flush(staging)?;
                return Ok(false);
            }
            if let Some(chat) = chat {
                chat.verify(&self.path)?;
            }
            for name in held.entry_names()? {
                if chat.is_none() || name? != crate::git::GIT_ENTRY_NAME {
                    return Err(TransferError::Conflict);
                }
            }
            root.folder(&self.path)?
                .require_identity(&self.path, self.identity)?;
            destination.require_named_entry(parent)?;
            rename_without_replacing(&self.path, target)?;
        }
        destination.flush(parent)?;
        if staging != parent {
            source.flush(staging)?;
        }
        let Some(held) = root.folder_if_present(target)? else {
            if abort {
                return Ok(false);
            }
            return Err(TransferError::Conflict);
        };
        held.require_identity(target, self.identity)?;
        Ok(true)
    }
}
