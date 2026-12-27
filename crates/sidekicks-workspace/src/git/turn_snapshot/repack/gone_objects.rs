//! Resolve revisions once and pack only checked object names. Missing objects
//! prevent a fork, but need not block recovery of other captures in the store.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_std::scheduler::budget::run_blocking;
use tokio::io::AsyncBufReadExt as _;

use super::{
    CapturePacking, PACK_SIZE_LIMIT_PIN, PATH_WALK_PIN, PackingError, SweepStorage, pack_name_base,
};
use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitCall, GitStorage};
use crate::git::turn_snapshot::capture::CORE_FSYNC_PIN;
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::diagnostics::CaptureDiagnostic;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;

// Leave room for the parsed ids, their sort and the pack's input within the
// ordinary buffered output allowance. The full walk uses Git's charged scratch.
const PACK_BATCH_BYTES: usize = GIT_OUTPUT_MAX_BYTES / 4;

/// The caller's requirements on missing objects and the destination of this pack.
pub(super) enum Pack<'a> {
    Capture,
    Missing { excluded: &'a HashSet<GitObjectId> },
    Fork { destination: &'a Arc<SweepStorage> },
}

impl CapturePacking {
    // The repository is attached to the revision walk and copy, never the local check.
    pub(super) async fn pack_present_objects(
        &self,
        place: Option<&Place>,
        capture_folder: &CaptureFolder,
        revisions: Vec<u8>,
        pack: Pack<'_>,
        storage: &Arc<SweepStorage>,
    ) -> Result<(), PackingError> {
        let folder = capture_folder.folder();
        storage.confirm().await?;
        // A tip gone from both stores is printed missing too, never failed.
        let arguments = in_git_folder(
            folder,
            &[&USE_REPLACE_REFS_PIN],
            &[
                "rev-list",
                "--objects",
                "--no-object-names",
                "--missing=print",
                "--stdin",
            ],
        );
        let mut listing = GitCall::read(arguments).with_input(revisions);
        for (name, value) in capture_folder.write_environment() {
            listing = listing.with_environment(name, value);
        }
        let listing = self
            .git
            .spool(place, listing)
            .await?
            .finish()
            .await
            .map_err(PackingError::Folder)?;
        // A fork must not start packing a partial set. A single batch is checked
        // directly below. For a larger walk check the full immutable answer first.
        if matches!(pack, Pack::Fork { .. }) && listing.len() > PACK_BATCH_BYTES {
            let mut reader = listing.clone().reader();
            loop {
                let bytes = reader.fill_buf().await.map_err(PackingError::Folder)?;
                if bytes.is_empty() {
                    break;
                }
                if bytes.contains(&b'?') {
                    return Err(PackingError::Folder(io::ErrorKind::NotFound.into()));
                }
                let length = bytes.len();
                reader.consume(length);
            }
        }
        let mut offset = 0;
        while offset < listing.len() {
            let (present, gone) = read_batch(&listing, &mut offset).await?;
            self.pack_batch(place, capture_folder, &pack, storage, present, gone)
                .await?;
        }
        Ok(())
    }

    async fn pack_batch(
        &self,
        place: Option<&Place>,
        capture_folder: &CaptureFolder,
        pack: &Pack<'_>,
        storage: &Arc<SweepStorage>,
        mut present: Vec<GitObjectId>,
        gone: Vec<GitObjectId>,
    ) -> Result<(), PackingError> {
        let folder = capture_folder.folder();
        let fork = matches!(pack, Pack::Fork { .. });
        let destination = match pack {
            Pack::Capture => storage,
            Pack::Fork { destination } => {
                if !gone.is_empty() {
                    return Err(PackingError::Folder(io::ErrorKind::NotFound.into()));
                }
                *destination
            }
            Pack::Missing { excluded } => {
                // A tree walk can name a shared descendant even when both roots are isolated.
                present.retain(|id| !excluded.contains(id));
                // A concurrent fold or reclaim can own the commit but miss borrowed objects.
                // Compare only the tree delta with this store alone. A healthy pack stays as is.
                let mut missing = Vec::new();
                for batch in present.chunks(super::stale_captures::BATCH) {
                    let ids: Vec<_> = batch.iter().collect();
                    let presence = self.object_types(place, folder, None, &ids).await?;
                    missing.extend(
                        batch
                            .iter()
                            .zip(presence)
                            .filter(|(_, kind)| kind.is_none())
                            .map(|(id, _)| id.clone()),
                    );
                }
                present = missing;
                storage
            }
        };
        if !gone.is_empty() {
            CaptureDiagnostic::ObjectsGone {
                capture_folder: folder.to_path_buf(),
                objects: gone,
            }
            .warn();
        }
        if present.is_empty() {
            return Ok(());
        }
        let mut arguments = in_git_folder(
            folder,
            &[
                &CORE_FSYNC_PIN,
                &PACK_SIZE_LIMIT_PIN,
                &PATH_WALK_PIN,
                &USE_REPLACE_REFS_PIN,
            ],
            &["pack-objects", "-q", "--non-empty"],
        );
        if capture_folder.is_plain() && !fork {
            arguments.push("--incremental".into());
        }
        arguments.push(pack_name_base(destination.folder()));
        let mut pack = GitCall::read(arguments).with_input(storage.pack_input(present).await?);
        for (name, value) in capture_folder.write_environment() {
            pack = pack.with_environment(name, value);
        }
        if fork {
            destination.confirm().await?;
        }
        self.git.run(place, pack).await?;
        storage.confirm().await
    }
}

// Leave a trailing partial line in the selection for the next batch. Each
// complete id produces no more than its original line's worth of pack input.
async fn read_batch(
    listing: &GitStorage,
    offset: &mut usize,
) -> Result<(Vec<GitObjectId>, Vec<GitObjectId>), PackingError> {
    let end = (*offset + PACK_BATCH_BYTES).min(listing.len());
    let bytes = listing
        .bytes(*offset..end)
        .await
        .map_err(PackingError::Folder)?;
    let complete = if end == listing.len() {
        bytes.len()
    } else {
        bytes
            .iter()
            .rposition(|&byte| byte == b'\n')
            .ok_or(PackingError::UnreadableAnswer {
                command: "rev-list",
                reason: "an object id line exceeds the input limit",
            })?
            + 1
    };
    *offset += complete;
    run_blocking(move || read_listed_objects(&bytes[..complete]))
        .await
        .map_err(|error| PackingError::Folder(io::Error::other(error)))?
}

// The objects `rev-list --missing=print` answered in `stdout`, present and gone: one id per line,
// a gone one after a `?`. Fails with `UnreadableAnswer` on any other line.
fn read_listed_objects(
    stdout: &[u8],
) -> Result<(Vec<GitObjectId>, Vec<GitObjectId>), PackingError> {
    let mut present = Vec::new();
    let mut gone = Vec::new();
    for line in String::from_utf8_lossy(stdout).lines() {
        if line.is_empty() {
            continue;
        }
        let (objects, id) = match line.strip_prefix('?') {
            Some(id) => (&mut gone, id),
            None => (&mut present, line),
        };
        objects.push(
            GitObjectId::new(id.to_owned()).ok_or(PackingError::UnreadableAnswer {
                command: "rev-list",
                reason: "a line is not an object id",
            })?,
        );
    }
    Ok((present, gone))
}
