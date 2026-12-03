//! Starts a Windows process with an explicit extended startup record.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{FALSE, INVALID_HANDLE_VALUE, TRUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use super::attributes::AttributeList;
use crate::path::rules::windows::command_line::{COMMAND_LINE_UNITS, compose_wide_command_line};
use crate::windows::wide_text::{refuse_nul, wide_text};

/// Builds the native command line without losing non-Unicode arguments.
pub(crate) fn compose_checked_command_line<'a>(
    argument_zero: &OsStr,
    arguments: impl Iterator<Item = &'a OsStr>,
) -> io::Result<Vec<u16>> {
    let argument_zero = wide_text(argument_zero)?;
    if argument_zero.contains(&u16::from(b'"')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "argument zero contains a quote",
        ));
    }
    let arguments = arguments
        .map(|argument| {
            refuse_nul(argument)?;
            Ok(argument.encode_wide())
        })
        .collect::<io::Result<Vec<_>>>()?;
    let command_line = compose_wide_command_line(argument_zero, arguments);
    if command_line.len() > COMMAND_LINE_UNITS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the Windows command line is too long",
        ));
    }
    Ok(command_line)
}

/// The executable, command line and optional replacement values for a new process.
pub(crate) struct ProcessLaunch<'a> {
    /// The NUL-terminated executable path.
    pub(crate) program: &'a [u16],
    /// The writable, NUL-terminated command line.
    pub(crate) command_line: &'a mut [u16],
    /// The double-NUL-terminated environment, or none to inherit it.
    pub(crate) environment: Option<&'a [u16]>,
    /// The NUL-terminated current directory, or none to inherit it.
    pub(crate) working_folder: Option<&'a [u16]>,
    /// The descriptor for the process handle returned by the kernel, or the default.
    pub(crate) process_security: Option<&'a SECURITY_ATTRIBUTES>,
    /// The descriptor for the primary thread handle returned by the kernel, or the default.
    pub(crate) thread_security: Option<&'a SECURITY_ATTRIBUTES>,
}

/// The native process and primary thread handles as returned from process creation.
pub(crate) struct LaunchedProcess {
    /// The live process handle.
    pub(crate) process: OwnedHandle,
    /// The native primary thread handle, which can resume a suspended start.
    pub(crate) thread: OwnedHandle,
    /// The Windows process id.
    pub(crate) id: u32,
}

/// Starts a process with the specified attributes and optional standard handles. Only handles
/// in an explicit handle list are inherited.
///
/// # Safety
///
/// Any supplied security attributes must point to a live descriptor through this call.
pub(crate) unsafe fn launch_extended_process(
    launch: ProcessLaunch<'_>,
    attributes: &AttributeList<'_>,
    flags: PROCESS_CREATION_FLAGS,
    standard_handles: Option<[BorrowedHandle<'_>; 3]>,
) -> io::Result<LaunchedProcess> {
    if !launch.program.ends_with(&[0])
        || !launch.command_line.ends_with(&[0])
        || launch
            .environment
            .is_some_and(|block| !block.ends_with(&[0, 0]))
        || launch
            .working_folder
            .is_some_and(|folder| !folder.ends_with(&[0]))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a Windows process field is unterminated",
        ));
    }
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb =
        u32::try_from(size_of::<STARTUPINFOEXW>()).expect("the startup record fits a u32");
    startup.lpAttributeList = attributes.as_ptr();
    if let Some([input, output, error]) = standard_handles {
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = input.as_raw_handle();
        startup.StartupInfo.hStdOutput = output.as_raw_handle();
        startup.StartupInfo.hStdError = error.as_raw_handle();
    } else if attributes.has_pseudo_console() {
        // A caller with redirected streams must let the console host supply all three.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    }
    let mut information = PROCESS_INFORMATION::default();
    // SAFETY: the caller supplies the terminated strings and writable command line. The
    // startup record, attribute list and handles remain live until the call completes.
    let started = unsafe {
        CreateProcessW(
            launch.program.as_ptr(),
            launch.command_line.as_mut_ptr(),
            launch
                .process_security
                .map_or(ptr::null(), std::ptr::from_ref),
            launch
                .thread_security
                .map_or(ptr::null(), std::ptr::from_ref),
            if attributes.has_handle_list() {
                TRUE
            } else {
                FALSE
            },
            flags | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            launch
                .environment
                .map_or(ptr::null(), |block| block.as_ptr().cast()),
            launch.working_folder.map_or(ptr::null(), <[u16]>::as_ptr),
            &raw const startup.StartupInfo,
            &raw mut information,
        )
    };
    if started == FALSE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles were returned by the successful start and have no other owner.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(information.hProcess),
            OwnedHandle::from_raw_handle(information.hThread),
        )
    };
    Ok(LaunchedProcess {
        process,
        thread,
        id: information.dwProcessId,
    })
}
