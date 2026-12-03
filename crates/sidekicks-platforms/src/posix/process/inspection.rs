//! Identity reads bracketed by the pinned process record on POSIX.

use std::io;

#[cfg(target_os = "linux")]
use crate::linux::process_start::read_arguments;
#[cfg(target_os = "macos")]
use crate::macos::process_start::read_arguments;
use crate::{PinnedProcess, pin_running_process};

/// The arguments of this pinned process, including its program name. Returns `None` if the
/// process has ended or the system hides its arguments. Fails with the error of the read.
pub(crate) fn read_process_arguments(process: &PinnedProcess) -> io::Result<Option<Vec<String>>> {
    let Some(identity) = process.record()? else {
        return Ok(None);
    };
    let arguments = read_arguments(process.id())?;
    if process.record()?.as_ref() != Some(&identity) {
        return Ok(None);
    }
    Ok(arguments)
}

/// Pins a running process for identity reads. Returns `None` if the process is gone or hidden,
/// and fails with the system's error if the read is otherwise refused.
pub fn pin_process_for_inspection(id: u32) -> io::Result<Option<PinnedProcess>> {
    match pin_running_process(id) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        result => result,
    }
}
