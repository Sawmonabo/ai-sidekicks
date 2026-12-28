//! Transfer entries are flat, service-generated names. Only the inventory maps an entry to
//! a checked relative checkout path. Reads and writes refuse links and shared file handles.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_platforms::{FileFacts, HeldFolder, create_new_file, file_facts_of};
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use tokio_util::sync::CancellationToken;

use super::{INVENTORY, Inventory, TransferError, WorkspacePayload};
use crate::git::is_checkout_path;
use crate::git::process::GIT_OUTPUT_MAX_BYTES;

/// Accept only a portable checkout entry. Reject paths that could resolve to
/// a different file or reserved Git name on the receiving system.
pub fn relative(path: &FilesystemPath) -> Result<&Path, TransferError> {
    let name = path.as_str();
    let relative = Path::new(name);
    if !is_checkout_path(relative)
        || name.contains(['\\', ':'])
        || name.split('/').any(|part| {
            part.is_empty() || part.ends_with(['.', ' ']) || part.eq_ignore_ascii_case("git~1")
        })
    {
        return Err(TransferError::Unsupported);
    }
    Ok(relative)
}

pub(super) fn open(root: &Path, name: &Path) -> io::Result<Option<(File, FileFacts)>> {
    let directory = name.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let Some(held) = HeldFolder::open_beneath(root, directory)? else {
        return Ok(None);
    };
    let leaf = name.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    held.open_isolated_file(&root.join(directory), Path::new(leaf))
}

pub(super) fn hex(digest: &[u8]) -> Sha256Hex {
    Sha256Hex::new(base16ct::lower::encode_string(digest)).expect("a SHA-256 digest")
}

pub(super) fn digest(file: File, facts: FileFacts) -> io::Result<Sha256Hex> {
    digest_cancelable(file, facts, &CancellationToken::new())
}

pub(super) struct CheckedReader<'a, R>(pub(super) R, pub(super) &'a CancellationToken);
impl<R: io::Read> io::Read for CheckedReader<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        // Interrupted reads are retried by the hashing reader.
        if self.1.is_cancelled() {
            return Err(io::Error::other("workspace transfer canceled"));
        }
        self.0.read(bytes)
    }
}

pub(super) fn digest_cancelable(
    file: File,
    facts: FileFacts,
    cancel: &CancellationToken,
) -> io::Result<Sha256Hex> {
    let mut limited = CheckedReader(file, cancel).take(facts.size);
    let digest = copy_with_sha256(&mut limited, &mut io::sink(), |_| {})?;
    if limited.limit() != 0 || file_facts_of(&limited.get_ref().0)? != facts {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(hex(&digest))
}

pub(super) fn keep(
    from: &CopyRoot,
    source: &Path,
    to: &CopyRoot,
    payload: &WorkspacePayload,
    digest: &Sha256Hex,
) -> Result<(), TransferError> {
    payload.check()?;
    let name = Path::new(digest.as_str());
    if open(payload.path(), name)?.is_none() {
        let input = from.source(source)?;
        let _pending = payload.reserve(input.facts().size.saturating_add(4096))?;
        input.check_stream(&|| payload.check()).clone_or_copy(
            to,
            &payload.path().join(name),
            CopyPolicy::Private,
            || payload.check(),
        )?;
    }
    let (file, facts) = open(payload.path(), name)?.ok_or(TransferError::Invalid)?;
    if digest_cancelable(file, facts, &payload.cancel)? != *digest {
        return Err(TransferError::Changed);
    }
    Ok(())
}

pub(super) async fn inventory(payload: &WorkspacePayload) -> Result<Inventory, TransferError> {
    let bytes = read(payload, INVENTORY).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) async fn read(
    owner: &WorkspacePayload,
    name: &'static str,
) -> Result<Vec<u8>, TransferError> {
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        owner.check()?;
        let root = owner.path();
        let (file, facts) = open(root, Path::new(name))?.ok_or(TransferError::Invalid)?;
        if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
            return Err(TransferError::Unsupported);
        }
        let mut bytes = Vec::new();
        CheckedReader(&file, &owner.cancel)
            .take(facts.size)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 != facts.size || file_facts_of(&file)? != facts {
            return Err(TransferError::Invalid);
        }
        owner.check()?;
        Ok(bytes)
    })
    .await?
}

pub(super) async fn write(
    owner: &WorkspacePayload,
    name: &'static str,
    bytes: Vec<u8>,
) -> Result<(), TransferError> {
    if bytes.len() > GIT_OUTPUT_MAX_BYTES {
        return Err(TransferError::Unsupported);
    }
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        owner.check()?;
        let root = owner.path();
        let held = HeldFolder::open(root)?;
        let _pending = owner.reserve(bytes.len() as u64 + 4096)?;
        let mut file = create_new_file(&root.join(name), 0o600)?;
        for chunk in bytes.chunks(1024 * 1024) {
            super::payload::canceled(&owner.cancel)?;
            file.write_all(chunk)?;
        }
        file.sync_all()?;
        owner.check()?;
        held.flush(root)
    })
    .await??;
    Ok(())
}
