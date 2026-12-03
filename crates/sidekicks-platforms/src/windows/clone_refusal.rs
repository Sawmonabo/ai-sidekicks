//! A refused clone's error read on Windows, where the code alone cannot tell a clone across volumes
//! from one the volume cannot make: `ERROR_INVALID_FUNCTION` answers both whenever either end makes
//! no clones. So the two ends' volumes are compared first, by their volume GUID paths, and only
//! after the clone has failed.

use std::error::Error;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::Path;

use windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION;

use crate::clone_refusal::CloneRefusal;
use crate::windows::error_codes::win32_code;
use crate::windows::file_facts::open_for_attributes;
use crate::windows::volume::volume_guid_path;

/// A clone failed, and so did reading which volume its source or its destination's folder is on.
#[derive(Debug, thiserror::Error)]
#[error("reading the clone's volumes failed too: {volume_read}")]
pub struct CloneVolumeReadFailure {
    /// The clone's own failure.
    #[source]
    pub clone: io::Error,
    /// The failure reading the source's or the destination folder's volume.
    pub volume_read: io::Error,
}

/// What `error`, from cloning `source` into a new file at `destination`, tells: a copy on another
/// volume when the volume GUID paths of the source and of the destination's folder differ or the
/// source's cannot be read, as a network share's cannot, else a volume that makes no clones for
/// `ERROR_INVALID_FUNCTION`, plain or as an HRESULT. Fails with `error` itself, unchanged, for the
/// source's or the destination's own refusal (`AlreadyExists`, `NotFound` or `PermissionDenied`, as
/// std reads a plain code) and for any other code on one volume. When the destination folder's
/// volume cannot be read, fails with an error of the clone's kind that wraps a
/// [`CloneVolumeReadFailure`] (reached with `get_ref` or `into_inner`).
pub fn read_clone_refusal(
    source: &File,
    destination: &Path,
    error: io::Error,
) -> Result<CloneRefusal, io::Error> {
    refusal_of(error, || {
        let folder = destination
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let folder_volume = volume_guid_path(&open_for_attributes(folder)?)?;
        // A source whose volume has no GUID path, a network share's, is on another volume than a
        // folder whose volume has one.
        match volume_guid_path(source) {
            Ok(source_volume) => Ok(source_volume == folder_volume),
            Err(error) => {
                tracing::debug!(
                    error = &error as &(dyn Error + 'static),
                    "a clone's source has no volume GUID path, so it reads as on another volume"
                );
                Ok(false)
            }
        }
    })
}

// The refusal `error` tells, `is_one_volume` read only once the error is not an end's own refusal.
fn refusal_of(
    error: io::Error,
    is_one_volume: impl FnOnce() -> io::Result<bool>,
) -> Result<CloneRefusal, io::Error> {
    if matches!(
        error.kind(),
        ErrorKind::AlreadyExists | ErrorKind::NotFound | ErrorKind::PermissionDenied
    ) {
        return Err(error);
    }
    match is_one_volume() {
        Ok(false) => Ok(CloneRefusal::AcrossVolumes),
        Ok(true) if win32_code(&error) == Some(ERROR_INVALID_FUNCTION) => {
            Ok(CloneRefusal::Unsupported)
        }
        Ok(true) => Err(error),
        Err(volume_read) => Err(io::Error::new(
            error.kind(),
            CloneVolumeReadFailure {
                clone: error,
                volume_read,
            },
        )),
    }
}
