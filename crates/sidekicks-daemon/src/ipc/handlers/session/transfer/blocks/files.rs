//! Only fixed operation-owned names can be opened. Neither endpoint follows a path
//! into the working tree or opens a payload through a link.

use std::fs::File;
use std::io;
use std::path::PathBuf;

use sha2::{Digest as _, Sha256};
use sidekicks_artifact::payload_store::{ChunkRange, ContentHash, VerifiedChunks};
use sidekicks_platforms::FileFacts;

use super::{
    Block, CancellationToken, HandlerError, Number, Sha256Hex, StoredTree, changed, check_cancel,
    disk, storage,
};

pub(super) fn relative(key: &str) -> Result<PathBuf, HandlerError> {
    let path: PathBuf = key.split('/').collect();
    if key.contains('\\') || key.split('/').any(str::is_empty) || !storage::allowed(&path) {
        return Err(changed());
    }
    Ok(path)
}

pub(super) fn extent(block: &Block) -> Result<Option<ChunkRange>, HandlerError> {
    if block.size == Number::ZERO
        && block.index == Number::ZERO
        && block.whole.as_ref() == Some(&block.digest)
        && raw_digest(&block.digest) == <[u8; 32]>::from(Sha256::digest([]))
    {
        return Ok(None);
    }
    VerifiedChunks::range(block.size.get(), block.index.get())
        .map(Some)
        .ok_or_else(changed)
}

pub(super) fn matches(range: &ChunkRange, block: &Block, bytes: &[u8]) -> bool {
    range.matches(&raw_digest(&block.digest), bytes)
}

fn raw_digest(hex: &Sha256Hex) -> [u8; 32] {
    let mut digest = [0; 32];
    base16ct::lower::decode(hex.as_str(), &mut digest)
        .expect("the contract requires a lowercase SHA-256");
    digest
}

pub(super) struct Payload {
    folder: StoredTree,
    name: PathBuf,
}

impl Payload {
    pub(super) fn select(root: &StoredTree, key: &str, create: bool) -> Result<Self, HandlerError> {
        let path = relative(key)?;
        let name = PathBuf::from(path.file_name().ok_or_else(changed)?);
        let folder = if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let child = root.path().join(parent);
            let mut folder = root.descendant(&child).map_err(disk)?;
            if create && !folder.is_present() {
                // Recreate an absent selection through its held parent. A competing
                // creation fails verification and is never removed.
                folder = folder.recreate().map_err(disk)?;
            }
            folder
        } else {
            root.clone()
        };
        Ok(Self { folder, name })
    }

    pub(super) fn read(&self) -> Result<(File, FileFacts), HandlerError> {
        self.folder
            .held()
            .map_err(disk)?
            .open_isolated_file(self.folder.path(), &self.name)
            .map_err(disk)?
            .ok_or_else(|| disk(io::ErrorKind::NotFound.into()))
    }

    pub(super) fn flush_selection(&self, expected: FileFacts) -> Result<(), HandlerError> {
        let folder = self.folder.held().map_err(disk)?;
        let path = self.folder.path();
        folder
            .flush_regular_file(path, &self.name, expected.identity)
            .map_err(disk)?;
        folder.flush(path).map_err(disk)?;
        self.require(expected)
    }

    pub(super) fn require(&self, expected: FileFacts) -> Result<(), HandlerError> {
        if self.read()?.1 != expected {
            return Err(changed());
        }
        Ok(())
    }

    // The private record writer opens a held regular child for random access, never
    // truncating an earlier attempt or following a replaced path.
    pub(super) fn staged(&self) -> Result<File, HandlerError> {
        self.folder
            .held()
            .map_err(disk)?
            .open_log_file(self.folder.path(), &self.name, true)
            .map_err(disk)?
            .ok_or_else(changed)
    }

    pub(super) fn flush_staged(&self, file: &File) -> Result<(), HandlerError> {
        sidekicks_platforms::flush_open_file(file).map_err(disk)?;
        let folder = self.folder.held().map_err(disk)?;
        folder
            .verify_log_file(self.folder.path(), &self.name, file)
            .map_err(disk)?;
        folder.flush(self.folder.path()).map_err(disk)?;
        self.folder.verify().map_err(disk)
    }
}

pub(super) fn verify(
    root: &StoredTree,
    blocks: &[Block],
    cancel: &CancellationToken,
) -> Result<(), HandlerError> {
    for block in blocks {
        let Some(whole) = &block.whole else { continue };
        check_cancel(cancel)?;
        let payload = Payload::select(root, block.payload.as_str(), false)?;
        let (file, facts) = payload.read()?;
        ContentHash::of_sha256(&raw_digest(whole))
            .verified(file, block.size.get(), || cancel.is_cancelled())
            .map_err(disk)?;
        payload.require(facts)?;
    }
    Ok(())
}

pub(super) fn read_batch(
    root: &StoredTree,
    blocks: &[Block],
    cancel: &CancellationToken,
) -> Result<Vec<u8>, HandlerError> {
    let mut bytes = Vec::new();
    for block in blocks {
        check_cancel(cancel)?;
        let payload = Payload::select(root, block.payload.as_str(), false)?;
        let (file, facts) = payload.read()?;
        if facts.size != block.size.get() {
            return Err(changed());
        }
        let range = extent(block)?.ok_or_else(changed)?;
        let start = bytes.len();
        bytes.resize(start + range.len, 0);
        let part = &mut bytes[start..];
        sidekicks_platforms::read_exact_at(&file, part, range.offset).map_err(disk)?;
        if !matches(&range, block, part) {
            return Err(changed());
        }
        payload.require(facts)?;
    }
    Ok(bytes)
}
