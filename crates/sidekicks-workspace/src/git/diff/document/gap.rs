//! Context and note excerpts use the exact post-image of the reviewed patch.
//! Index a working file through its checked handle or spool a committed blob
//! once on its owning disk. No checkout conversion command runs here.

use std::fs::File;
use std::io::{self, Read as _, Seek as _};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    GitObjectId, ProjectFileGapReadRequest, ProjectFileGapTag, ProjectFileLineRange,
    ProjectFileReadResponse, ProjectFileSide,
};
use sidekicks_platforms::real_path;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use tokio_util::sync::CancellationToken;

use self::snapshot::{Index, Slot, Snapshot, Snapshots};
use super::{DiffError, Repository, working};
use crate::git::diff::editor::file_revision;
use crate::git::diff::pinned_read;
use crate::git::is_checkout_path;
use crate::git::process::{GitCall, GitRunner, strip_line_end};
use crate::git::turn_snapshot::capture::ObjectFormat;
use crate::git::turn_snapshot::capture_folder::in_git_folder;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;
use crate::wsl::require_absolute;

pub(crate) mod snapshot;

const STREAM_BYTES: usize = 8 * sidekicks_contracts::repo::git_reads::PROJECT_FILE_GAP_PIECE_BYTES;

/// The authenticated selector or a private batch key for notes on a checked patch.
#[derive(Serialize, Deserialize)]
pub(crate) struct Read {
    pub(super) path: FilesystemPath,
    pub(super) blob: GitObjectId,
    pub(super) side: ProjectFileSide,
    pub(super) lines: ProjectFileLineRange,
    pub(super) key: ProjectFileGapTag,
    pub(super) retain: bool,
}

impl From<ProjectFileGapReadRequest> for Read {
    fn from(request: ProjectFileGapReadRequest) -> Self {
        Self {
            path: request.path,
            blob: request.gap.blob_id,
            side: request.gap.side,
            lines: request.lines,
            key: request.gap.tag,
            retain: true,
        }
    }
}

pub(super) async fn read(
    git: &GitRunner,
    repository: Repository,
    request: Read,
) -> Result<ProjectFileReadResponse, DiffError> {
    let key = request.key.clone();
    let retain = request.retain;
    let _hold = git.snapshots.reads.acquire(key.clone()).await;
    let slot = git.snapshots.take(&key);
    let result = page(git, repository, request, Arc::clone(&slot)).await;
    match result {
        Ok(reply @ ProjectFileReadResponse::Lines { .. }) => {
            if retain {
                git.snapshots.retain(key, slot);
            }
            Ok(reply)
        }
        Err(DiffError::Read(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Ok(ProjectFileReadResponse::Stale {})
        }
        other => other,
    }
}

async fn page(
    git: &GitRunner,
    repository: Repository,
    request: Read,
    slot: Slot,
) -> Result<ProjectFileReadResponse, DiffError> {
    let root = match &repository {
        Repository::Checkout(root) => root.as_path(),
        Repository::Workflow(folder) => folder.folder(),
    };
    require_absolute(root)?;
    let Read {
        blob,
        path,
        side,
        lines: range,
        ..
    } = request;
    let commit = match (&repository, side) {
        (Repository::Checkout(_), ProjectFileSide::WorkingTree { entry }) => {
            let cache = Arc::clone(&git.snapshots);
            return Ok(working::checked(root, path, true, move |file| {
                read_working(file, &entry, &blob, range, &cache, &slot)
            })
            .await?);
        }
        (Repository::Checkout(_), ProjectFileSide::Committed { commit_id })
        | (Repository::Workflow(_), ProjectFileSide::WorkflowRun { commit_id, .. }) => commit_id,
        (Repository::Checkout(_), ProjectFileSide::WorkflowRun { .. })
        | (
            Repository::Workflow(_),
            ProjectFileSide::WorkingTree { .. } | ProjectFileSide::Committed { .. },
        ) => return Ok(ProjectFileReadResponse::Stale {}),
    };
    if !is_checkout_path(Path::new(path.as_str()))
        || !read_within_ceiling(root, |root| Ok(real_path(root)? == root)).await?
    {
        return Ok(ProjectFileReadResponse::Stale {});
    }
    let command = |arguments: &[&str]| command(&repository, arguments);
    // A full commit id followed by a colon takes the exact tree path, without a pathspec.
    let name = format!("{}:{}", commit.as_str(), path.as_str());
    let lookup = command(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &name,
    ]);
    let resolved = match git.run(None, lookup).await {
        Ok(output) => strip_line_end(output.stdout),
        Err(error) if error.exit_code() == Some(1) => return Ok(ProjectFileReadResponse::Stale {}),
        Err(error) => return Err(error.into()),
    };
    if resolved != blob.as_str().as_bytes() {
        return Ok(ProjectFileReadResponse::Stale {});
    }
    if slot.get().is_none() {
        let mut index = Index::default();
        let spool = git
            .spool_blob(
                command(&["cat-file", "blob", blob.as_str()]),
                STREAM_BYTES,
                |bytes| index.push(bytes, &git.snapshots),
            )
            .await?;
        let snapshot = Snapshot {
            index: index.finish(),
            spool: Some(spool),
        };
        if slot.set(snapshot).is_err() {
            return Err(DiffError::Incomplete);
        }
    }
    let spool = slot
        .get()
        .and_then(|snapshot| snapshot.spool.clone())
        .ok_or(DiffError::Incomplete)?;
    Ok(spool
        .read(move |file| {
            let snapshot = slot.get().ok_or(io::ErrorKind::InvalidData)?;
            snapshot.index.page(file, path, range)
        })
        .await?)
}

