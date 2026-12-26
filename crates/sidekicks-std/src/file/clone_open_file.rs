//! An open file cloned to a new path and never byte-copied, so the copy shares the file's blocks
//! and costs no room, and a clone the system refuses says why.

use std::fs::File;
use std::io;
use std::path::Path;

use sidekicks_platforms::{CloneRefusal, HeldFolder, read_clone_refusal};

use crate::cleanup_failures::CleanupFailures;

/// Initialize an already open stage without changing its access permissions.
/// The platform creates the entry instead on systems where cloning requires it.
pub use reflink_copy::reflink_file as clone_bytes;

// What a failed clone names as its operation when removing what it left fails too.
const CLONING: &str = "cloning the file";

/// Why an open file was not cloned.
#[derive(Debug, thiserror::Error)]
pub enum CloneOpenFileError {
    /// The system refused the clone: the copy's place is on another volume, or the volume makes no
    /// clones.
    #[error("the clone was refused: {0}")]
    Refused(CloneRefusal),
    /// The clone failed for any other reason, an entry already at the path or a missing folder
    /// among them.
    #[error("the clone failed")]
    Failed(#[source] io::Error),
}

/// Clones the open file `source` into a new file at `destination`, which takes the source's
/// permissions, never as a byte copy and never over an entry already there; a failed clone leaves
/// nothing at the path unless removing the file it made fails. Fails with
/// [`CloneOpenFileError::Refused`] when the copy's place is on another volume or the volume makes
/// no clones, else with [`CloneOpenFileError::Failed`] holding the clone's error, of its own kind.
/// Only a file the clone made is removed after a failure, never an entry already at the path; when
/// that removal fails, the answer is `Failed`, a refused clone's included, wrapping the removal's
/// failure beside the clone's. `source` is a regular file.
pub fn clone_open_file(source: &File, destination: &Path) -> Result<(), CloneOpenFileError> {
    let name = destination
        .file_name()
        .ok_or_else(|| CloneOpenFileError::Failed(io::ErrorKind::InvalidInput.into()))?;
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let held = HeldFolder::open(parent).map_err(CloneOpenFileError::Failed)?;
    clone_open_file_in(source, &held, parent, Path::new(name))
}

/// Clone one private child through a retained parent. A failed cleanup is a
/// storage failure even if the underlying clone was merely unsupported.
pub fn clone_open_file_in(
    source: &File,
    held: &HeldFolder,
    parent: &Path,
    name: &Path,
) -> Result<(), CloneOpenFileError> {
    held.clone_child(parent, name, source, clone_contents)
        .map_err(|error| {
            if let Some(cleanup) = error.removal_failure {
                CloneOpenFileError::Failed(
                    CleanupFailures::new(error.failure, vec![cleanup], CLONING).into_io_error(),
                )
            } else {
                refusal_or_failure(source, &parent.join(name), error.failure)
            }
        })
}

fn clone_contents(source: &File, copy: &File) -> io::Result<()> {
    clone_bytes(source, copy)?;
    copy.set_permissions(source.metadata()?.permissions())
}

// The refusal a clone's `error` tells, else the failure itself.
fn refusal_or_failure(source: &File, destination: &Path, error: io::Error) -> CloneOpenFileError {
    match read_clone_refusal(source, destination, error) {
        Ok(refusal) => CloneOpenFileError::Refused(refusal),
        Err(error) => CloneOpenFileError::Failed(error),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io;
    use std::path::Path;

    use sidekicks_platforms::{CloneRefusal, harness_test_name, scratch_volume};

    use super::{CloneOpenFileError, clone_open_file};

    // Fails when a byte copy stands in for the clone, since a copy crosses volumes where a clone
    // cannot, when the refusal goes unread, and when a failed clone leaves a file at the path.
    #[test]
    fn a_clone_across_volumes_is_refused_and_leaves_nothing_at_the_path() {
        let Some(volume) = scratch_volume(
            &harness_test_name(
                module_path!(),
                "a_clone_across_volumes_is_refused_and_leaves_nothing_at_the_path",
            ),
            Path::new("scratch"),
        ) else {
            return;
        };
        let source_path = volume.root().join("source");
        fs::write(&source_path, b"the source's bytes").expect("the source is written");
        let source = File::open(&source_path).expect("the source opens");
        let destination = volume.mount_point().join("copy");

        let refusal =
            clone_open_file(&source, &destination).expect_err("a clone never crosses volumes");
        assert!(
            matches!(
                refusal,
                CloneOpenFileError::Refused(CloneRefusal::AcrossVolumes)
            ),
            "{refusal:?}"
        );
        assert_eq!(
            fs::symlink_metadata(&destination)
                .expect_err("nothing is at the path")
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            fs::read(&source_path).expect("the source reads"),
            b"the source's bytes"
        );
    }
}
