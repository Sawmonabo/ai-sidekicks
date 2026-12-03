//! Handles a Windows process explicitly inherits at start.

use std::io;
use std::os::windows::io::{AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle};

use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, FALSE, HANDLE, TRUE};

use crate::windows::pinned_process::current_process;

/// Copies a handle as inheritable so an explicit child handle list can name it.
pub(crate) fn duplicate_inheritable(handle: BorrowedHandle<'_>) -> io::Result<OwnedHandle> {
    let mut duplicate: HANDLE = std::ptr::null_mut();
    // SAFETY: the call writes the new handle, the one thing it writes.
    if unsafe {
        DuplicateHandle(
            current_process().as_raw_handle(),
            handle.as_raw_handle(),
            current_process().as_raw_handle(),
            &raw mut duplicate,
            0,
            TRUE,
            DUPLICATE_SAME_ACCESS,
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so the handle is new and owned by nothing else.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}
