//! Record the exact entry before publishing its name. A completed checkpoint
//! supersedes this log. A torn final line never authorized a publication.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, create_new_file, file_facts_of,
    file_mode_of, rename_without_replacing,
};
use sidekicks_std::file::clone_or_copy::CopyRoot;

use super::{
    Content, GIT_OUTPUT_MAX_BYTES, InstallationFiles, Inventory, TransferError, WorkspacePayload,
    files,
};

const LOG: &str = "workspace-progress";

// The template-free repository has at most 128 short relative names.
pub(super) const CHAT_LIMIT: usize = 128 * 2048;

/// Reserve the larger of a checkpoint entry and its journal line, including
/// escaped names. Count shared parent paths once. An oversized selection must
/// be refused before publishing even the first file or creating a chat.
pub(super) fn preflight(
    target: &Path,
    inventory: &Inventory,
    payload: &WorkspacePayload,
    chat: bool,
) -> Result<(), TransferError> {
    // Includes map separators, a full-width serialized FileFacts or directory
    // generation (including its 32-byte handle), and publication framing.
    const FILE: usize = 288;
    const DIRECTORY: usize = 448;
    // Two absolute names, the stage suffix, root, inventory and index proofs.
    let stage = serde_json::to_vec(target)?.len() + 64;
    let mut used = 4096 + 2 * stage + if chat { CHAT_LIMIT } else { 0 };
    let mut parents = BTreeSet::new();
    let mut reserve = |path: &Path, file: bool| -> Result<(), TransferError> {
        if file {
            used += FILE + serde_json::to_vec(path)?.len();
        }
        for directory in path.ancestors().skip(usize::from(file)) {
            if directory.as_os_str().is_empty() || !parents.insert(directory.to_owned()) {
                break;
            }
            used += DIRECTORY + stage + serde_json::to_vec(&target.join(directory))?.len();
            if used > GIT_OUTPUT_MAX_BYTES {
                return Err(TransferError::Unsupported);
            }
        }
        if used > GIT_OUTPUT_MAX_BYTES {
            return Err(TransferError::Unsupported);
        }
        Ok(())
    };
    for entry in &inventory.files {
        super::super::payload::canceled(&payload.cancel)?;
        if matches!(entry.content, Content::File { .. }) {
            reserve(files::relative(&entry.path)?, true)?;
        }
    }
    if let Some(path) = &inventory.execution {
        reserve(files::relative(path)?, false)?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
enum Publication {
    File(FilesystemPath, EntryIdentity, u32),
    Folder(PathBuf, StagedFolder),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct StagedFolder {
    pub(super) path: PathBuf,
    pub(super) identity: DirectoryIdentity,
}

impl StagedFolder {
    pub(super) fn create(parent: &Path) -> io::Result<Self> {
        let held = HeldFolder::open(parent)?;
        let name = format!(".incoming-{}", mint_uuid_v7());
        let path = parent.join(&name);
        // Rollback claims require an owner-controlled directory even on
        // systems where ordinary directory creation allows group writes.
        let child = held.create_held_private_child(parent, name.as_ref())?;
        let identity = DirectoryIdentity::read(&path)?;
        child.require_identity(&path, identity)?;
        held.flush(parent)?;
        Ok(Self { path, identity })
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

pub(super) fn remove_file(
    root: &CopyRoot,
    path: &Path,
    facts: FileFacts,
    digest: &Sha256Hex,
) -> io::Result<()> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let Some(parent) = root.folder_if_present(folder)? else {
        return Ok(());
    };
    let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    parent.remove_retiring_file(folder, name, facts, |_, file, current| {
        if files::digest(file.try_clone()?, current)? != *digest {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    })?;
    parent.flush(folder)
}

pub(super) fn remove_local(root: &CopyRoot, path: &Path, facts: FileFacts) -> io::Result<()> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = root.folder(folder)?;
    root.remove_copy(path, facts)?;
    parent.flush(folder)
}

#[derive(Default)]
pub(super) struct Journal {
    file: Option<File>,
    length: usize,
}

impl Journal {
    fn append(&mut self, local: &Path, change: &Publication) -> io::Result<()> {
        let bytes = serde_json::to_vec(change)?;
        self.length += bytes.len() + 1;
        if self.length > GIT_OUTPUT_MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.file.is_none() {
            let held = HeldFolder::open(local)?;
            self.file = Some(create_new_file(&local.join(LOG), 0o600)?);
            held.flush(local)?;
        }
        let file = self.file.as_mut().ok_or(io::ErrorKind::NotFound)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        let (_, saved) = files::open(local, Path::new(LOG))?.ok_or(io::ErrorKind::NotFound)?;
        if saved.identity != file_facts_of(file)?.identity || saved.size != self.length as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub(super) fn file(
        &mut self,
        local: &Path,
        path: &FilesystemPath,
        identity: EntryIdentity,
        mode: u32,
    ) -> io::Result<()> {
        self.append(local, &Publication::File(path.clone(), identity, mode))
    }
}

impl InstallationFiles {
    pub(super) fn ensure_directory(&mut self, folder: &Path) -> Result<HeldFolder, TransferError> {
        let local = self.receipt_path.parent().ok_or(TransferError::Invalid)?;
        let mut missing = Vec::new();
        let mut path = folder;
        while path != self.target {
            if !path.starts_with(&self.target) {
                return Err(TransferError::Invalid);
            }
            if let Some(identity) = self.receipt.directories.get(path) {
                self.root.folder(path)?.require_identity(path, *identity)?;
                break;
            }
            missing.push(path);
            path = path.parent().ok_or(TransferError::Invalid)?;
        }
        self.root
            .folder(&self.target)?
            .require_identity(&self.target, self.receipt.root)?;
        for directory in missing.into_iter().rev() {
            self.payload.check()?;
            self.root
                .folder(directory.parent().ok_or(TransferError::Invalid)?)?;
            let staging = self.target.parent().ok_or(TransferError::Invalid)?;
            let stage = StagedFolder::create(staging)?;
            self.journal.append(
                local,
                &Publication::Folder(directory.to_owned(), stage.clone()),
            )?;
            self.payload.check()?;
            stage.finish(staging, directory, false, None)?;
            self.receipt
                .directories
                .insert(directory.to_owned(), stage.identity);
        }
        Ok(self.root.folder(folder)?)
    }

    pub(super) fn recover(&mut self, abort: bool) -> Result<(), TransferError> {
        let local = self.receipt_path.parent().ok_or(TransferError::Invalid)?;
        let Some((file, facts)) = files::open(local, Path::new(LOG))? else {
            return Ok(());
        };
        if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
            return Err(TransferError::Invalid);
        }
        let mut bytes = Vec::new();
        (&file).take(facts.size).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != facts.size || file_facts_of(&file)? != facts {
            return Err(TransferError::Conflict);
        }
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            if !line.ends_with(b"\n") {
                break;
            }
            self.payload.check()?;
            match serde_json::from_slice::<Publication>(line)? {
                Publication::Folder(path, stage) => {
                    let parent = path.parent().ok_or(TransferError::Invalid)?;
                    self.root.folder(parent)?;
                    if stage.finish(
                        self.target.parent().ok_or(TransferError::Invalid)?,
                        &path,
                        abort,
                        None,
                    )? {
                        self.receipt.directories.insert(path, stage.identity);
                    }
                }
                Publication::File(path, id, mode) => {
                    let Some((file, current)) = files::open(&self.target, files::relative(&path)?)?
                    else {
                        continue;
                    };
                    if current.identity != id
                        || file_mode_of(&file)? != mode
                        || self
                            .receipt
                            .files
                            .get(&path)
                            .is_some_and(|saved| *saved != current)
                    {
                        return Err(TransferError::Conflict);
                    }
                    // The normal restore and undo paths also compare the inventory digest.
                    let target = self.target.join(files::relative(&path)?);
                    let parent = target.parent().ok_or(TransferError::Invalid)?;
                    self.root.folder(parent)?.flush(parent)?;
                    self.receipt.files.insert(path, current);
                }
            }
        }
        drop(file);
        self.payload.check()?;
        self.receipt.write(&self.receipt_path, &self.payload)?;
        remove_local(&CopyRoot::open(local)?, &local.join(LOG), facts)?;
        Ok(())
    }

    pub(super) fn commit(&mut self) -> Result<(), TransferError> {
        self.payload.check()?;
        self.receipt.write(&self.receipt_path, &self.payload)?;
        let journal = std::mem::take(&mut self.journal);
        if let Some(file) = journal.file {
            let id = file_facts_of(&file)?.identity;
            drop(file);
            let local = self.receipt_path.parent().ok_or(TransferError::Invalid)?;
            let (_, facts) = files::open(local, Path::new(LOG))?.ok_or(TransferError::Conflict)?;
            if facts.identity != id {
                return Err(TransferError::Conflict);
            }
            remove_local(&CopyRoot::open(local)?, &local.join(LOG), facts)?;
        }
        Ok(())
    }
}
