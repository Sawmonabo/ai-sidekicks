//! A pack whose revisions reach an object gone from both the capture folder and the repository:
//! the gone objects are logged and the present ones packed as a bare list, so one gone object never
//! stops every later pack of the folder.

use std::collections::HashSet;
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;

use super::{
    CapturePacking, PACK_SIZE_LIMIT_PIN, PATH_WALK_PIN, PackingError, SweepStorage, pack_name_base,
};
use crate::git::cat_file::object_lines;
use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture::CORE_FSYNC_PIN;
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::diagnostics::CaptureDiagnostic;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;

/// A recovery copies only missing objects. A failed pack salvages everything left.
pub(super) enum Recovery<'a> {
    Missing { excluded: &'a HashSet<GitObjectId> },
    Failed(GitError),
}

impl CapturePacking {
    // On recovery, copy only objects missing locally from the tree delta. After a failed
    // pack, salvage the available objects if Git confirms a loss, or return the original
    // failure. The repository is attached to the revision walk and copy, never the local check.
    pub(super) async fn pack_present_objects(
        &self,
        place: Option<&Place>,
        capture_folder: &CaptureFolder,
        revisions: Vec<u8>,
        recovery: Recovery<'_>,
        storage: &Arc<SweepStorage>,
    ) -> Result<(), PackingError> {
        let folder = capture_folder.folder();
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
        match recovery {
            Recovery::Failed(failure) if gone.is_empty() => return Err(failure.into()),
            Recovery::Failed(_) => {}
            Recovery::Missing { excluded } => {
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
            }
        }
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
        arguments.push(pack_name_base(folder));
        let mut pack = GitCall::read(arguments).with_input(object_lines(&present));
        for (name, value) in capture_folder.write_environment() {
            pack = pack.with_environment(name, value);
        }
        storage.confirm().await?;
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
