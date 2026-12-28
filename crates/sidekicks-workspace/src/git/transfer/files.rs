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

use super::{INVENTORY, Inventory, TransferError};
use crate::git::is_checkout_path;
use crate::git::process::GIT_OUTPUT_MAX_BYTES;

pub(super) fn relative(path: &FilesystemPath) -> Result<&Path, TransferError> {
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
    let mut limited = (&file).take(facts.size);
    let digest = copy_with_sha256(&mut limited, &mut io::sink(), |_| {})?;
    if limited.limit() != 0 || file_facts_of(&file)? != facts {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(hex(&digest))
}

pub(super) fn keep(
    from: &CopyRoot,
    source: &Path,
    to: &CopyRoot,
    payload: &Path,
    digest: &Sha256Hex,
) -> Result<(), TransferError> {
    let name = Path::new(digest.as_str());
    if open(payload, name)?.is_none() {
        from.source(source)?
            .clone_or_copy(to, &payload.join(name), CopyPolicy::Private, || Ok(()))?;
    }
    let (file, facts) = open(payload, name)?.ok_or(TransferError::Invalid)?;
    if self::digest(file, facts)? != *digest {
        return Err(TransferError::Changed);
    }
    Ok(())
}

pub(super) async fn inventory(payload: &Path) -> Result<Inventory, TransferError> {
    let bytes = read(payload, INVENTORY).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) async fn read(root: &Path, name: &'static str) -> Result<Vec<u8>, TransferError> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let (file, facts) = open(&root, Path::new(name))?.ok_or(TransferError::Invalid)?;
        if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
            return Err(TransferError::Unsupported);
        }
        let mut bytes = Vec::new();
        (&file).take(facts.size).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != facts.size || file_facts_of(&file)? != facts {
            return Err(TransferError::Invalid);
        }
        Ok(bytes)
    })
    .await?
}

pub(super) async fn write(
    root: &Path,
    name: &'static str,
    bytes: Vec<u8>,
) -> Result<(), TransferError> {
    if bytes.len() > GIT_OUTPUT_MAX_BYTES {
        return Err(TransferError::Unsupported);
    }
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let held = HeldFolder::open(&root)?;
        let mut file = create_new_file(&root.join(name), 0o600)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        held.flush(&root)
    })
    .await??;
    Ok(())
}
