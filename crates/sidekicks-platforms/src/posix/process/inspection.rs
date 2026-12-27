//! Parent and argument reads checked against pinned process identities on POSIX.

use std::io;

#[cfg(target_os = "linux")]
use crate::linux::{caller_process::read_parent_id, process_start::read_arguments};
#[cfg(target_os = "macos")]
use crate::macos::{caller_process::read_parent_id, process_start::read_arguments};
use crate::{ParentProcess, PinnedProcess, pin_running_process};

// A process can change parents repeatedly while we pin its parent.
const PARENT_READ_ATTEMPTS: usize = 16;

/// This process, pinned.
#[cfg(any(test, feature = "test-support"))]
pub fn this_process() -> PinnedProcess {
    pin_running_process(std::process::id())
        .expect("this process can open its own pin")
        .expect("this process runs")
}

/// Pins the parent of `process` between two matching reads through the child's pin. Fails with
/// the system's error or with `Other` if the parent keeps changing.
pub fn read_parent_process(process: &PinnedProcess) -> io::Result<ParentProcess> {
    for _ in 0..PARENT_READ_ATTEMPTS {
        let Some(parent_id) = read_parent_id(process)? else {
            return Ok(ParentProcess::Ended);
        };
        if parent_id == 0 {
            return Ok(ParentProcess::Root);
        }
        // A parent's exit moves its children to a new parent before its id can be reused.
        let Some(parent) = pin_running_process(parent_id)? else {
            continue;
        };
        match read_parent_id(process)? {
            None => return Ok(ParentProcess::Ended),
            Some(again) if again == parent_id => return Ok(ParentProcess::Pinned(parent)),
            Some(_) => {}
        }
    }
    Err(io::Error::other(
        "the process's parent kept changing while it was read",
    ))
}

/// The arguments of this pinned process, including its program name. Returns `None` if the
/// process has ended or the system hides its arguments. Fails with the error of the read.
pub fn read_process_arguments(process: &PinnedProcess) -> io::Result<Option<Vec<String>>> {
    let Some(identity) = process.record()? else {
        return Ok(None);
    };
    let arguments = read_arguments(process.id())?;
    if process.record()?.as_ref() != Some(&identity) {
        return Ok(None);
    }
    Ok(arguments)
}

/// Pin a live process for a writer check. A child may have exited but still
/// occupy its id until reaped. Inaccessible processes fail the check.
pub fn pin_live_process(id: u32) -> io::Result<Option<PinnedProcess>> {
    let Some(process) = pin_running_process(id)? else {
        return Ok(None);
    };
    // The descriptor reports a pending exit even on the first zero-time wait.
    #[cfg(target_os = "linux")]
    if process.wait_for_exit(std::time::Duration::ZERO)? {
        return Ok(None);
    }
    Ok(Some(process))
}

/// Pins a running process for identity reads. Returns `None` if the process is gone or hidden,
/// and fails with the system's error if the read is otherwise refused.
pub fn pin_process_for_inspection(id: u32) -> io::Result<Option<PinnedProcess>> {
    match pin_running_process(id) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        result => result,
    }
}