pub(super) fn command(repository: &Repository, arguments: &[&str]) -> GitCall {
    match repository {
        Repository::Checkout(root) => pinned_read(root, arguments),
        Repository::Workflow(folder) => {
            let mut call = GitCall::read(in_git_folder(
                folder.folder(),
                &[&USE_REPLACE_REFS_PIN],
                arguments,
            ));
            for (key, value) in folder.write_environment() {
                call = call.with_environment(key, value);
            }
            call
        }
    }
    .with_environment("GIT_NO_LAZY_FETCH", "1")
}

fn read_working(
    checked: working::CheckedFile<'_>,
    entry: &Sha256Hex,
    blob: &GitObjectId,
    range: ProjectFileLineRange,
    cache: &Snapshots,
    slot: &Slot,
) -> io::Result<ProjectFileReadResponse> {
    let working::CheckedFile {
        path,
        relative,
        file,
        facts,
        stop,
    } = checked;
    let Some(name) = path
        .to_str()
        .and_then(|name| FilesystemPath::new(name.to_owned()).ok())
    else {
        return Ok(ProjectFileReadResponse::Stale {});
    };
    if file_revision(None, &name, file, facts)? != *entry {
        return Ok(ProjectFileReadResponse::Stale {});
    }
    if slot.get().is_none() {
        let result = if blob.as_str().len() == ObjectFormat::Sha1.object_id_hex_length() {
            verify_working::<Sha1>(file, facts.size, blob, cache, stop)?
        } else {
            verify_working::<Sha256>(file, facts.size, blob, cache, stop)?
        };
        let Some(index) = result else {
            // The checked file is still the original entry, but only a custom
            // conversion could reproduce its Git contents. Do not run it.
            return Ok(ProjectFileReadResponse::Unavailable {});
        };
        if slot.set(Snapshot { index, spool: None }).is_err() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let snapshot = slot.get().ok_or(io::ErrorKind::InvalidData)?;
    if snapshot.spool.is_some() {
        return Ok(ProjectFileReadResponse::Stale {});
    }
    snapshot.index.page(file, relative, range)
}

// Raw bytes are checked first. Only if that id misses and CRLF was present
// do we need a second pass on this handle with the converted byte length.
fn verify_working<D: Digest>(
    file: &mut File,
    size: u64,
    blob: &GitObjectId,
    cache: &Snapshots,
    stop: &CancellationToken,
) -> io::Result<Option<Index>> {
    let mut buffer = vec![0; STREAM_BYTES];
    let mut converted = Vec::new();
    let mut length = size;
    loop {
        let mut digest = D::new();
        digest.update(format!("blob {length}\0"));
        let mut index = Index::default();
        let mut remaining = size;
        let mut removed = 0;
        let mut pending_cr = false;
        while remaining > 0 {
            if stop.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let read = usize::try_from(remaining.min(buffer.len() as u64))
                .expect("one read fits in the buffer");
            file.read_exact(&mut buffer[..read])?;
            remaining -= read as u64;
            let chunk = &buffer[..read];
            index.push(chunk, cache)?;
            let continued = pending_cr && chunk.starts_with(b"\n");
            removed += u64::from(continued);
            if length == size {
                removed += memchr::memmem::find_iter(chunk, b"\r\n").count() as u64;
                pending_cr = chunk.ends_with(b"\r");
                digest.update(chunk);
            } else {
                converted.clear();
                if pending_cr && !continued {
                    converted.push(b'\r');
                }
                pending_cr = remaining > 0 && chunk.ends_with(b"\r");
                let chunk = &chunk[..read - usize::from(pending_cr)];
                let mut start = 0;
                for at in memchr::memmem::find_iter(chunk, b"\r\n") {
                    converted.extend_from_slice(&chunk[start..at]);
                    removed += 1;
                    start = at + 1;
                }
                converted.extend_from_slice(&chunk[start..]);
                digest.update(&converted);
            }
        }
        if length != size && length != size - removed {
            return Ok(None);
        }
        if base16ct::lower::encode_string(&digest.finalize()) == blob.as_str() {
            return Ok(Some(index.finish()));
        }
        if length != size || removed == 0 {
            return Ok(None);
        }
        length = size - removed;
        file.rewind()?;
    }
}
