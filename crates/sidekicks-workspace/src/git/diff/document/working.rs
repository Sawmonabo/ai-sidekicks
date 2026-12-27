//! One working-file window from a checked handle on the owning disk. The version
//! selects the same named file throughout indexing. Reopening a range additionally
//! verifies its bytes because file times can miss an in-place write.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    ProjectFileReadResponse, ProjectFileWindow, ReviewCheckout,
};
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{
    FILE_CHANGE_TIMES_MAY_MISS_WRITES, FileFacts, entry_identity, file_facts_of, real_path,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use tokio_util::sync::CancellationToken;

use super::{InspectPicture, file_offer, open_checkout_file, unreadable};
use crate::git::diff::editor::file_revision;

/// A handle kept open until the checked name and file facts have been rechecked.
pub(super) struct CheckedFile<'a> {
    pub(super) relative: FilesystemPath,
    pub(super) path: &'a Path,
    pub(super) file: &'a mut File,
    pub(super) facts: &'a FileFacts,
    pub(super) stop: &'a CancellationToken,
}

/// Both file windows and comparison lines use this reader. A moved or changed
/// entry is stale. Report a permission refusal separately from other disk errors.
pub(super) async fn checked(
    root: &Path,
    relative: FilesystemPath,
    reopening: bool,
    read: impl FnOnce(CheckedFile<'_>) -> io::Result<ProjectFileReadResponse> + Send + 'static,
) -> io::Result<ProjectFileReadResponse> {
    match with_file(root, relative, ProjectFileReadResponse::Stale {}, read).await {
        Ok(Some(result)) => Ok(result),
        Ok(None) => Ok(unavailable(reopening)),
        Err(error) if is_missing_entry(&error) => Ok(unavailable(reopening)),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Ok(unreadable(DiffFileUnreadableReason::PermissionDenied))
        }
        Err(error) => Err(error),
    }
}

/// Check the same regular file before and after a read on its owning disk.
pub(super) async fn with_file<T: Send + 'static>(
    root: &Path,
    relative: FilesystemPath,
    stale: T,
    read: impl FnOnce(CheckedFile<'_>) -> io::Result<T> + Send + 'static,
) -> io::Result<Option<T>> {
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    read_within_ceiling(root, move |root| {
        if !crate::git::is_checkout_path(Path::new(relative.as_str())) || real_path(root)? != root {
            return Ok(None);
        }
        let path = root.join(relative.as_str());
        let Some(mut file) = open_checkout_file(root, &path)? else {
            return Ok(None);
        };
        let facts = file_facts_of(&file)?;
        let response = read(CheckedFile {
            relative,
            path: &path,
            file: &mut file,
            facts: &facts,
            stop: &stop,
        })?;
        if file_facts_of(&file)? != facts || entry_identity(&path)?.identity != facts.identity {
            return Ok(Some(stale));
        }
        Ok(Some(response))
    })
    .await
}

/// Read a byte range or verify the requested digests on the selected handle.
pub(super) fn read_window(
    checked: CheckedFile<'_>,
    checkout: ReviewCheckout,
    window: Option<&ProjectFileWindow>,
    header: Option<InspectPicture>,
) -> io::Result<ProjectFileReadResponse> {
    let CheckedFile {
        relative,
        path,
        file,
        facts,
        stop,
    } = checked;
    let revision = file_revision(Some(&checkout), &relative, file, facts)?;
    if let Some(inspect) = header {
        return Ok(ProjectFileReadResponse::Picture {
            checkout,
            revision,
            size: SafeInt::new(facts.size).ok_or(io::ErrorKind::InvalidData)?,
            natural_size: inspect(file)?,
        });
    }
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
        read_range(file, facts.size, offset)
    };
    Ok(
        if let Some(ProjectFileWindow::Verify { ranges, .. }) = window {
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
                Some(ProjectFileWindow::Read { offset, digest, .. }) => {
                    (offset.get(), digest.as_ref())
                }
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
                    .map(|name| file_offer(name, file))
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
        },
    )
}

fn read_range(file: &File, size: u64, offset: u64) -> io::Result<Option<(Vec<u8>, Sha256Hex)>> {
    let Some(bytes) = read_bytes(file, size, offset)? else {
        return Ok(None);
    };
    let digest = Sha256Hex::new(base16ct::lower::encode_string(&Sha256::digest(&bytes)))
        .expect("a SHA-256 digest in lowercase hex");
    Ok(Some((bytes, digest)))
}

pub(super) fn read_bytes(mut file: &File, size: u64, offset: u64) -> io::Result<Option<Vec<u8>>> {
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
    Ok(Some(bytes))
}

fn unavailable(reopening: bool) -> ProjectFileReadResponse {
    if reopening {
        ProjectFileReadResponse::Stale {}
    } else {
        unreadable(DiffFileUnreadableReason::NotRegularFile)
    }
}
