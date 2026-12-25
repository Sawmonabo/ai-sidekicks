//! One working-file window from a checked handle on the owning disk. The version
//! selects the same named file throughout indexing. Reopening a range additionally
//! verifies its bytes because file times can miss an in-place write.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    ProjectFileReadResponse, ProjectFileWindow, ProjectWorkingFileReadRequest, ReviewCheckout,
};
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{
    FILE_CHANGE_TIMES_MAY_MISS_WRITES, entry_identity, file_facts_of, real_path,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use tokio_util::sync::CancellationToken;

use super::{creation_time, file_offer, open_checkout_file, unreadable};

/// Reads one bounded range. A moved or changed entry is stale. Other disk failures
/// propagate except for a permission refusal, which the file view can explain.
pub(super) async fn read(
    root: &Path,
    checkout: ReviewCheckout,
    request: ProjectWorkingFileReadRequest,
) -> io::Result<ProjectFileReadResponse> {
    let reopening = request.window.is_some();
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    let result = read_within_ceiling(root, move |root| {
        read_window(root, checkout, request, &stop)
    })
    .await;
    match result {
        Err(error) if is_missing_entry(&error) => Ok(unavailable(reopening)),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Ok(unreadable(DiffFileUnreadableReason::PermissionDenied))
        }
        other => other,
    }
}

fn read_window(
    root: &Path,
    checkout: ReviewCheckout,
    request: ProjectWorkingFileReadRequest,
    stop: &CancellationToken,
) -> io::Result<ProjectFileReadResponse> {
    let window = request.window.as_ref();
    let relative = Path::new(request.path.as_str());
    if !crate::git::is_checkout_path(relative) || real_path(root)? != root {
        return Ok(unavailable(window.is_some()));
    }
    let path = root.join(relative);
    let Some(file) = open_checkout_file(root, &path)? else {
        return Ok(unavailable(window.is_some()));
    };
    let facts = file_facts_of(&file)?;
    let revision = digest_canonical_json(&serde_json::json!([
        checkout,
        request.path,
        facts.identity.to_string(),
        creation_time(&file.metadata()?),
        facts.size.to_string(),
        facts.modified.to_string(),
        facts.changed.to_string(),
    ]))
    .map_err(io::Error::other)?;
    if let Some(
        ProjectFileWindow::Read {
            revision: expected, ..
        }
        | ProjectFileWindow::Verify {
            revision: expected, ..
        },
    ) = window
        && *expected != revision
    {
        return Ok(ProjectFileReadResponse::Stale {});
    }
    let read = |offset: u64| {
        if stop.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        read_range(&file, facts.size, offset)
    };
    let response = if let Some(ProjectFileWindow::Verify { ranges, .. }) = window {
        for range in ranges.as_slice() {
            let Some((_, digest)) = read(range.offset.get())? else {
                return Ok(ProjectFileReadResponse::Stale {});
            };
            if range.digest != digest {
                return Ok(ProjectFileReadResponse::Stale {});
            }
        }
        ProjectFileReadResponse::Verified {}
    } else {
        let (offset, expected) = match window {
            Some(ProjectFileWindow::Read { offset, digest, .. }) => (offset.get(), digest.as_ref()),
            _ => (0, None),
        };
        let Some((bytes, digest)) = read(offset)? else {
            return Ok(ProjectFileReadResponse::Stale {});
        };
        if expected.is_some_and(|previous| *previous != digest) {
            return Ok(ProjectFileReadResponse::Stale {});
        }
        let open_file = if window.is_none() {
            path.to_str()
                .and_then(|name| FilesystemPath::new(name.to_owned()).ok())
                .map(|name| file_offer(name, &file))
                .transpose()?
        } else {
            None
        };
        ProjectFileReadResponse::Window {
            checkout,
            revision,
            size: SafeInt::new(facts.size).ok_or(io::ErrorKind::InvalidData)?,
            offset: SafeInt::new(offset).expect("a range starts within the file"),
            digest,
            bytes: Bytes::new(bytes.into()).expect("the read is capped at one range"),
            verify: FILE_CHANGE_TIMES_MAY_MISS_WRITES
                && facts.size > ARTIFACT_CHUNK_MAX_BYTES as u64,
            open_file,
        }
    };
    if file_facts_of(&file)? != facts || entry_identity(&path)?.identity != facts.identity {
        return Ok(ProjectFileReadResponse::Stale {});
    }
    Ok(response)
}

fn read_range(mut file: &File, size: u64, offset: u64) -> io::Result<Option<(Vec<u8>, Sha256Hex)>> {
    let Some(remaining) = size.checked_sub(offset) else {
        return Ok(None);
    };
    let length = remaining.min(ARTIFACT_CHUNK_MAX_BYTES as u64);
    let mut bytes = vec![0; usize::try_from(length).expect("a single range fits in memory")];
    file.seek(SeekFrom::Start(offset))?;
    if let Err(error) = file.read_exact(&mut bytes) {
        return if error.kind() == io::ErrorKind::UnexpectedEof {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let digest = Sha256Hex::new(base16ct::lower::encode_string(&Sha256::digest(&bytes)))
        .expect("a SHA-256 digest in lowercase hex");
    Ok(Some((bytes, digest)))
}

fn unavailable(reopening: bool) -> ProjectFileReadResponse {
    if reopening {
        ProjectFileReadResponse::Stale {}
    } else {
        unreadable(DiffFileUnreadableReason::NotRegularFile)
    }
}
