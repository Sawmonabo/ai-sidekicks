//! What a process started with: its arguments and its environment, as each platform's module reads
//! them.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::Path;

#[cfg(unix)]
use crate::posix::process::inspection::read_process_arguments;
#[cfg(windows)]
use crate::windows::process_start::{matches_helper_image_alias, read_process_arguments};
use crate::{EntryIdentity, PinnedProcess, open_file_identity, read_program_path};

/// The arguments and environment a process started with, as the system shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessStart {
    /// The process's arguments, its program's name as it was started first.
    pub arguments: Vec<String>,
    /// The environment it started with, one `NAME=value` entry each.
    pub environment: Vec<String>,
}

/// Reads the image identity, the verified invocation stem, and the first two arguments from a
/// pinned process running one of the expected files. It reads no arguments of a different image.
/// Returns `None` for an exited process or an invocation that does not match. A live matching
/// image whose arguments are unavailable fails with `PermissionDenied`. Other read errors are
/// returned.
pub fn read_verified_helper_arguments(
    process: &PinnedProcess,
    expected_images: &[EntryIdentity],
) -> io::Result<Option<(EntryIdentity, OsString, [Option<String>; 2])>> {
    let Some(path) = read_program_path(process)? else {
        return Ok(None);
    };
    let executable = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound && process.record()?.is_none() => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let identity = open_file_identity(&executable)?;
    if !expected_images.contains(&identity) {
        return Ok(None);
    }
    let Some(arguments) = read_process_arguments(process)? else {
        if process.record()?.is_some() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "the live helper's arguments are unavailable",
            ));
        }
        return Ok(None);
    };
    if read_program_path(process)?.as_ref() != Some(&path) {
        return Ok(None);
    }
    let mut arguments = arguments.into_iter();
    let Some(invocation) = arguments.next() else {
        return Ok(None);
    };
    let Some(stem) = Path::new(&invocation).file_stem() else {
        return Ok(None);
    };
    #[cfg(windows)]
    if !matches_helper_image_alias(&path, stem) {
        return Ok(None);
    }
    Ok(Some((
        identity,
        stem.to_owned(),
        std::array::from_fn(|_| arguments.next()),
    )))
}
