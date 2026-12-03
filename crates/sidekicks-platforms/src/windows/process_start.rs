//! Process identity data available on a pinned Windows process handle.

use std::ffi::{OsStr, c_void};
use std::io::{self, ErrorKind};
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;
use std::ptr;
use std::time::Duration;

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    LocalFree, NTSTATUS, RtlNtStatusToDosError, STATUS_ACCESS_DENIED, STATUS_BUFFER_TOO_SMALL,
    STATUS_INFO_LENGTH_MISMATCH, STATUS_PROCESS_IS_TERMINATING, UNICODE_STRING,
};
use windows_sys::Win32::Globalization::lstrlenW;
use windows_sys::Win32::System::Threading::PROCESS_BASIC_INFORMATION;
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

use crate::path::rules::windows::command_line::COMMAND_LINE_UNITS;
use crate::process_start::ProcessStart;
use crate::windows::pinned_process::PinnedProcess;

pub(crate) mod attributes;
pub(crate) mod environment;
pub(crate) mod handles;
pub(crate) mod launch;

/// Whether the kernel-reported program was opened under the helper mode declared by its arguments.
pub(crate) fn matches_helper_image_alias(path: &Path, invocation_stem: &OsStr) -> bool {
    path.file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case(invocation_stem))
}

/// Reads no process environment. Always fails with `Unsupported`.
pub fn read_process_start(_process_id: u32) -> io::Result<Option<ProcessStart>> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "Windows reads no other process's start here",
    ))
}

/// Reads the command line of this pinned process and splits it into arguments, including its
/// program name. Returns `None` for an ended process or one the system hides. Fails with the
/// system's error or with `InvalidData` for an invalid result.
pub(crate) fn read_process_arguments(process: &PinnedProcess) -> io::Result<Option<Vec<String>>> {
    if process.wait_for_exit(Duration::ZERO)? {
        return Ok(None);
    }
    // The buffer holds a pointer-aligned UNICODE_STRING followed by a command line. Its size is
    // bounded by what CreateProcessW accepts, even if command-line data has changed in memory.
    let capacity = size_of::<UNICODE_STRING>() + COMMAND_LINE_UNITS * size_of::<u16>();
    let mut buffer = vec![0_usize; capacity.div_ceil(size_of::<usize>())];
    let mut written = 0_u32;
    // SAFETY: the pinned handle and aligned output buffer are live. The length covers only
    // allocated storage and the system reports how many of those bytes it filled.
    let status = unsafe {
        NtQueryInformationProcess(
            process.handle().as_raw_handle(),
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            u32::try_from(capacity).expect("the command-line buffer fits a u32"),
            &raw mut written,
        )
    };
    if process.wait_for_exit(Duration::ZERO)?
        || matches!(status, STATUS_ACCESS_DENIED | STATUS_PROCESS_IS_TERMINATING)
    {
        return Ok(None);
    }
    if matches!(
        status,
        STATUS_BUFFER_TOO_SMALL | STATUS_INFO_LENGTH_MISMATCH
    ) {
        return Err(invalid_command_line());
    }
    check_status(status)?;
    let written = usize::try_from(written).expect("a u32 fits a usize");
    if !(size_of::<UNICODE_STRING>()..=capacity).contains(&written) {
        return Err(invalid_command_line());
    }
    // SAFETY: the system returned a complete UNICODE_STRING to pointer-aligned storage.
    let line = unsafe { *buffer.as_ptr().cast::<UNICODE_STRING>() };
    let start = line.Buffer.addr();
    let length = usize::from(line.Length);
    let base = buffer.as_ptr().addr();
    let Some(offset) = start.checked_sub(base) else {
        return Err(invalid_command_line());
    };
    if offset < size_of::<UNICODE_STRING>()
        || !offset.is_multiple_of(align_of::<u16>())
        || !length.is_multiple_of(size_of::<u16>())
        || written.checked_sub(offset).is_none_or(|room| room < length)
    {
        return Err(invalid_command_line());
    }
    if length == 0 {
        return Ok(None);
    }
    // SAFETY: the checks above restrict the slice to initialized, aligned data in the returned
    // buffer. Derive the pointer from the allocation rather than the returned integer address.
    let units = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr().cast::<u16>().byte_add(offset),
            length / size_of::<u16>(),
        )
    };
    if units.contains(&0) {
        return Err(invalid_command_line());
    }
    let mut command_line = units.to_vec();
    command_line.push(0);
    split_command_line(&command_line).map(Some)
}

