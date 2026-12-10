//! The Agent SDK's one file taken from its checked tarball, every entry read and the tar held to
//! its caps, so nothing is written for a tarball that is refused.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use flate2::read::GzDecoder;
use sidekicks_platforms::create_new_file;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::removal_after_failure::remove_file_after_failure;

use super::AgentSdkFetchError;

// The SDK's file as its tarball names it.
const SDK_ENTRY_PATH: &[u8] = b"package/sdk.mjs";

/// The most bytes a tarball's tar may unpack to: a tar is up to 81 MB, and the cap leaves room
/// past that.
pub(super) const TAR_SIZE_CAP: u64 = 128 * 1024 * 1024;

// The file is up to 1.4 MB; the cap leaves room past that.
const SDK_FILE_SIZE_CAP: u64 = 8 * 1024 * 1024;

// What an unpacking failure says it was doing.
const UNPACKING: &str = "unpacking the Agent SDK's file";

/// Writes the checked `tarball`'s one regular `package/sdk.mjs` to a new file at `unpacked`, made
/// readable by its owner alone. Every entry is read, the tar held to its cap, and the file is
/// written only once the whole tarball has passed, so a refusal leaves nothing behind. Reads and
/// writes files, so it runs off the async workers. Fails as the tarball does not read, passes a
/// cap, holds no such file or the file cannot be written.
pub(super) fn take_sdk_file(tarball: &Path, unpacked: &Path) -> Result<(), AgentSdkFetchError> {
    let tarball = File::open(tarball).map_err(AgentSdkFetchError::Folder)?;
    let mut archive = tar::Archive::new(GzDecoder::new(tarball).take(TAR_SIZE_CAP));
    let read = read_sdk_entry(&mut archive);
    // A stream that reached the cap is refused however its read ended, and a cap that falls on an
    // entry's boundary ends the entries as the archive's end would.
    if archive.into_inner().limit() == 0 {
        return Err(AgentSdkFetchError::ArchiveTooLarge);
    }
    let sdk_bytes = read?.ok_or(AgentSdkFetchError::MissingEntry)?;
    let mut file = create_new_file(unpacked, 0o600).map_err(|error| {
        AgentSdkFetchError::Unpack(CleanupFailures::new(error, Vec::new(), UNPACKING))
    })?;
    let written = file.write_all(&sdk_bytes).and_then(|()| file.sync_all());
    // Closed before any removal, which Windows refuses for an open file.
    drop(file);
    written.map_err(|error| {
        AgentSdkFetchError::Unpack(remove_file_after_failure(error, unpacked, UNPACKING))
    })
}

// Reads every entry of `archive` and answers the bytes of its one regular `package/sdk.mjs` held
// to its cap, or none when it has no such entry.
fn read_sdk_entry(
    archive: &mut tar::Archive<impl io::Read>,
) -> Result<Option<Vec<u8>>, AgentSdkFetchError> {
    let mut sdk_bytes = None;
    for entry in archive.entries().map_err(AgentSdkFetchError::Archive)? {
        let mut entry = entry.map_err(AgentSdkFetchError::Archive)?;
        if entry.path_bytes().as_ref() != SDK_ENTRY_PATH {
            continue;
        }
        if sdk_bytes.is_some() {
            return Err(AgentSdkFetchError::EntryRefused("it is there twice"));
        }
        if !entry.header().entry_type().is_file() {
            return Err(AgentSdkFetchError::EntryRefused("it is not a regular file"));
        }
        let size = entry.size();
        if size > SDK_FILE_SIZE_CAP {
            return Err(AgentSdkFetchError::EntryRefused("it is past 8 MiB"));
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(AgentSdkFetchError::Archive)?;
        // A stream cut inside the entry reads short, with no error.
        if bytes.len() as u64 != size {
            return Err(AgentSdkFetchError::EntryRefused(
                "it ends short of its size",
            ));
        }
        sdk_bytes = Some(bytes);
    }
    Ok(sdk_bytes)
}
