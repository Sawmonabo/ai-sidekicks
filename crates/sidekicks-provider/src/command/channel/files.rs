//! The sealed files passed between command parties and the daemon.

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::Path;

use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_platforms::{
    HeldFolder, LeftoverSweep, RegularFileChange, RegularFileOpen, ReplacementMode,
    create_file_atomically, open_regular_file,
};

use super::{ChannelPublicKey, ENCAPSULATED_KEY_BYTES, parse_public_key, public_key_hex};

const SEAL_TAG_BYTES: usize = 16;

/// A sealed record can hold one maximum-sized JSON message, plus the HPKE key and tag.
pub(super) const SEALED_RECORD_BYTES: usize =
    MAX_MESSAGE_BYTES + ENCAPSULATED_KEY_BYTES + SEAL_TAG_BYTES;

/// A record file's name: its party and its sequence number, zero-padded so names sort in order.
pub(crate) fn record_name(party: &ChannelPublicKey, sequence: u64) -> String {
    format!("{}-{sequence:020}", public_key_hex(party))
}

/// Reads the party and sequence in a record's filename, or returns `None` for other names.
pub(super) fn parse_record_name(path: &Path) -> Option<(ChannelPublicKey, u64)> {
    let (party, sequence) = path.file_name()?.to_str()?.split_once('-')?;
    Some((parse_public_key(party)?, sequence.parse().ok()?))
}

/// Reads one regular file immediately inside `folder` without following a link, bounded by the
/// sealed message size. Returns `None` for a missing file.
pub(super) fn read_record(folder: &Path, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let name = path
        .file_name()
        .filter(|_| path.parent() == Some(folder))
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "record is outside the command channel folder",
            )
        })?;
    let file = match open_regular_file(folder, Path::new(name))? {
        RegularFileOpen::Opened(file) => file,
        RegularFileOpen::Gone => return Ok(None),
        RegularFileOpen::Link | RegularFileOpen::SpecialFile => {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "record is not a regular file",
            ));
        }
    };
    if file.metadata()?.len() > SEALED_RECORD_BYTES as u64 {
        return Err(oversized_record());
    }
    let mut sealed = Vec::new();
    file.take(SEALED_RECORD_BYTES as u64 + 1)
        .read_to_end(&mut sealed)?;
    if sealed.len() > SEALED_RECORD_BYTES {
        return Err(oversized_record());
    }
    Ok(Some(sealed))
}

/// Writes `sealed` to `folder` under `name` through a temporary file renamed into place. Blocks.
pub(super) fn write_record(folder: &Path, name: &str, sealed: &[u8]) -> io::Result<()> {
    if sealed.len() > SEALED_RECORD_BYTES {
        return Err(oversized_record());
    }
    create_file_atomically(&folder.join(name), sealed, 0o600, LeftoverSweep::Unswept)
        .map_err(io::Error::other)
}

/// Stage first, acquire the original authorization at the final check and keep it
/// through the atomic creation only. A revoked grant never publishes a verdict.
pub(super) fn publish_record<G>(
    held: &HeldFolder,
    folder: &Path,
    name: &str,
    sealed: &[u8],
    authorize: impl FnOnce() -> io::Result<G>,
) -> io::Result<()> {
    if sealed.len() > SEALED_RECORD_BYTES {
        return Err(oversized_record());
    }
    let mut guard = None;
    let created = held.write_regular_file_while(
        folder,
        Path::new(name),
        ReplacementMode::Exact(0o600),
        |file| file.write_all(sealed),
        || {
            guard = Some(authorize()?);
            Ok(RegularFileChange::Create)
        },
    )?;
    drop(guard);
    if !created {
        return Err(ErrorKind::AlreadyExists.into());
    }
    Ok(())
}

fn oversized_record() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "sealed command channel record exceeds the size limit",
    )
}