/// The parent named in the live process's kernel record, before the caller verifies its identity.
/// Returns `None` if the process ended, or the system's error for a refused read.
pub(crate) fn read_parent_id(process: &PinnedProcess) -> io::Result<Option<u32>> {
    if process.wait_for_exit(Duration::ZERO)? {
        return Ok(None);
    }
    let mut record = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: the handle is live and the buffer is the structure the information class fills.
    let status = unsafe {
        NtQueryInformationProcess(
            process.handle().as_raw_handle(),
            ProcessBasicInformation,
            (&raw mut record).cast::<c_void>(),
            u32::try_from(size_of::<PROCESS_BASIC_INFORMATION>()).expect("the record fits a u32"),
            ptr::null_mut(),
        )
    };
    if status == STATUS_PROCESS_IS_TERMINATING || process.wait_for_exit(Duration::ZERO)? {
        return Ok(None);
    }
    check_status(status)?;
    let parent = u32::try_from(record.InheritedFromUniqueProcessId).map_err(io::Error::other)?;
    Ok(Some(parent))
}

fn check_status(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: this converts a status value and holds no memory.
    let code = unsafe { RtlNtStatusToDosError(status) };
    Err(io::Error::from_raw_os_error(code.cast_signed()))
}

fn invalid_command_line() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "the process command line read was invalid",
    )
}

fn split_command_line(command_line: &[u16]) -> io::Result<Vec<String>> {
    let mut count = 0;
    // SAFETY: the caller supplies a nonempty NUL-terminated command line. The system returns a
    // LocalFree allocation of count pointers, each to a NUL-terminated string in the allocation.
    let arguments = unsafe { CommandLineToArgvW(command_line.as_ptr(), &raw mut count) };
    if arguments.is_null() {
        return Err(io::Error::last_os_error());
    }
    let count = usize::try_from(count).expect("the system returned a nonnegative argument count");
    // SAFETY: the system returned count live pointers to NUL-terminated strings in its allocation.
    let result = unsafe {
        std::slice::from_raw_parts(arguments, count)
            .iter()
            .map(|&argument| {
                let length = usize::try_from(lstrlenW(argument))
                    .expect("the argument length fits in a usize");
                String::from_utf16_lossy(std::slice::from_raw_parts(argument, length))
            })
            .collect()
    };
    // SAFETY: the result owns its strings. The system's allocation is freed exactly once.
    unsafe { LocalFree(arguments.cast()) };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    use super::read_process_arguments;
    use crate::{ParentProcess, pin_process_for_inspection, read_parent_process};

    #[test]
    fn reads_arguments_and_parent_of_the_same_live_process() {
        let shell = std::env::var_os("ComSpec").expect("the Windows shell is named");
        let folder = tempfile::tempdir().expect("a native scratch folder");
        let command = "set /p choice=Private watch test";
        let mut child = Command::new(shell)
            .args(["/d", "/q", "/c", command])
            .current_dir(folder.path())
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("the owned process starts");
        let pinned = pin_process_for_inspection(child.id())
            .expect("the process can be pinned")
            .expect("the process is still live");
        let arguments = read_process_arguments(&pinned).expect("the arguments are readable");
        let parent = read_parent_process(&pinned).expect("the parent is readable");
        drop(child.stdin.take());
        child.wait().expect("the child exits after EOF");

        assert_eq!(
            &arguments.expect("the live process has arguments")[1..],
            ["/d", "/q", "/c", command]
        );
        let ParentProcess::Pinned(parent) = parent else {
            panic!("the parent was not pinned");
        };
        let current = pin_process_for_inspection(std::process::id())
            .expect("this process can be pinned")
            .expect("this process is still live");
        assert_eq!(
            parent.record().expect("the parent record"),
            current.record().expect("this process's record")
        );
        assert!(
            read_process_arguments(&pinned)
                .expect("an exited process is recognized")
                .is_none()
        );
        assert!(matches!(
            read_parent_process(&pinned).expect("an exited process is recognized"),
            ParentProcess::Ended
        ));
    }
}
