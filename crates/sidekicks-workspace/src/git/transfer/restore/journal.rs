//! Record the exact entry before publishing its name. A completed checkpoint
//! supersedes this log. A torn final line never authorized a publication.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_platforms::{FileFacts, HeldFolder, create_new_file, file_facts_of, file_mode_of};
use sidekicks_std::file::clone_or_copy::CopyRoot;

use super::{
    Content, GIT_OUTPUT_MAX_BYTES, INDEX, InstallationFiles, Inventory, Selection, TransferError,
    WorkspacePayload,
    copy::FileIdentity,
    files, objects,
    stage::{self, StagedFolder},
};

const LOG: &str = "workspace-progress";

// The template-free repository has at most 128 short relative names.
pub(super) const CHAT_LIMIT: usize = 128 * 2048;

/// Check the entire selection before importing objects or publishing a folder.
/// Reserve the larger of a checkpoint entry and its journal line, counting shared parents once.
pub(super) fn preflight(
    target: &Path,
    inventory: &Inventory,
    listing: Vec<u8>,
    payload: &WorkspacePayload,
    chat: bool,
) -> Result<Selection, TransferError> {
    // Includes map separators, a full-width serialized FileFacts or directory
    // and parent generations (including 32-byte handles), and framing.
    const FILE: usize = 288;
    const DIRECTORY: usize = 832;

    if inventory.head.is_none()
        && (inventory.execution.is_some()
            || inventory.pack.is_some()
            || inventory.excluded.is_some()
            || !inventory.lfs.is_empty()
            || files::open(payload.path(), Path::new(INDEX))?.is_some())
    {
        return Err(TransferError::Invalid);
    }
    let index = objects::parse_index(&listing)?;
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
    let mut paths = BTreeSet::new();
    for entry in &inventory.files {
        super::super::payload::canceled(&payload.cancel)?;
        let path = files::relative(&entry.path)?;
        if !paths.insert(path.to_owned()) {
            return Err(TransferError::Invalid);
        }
        if let Content::File { permissions, .. } = &entry.content {
            if *permissions > 0o777 || *permissions & 0o400 == 0 {
                return Err(TransferError::Invalid);
            }
            reserve(path, true)?;
        } else if !index.contains_key(&entry.path) {
            // Only an indexed path can represent a working-tree deletion.
            return Err(TransferError::Invalid);
        }
    }
    if let Some(path) = &inventory.execution {
        let directory = files::relative(path)?;
        reserve(directory, false)?;
        if directory.ancestors().any(|parent| paths.contains(parent)) {
            return Err(TransferError::Invalid);
        }
    }
    // In component order a parent file immediately precedes its first descendant.
    // Neither a staged path nor a working file can also serve as a directory.
    if index
        .keys()
        .any(|path| !paths.contains(Path::new(path.as_str())))
        || paths
            .iter()
            .zip(paths.iter().skip(1))
            .any(|(path, next)| next.starts_with(path))
    {
        return Err(TransferError::Invalid);
    }
    Ok(Selection {
        listing,
        index,
        paths,
    })
}

#[derive(Serialize, Deserialize)]
enum Publication {
    File(FilesystemPath, FileIdentity, u32),
    Folder(PathBuf, StagedFolder),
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
        identity: FileIdentity,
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
            let stage = StagedFolder::create(&self.payload, staging)?;
            self.journal.append(
                local,
                &Publication::Folder(directory.to_owned(), stage.clone()),
            )?;
            self.payload.check()?;
            stage.finish(staging, directory, false, None)?;
            stage::settle(&self.payload, staging)?;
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
                Publication::File(path, identity, mode) => {
                    let Some((file, current)) = files::open(&self.target, files::relative(&path)?)?
                    else {
                        continue;
                    };
                    if !identity.matches(&file, current)?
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
