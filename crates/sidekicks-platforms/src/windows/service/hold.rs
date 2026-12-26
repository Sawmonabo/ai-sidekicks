//! The account daemon's single name across all Windows logon sessions.

use std::ffi::OsStr;
use std::io;
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::sync::{Mutex, PoisonError};

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, FALSE, GetLastError, SetLastError,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE,
};

use crate::run_folder::RUN_FOLDER_NAME;
use crate::windows::process_user::{UserOnlyDescriptor, read_user_sid_text};
use crate::windows::wide_text::wide_text;

fn name(suffix: &str) -> io::Result<Vec<u16>> {
    let text = format!(
        r"Global\{RUN_FOLDER_NAME}-service-{}{suffix}",
        read_user_sid_text()?
    );
    let mut wide = wide_text(OsStr::new(&text))?;
    wide.push(0);
    Ok(wide)
}

/// The name exists exactly while the owning process holds this non-inheritable handle.
/// Returns none if another daemon took it first, or the system error on a refusal.
pub(crate) fn take_mutex() -> io::Result<Option<OwnedHandle>> {
    take("")
}

/// Keeps two installers or an uninstall from changing the pair during the password prompt.
/// Fails if another writer owns the registration or Windows cannot create the mutex.
pub(super) fn change_registration() -> io::Result<OwnedHandle> {
    take("-registration")?.ok_or_else(|| {
        io::Error::other("Another command is changing the background service registration.")
    })
}

fn take(suffix: &str) -> io::Result<Option<OwnedHandle>> {
    let name = name(suffix)?;
    let descriptor = UserOnlyDescriptor::new()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).expect("the size fits"),
        lpSecurityDescriptor: descriptor.as_raw(),
        bInheritHandle: FALSE,
    };
    // SAFETY: clear this thread's previous error before testing for an existing mutex.
    unsafe { SetLastError(0) };
    // SAFETY: the attributes, their descriptor and the terminated name outlive the call.
    let handle = unsafe { CreateMutexW(&raw const attributes, FALSE, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: read this thread's last error immediately after the successful create.
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: the call transferred this handle to us, including on an existing name.
    let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
    Ok((!exists).then_some(owned))
}

/// Whether a daemon holds the account name in any login session.
pub(super) fn is_running() -> io::Result<bool> {
    exists("")
}

/// Whether a noninteractive service currently reports WSL unreachable.
pub(super) fn wsl_sessions_wait() -> io::Result<bool> {
    exists("-wsl")
}

/// Keep a live marker only while the noninteractive service cannot reach WSL. A crash or
/// restart clears it with the process's handles, so no stale status survives the service.
pub(crate) fn update_wsl_status(unavailable: bool) -> io::Result<()> {
    static WAITING: Mutex<Option<OwnedHandle>> = Mutex::new(None);
    let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
    if !unavailable {
        *waiting = None;
    } else if waiting.is_none() && !crate::windows::address_opening::can_reach_display(&[]) {
        *waiting = take("-wsl")?;
    }
    Ok(())
}

fn exists(suffix: &str) -> io::Result<bool> {
    let name = name(suffix)?;
    // SAFETY: the name is NUL-terminated and lives for the opening.
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, FALSE, name.as_ptr()) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.cast_signed()) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    // SAFETY: the opening transferred this handle. Release it immediately.
    drop(unsafe { OwnedHandle::from_raw_handle(handle) });
    Ok(true)
}
