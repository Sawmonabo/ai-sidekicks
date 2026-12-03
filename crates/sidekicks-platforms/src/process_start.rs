//! What a process started with: its arguments and its environment, as each platform's module reads
//! them.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", windows))]
use std::time::Duration;

#[cfg(target_os = "linux")]
use crate::linux::process_start::open_process_image;
#[cfg(target_os = "macos")]
use crate::macos::pinned_process::is_running as process_is_live;
#[cfg(unix)]
use crate::posix::process::inspection::read_process_arguments;
#[cfg(not(target_os = "linux"))]
use crate::read_program_path;
#[cfg(windows)]
use crate::windows::process_start::{matches_helper_image_alias, read_process_arguments};
use crate::{EntryIdentity, PinnedProcess, open_file_identity};

/// The arguments and environment a process started with, as the system shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessStart {
    /// The process's arguments, its program's name as it was started first.
    pub arguments: Vec<String>,
    /// The environment it started with, one `NAME=value` entry each.
    pub environment: Vec<String>,
}

/// A process's executable held open while its identity and invocation are checked.
pub(crate) struct ProcessImage {
    /// The executable file whose identity is checked.
    pub(crate) executable: File,
    /// The system's reported executable path where the executable is opened by name.
    pub(crate) path: Option<PathBuf>,
}

/// The verified helper's executable identity, invocation stem, and first two argument positions.
pub type VerifiedHelperArguments = (EntryIdentity, OsString, [Option<String>; 2]);

/// Reads the image identity, the verified invocation stem, and the first two arguments from a
/// pinned process running one of the expected files. It reads no arguments of a different image.
/// Returns `None` for an exited process or an invocation that does not match. Unavailable or
/// inconsistent evidence about a live process fails with `PermissionDenied`. Other read errors
/// are returned.
pub fn read_verified_helper_arguments(
    process: &PinnedProcess,
    expected_images: &[EntryIdentity],
) -> io::Result<Option<VerifiedHelperArguments>> {
    let Some(image) = read_process_image(process)? else {
        return Ok(None);
    };
    let identity = open_file_identity(&image.executable)?;
    if !expected_images.contains(&identity) {
        return Ok(None);
    }
    let Some(arguments) = read_process_arguments(process)? else {
        return unavailable_if_live(process, "the helper's arguments are unavailable");
    };
    let Some(current) = read_process_image(process)? else {
        return Ok(None);
    };
    if open_file_identity(&current.executable)? != identity || current.path != image.path {
        return unavailable_if_live(process, "the helper's image changed during inspection");
    }
    let mut arguments = arguments.into_iter();
    let Some(invocation) = arguments.next() else {
        return Ok(None);
    };
    let Some(stem) = Path::new(&invocation).file_stem() else {
        return Ok(None);
    };
    #[cfg(windows)]
    if !image
        .path
        .as_deref()
        .is_some_and(|path| matches_helper_image_alias(path, stem))
    {
        return Ok(None);
    }
    Ok(Some((
        identity,
        stem.to_owned(),
        std::array::from_fn(|_| arguments.next()),
    )))
}

fn read_process_image(process: &PinnedProcess) -> io::Result<Option<ProcessImage>> {
    match open_process_image(process) {
        Ok(Some(image)) => Ok(Some(image)),
        Ok(None) => unavailable_if_live(process, "the process's image is unavailable"),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            unavailable_if_live(process, "the process's image is unavailable")
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
fn open_process_image(process: &PinnedProcess) -> io::Result<Option<ProcessImage>> {
    let Some(path) = read_program_path(process)? else {
        return Ok(None);
    };
    let executable = File::open(&path)?;
    Ok(Some(ProcessImage {
        executable,
        path: Some(path),
    }))
}

fn unavailable_if_live<T>(process: &PinnedProcess, message: &'static str) -> io::Result<Option<T>> {
    if process_is_live(process)? {
        return Err(io::Error::new(ErrorKind::PermissionDenied, message));
    }
    Ok(None)
}

#[cfg(any(target_os = "linux", windows))]
fn process_is_live(process: &PinnedProcess) -> io::Result<bool> {
    Ok(!process.wait_for_exit(Duration::ZERO)?)
}
