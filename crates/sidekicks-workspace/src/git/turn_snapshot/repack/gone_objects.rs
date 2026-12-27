//! Resolve revisions once and pack only checked object names. Missing objects
//! prevent a fork, but need not block recovery of other captures in the store.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;

use super::{
    CapturePacking, PACK_SIZE_LIMIT_PIN, PATH_WALK_PIN, PackingError, SweepStorage, pack_name_base,
};
use crate::git::process::GitCall;
use crate::git::turn_snapshot::capture::CORE_FSYNC_PIN;
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::diagnostics::CaptureDiagnostic;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;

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
        let output = self.git.run(place, listing).await?;
        let (mut present, gone) = read_listed_objects(&output.stdout)?;
        drop(output);
        let fork = matches!(pack, Pack::Fork { .. });
        let destination = match pack {
            Pack::Capture => storage,
            Pack::Fork { destination } => {
                if !gone.is_empty() {
                    return Err(PackingError::Folder(io::ErrorKind::NotFound.into()));
                }
                destination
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
