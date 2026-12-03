//! The path of a Windows known folder, as the system reports it for this account, and the system
//! folder and the computer-wide program folders read through it.

use std::io;
use std::os::windows::io::AsRawHandle as _;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsForUserW;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_System, GetUserProfileDirectoryW,
    KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows_sys::core::{GUID, PWSTR};
use windows_sys::w;

use crate::windows::pinned_process::current_process;
use crate::windows::process_user::open_process_token;
use crate::windows::wide_text::read_wide_string;

// Where each folder read here usually is, used when the system cannot report it.
const SYSTEM_FOLDER_USUAL_PATH: &str = r"C:\Windows\System32";
const PROGRAM_FILES_USUAL_PATH: &str = r"C:\Program Files";
const PROGRAM_DATA_USUAL_PATH: &str = r"C:\ProgramData";

// The maximum environment variable length plus the terminating NUL, in UTF-16 units.
const ENVIRONMENT_PATH_UNITS: usize = 32_768;

/// The account's profile directory from its token, even when the process overrides its home.
/// Fails with the system's error if its token or profile cannot be read.
pub(crate) fn native_account_home() -> io::Result<PathBuf> {
    let token = open_process_token(current_process(), TOKEN_QUERY)?;
    let mut length = 0;
    // SAFETY: the token and length are live. A null buffer asks for the required length.
    unsafe {
        GetUserProfileDirectoryW(token.as_raw_handle(), std::ptr::null_mut(), &raw mut length)
    };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut path = vec![0; usize::try_from(length).map_err(io::Error::other)?];
    // SAFETY: the writable buffer has `length` UTF-16 units, and the token lives across the call.
    if unsafe {
        GetUserProfileDirectoryW(token.as_raw_handle(), path.as_mut_ptr(), &raw mut length)
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful call wrote a NUL-terminated wide string into the live buffer.
    Ok(PathBuf::from(unsafe {
        read_wide_string(path.as_mut_ptr())
    }))
}

/// The account's configured `LocalAppData` pathname, expanded from its token's login environment.
/// Fails with the system's error if the token or pathname cannot be read.
pub(crate) fn native_local_application_data() -> io::Result<PathBuf> {
    let token = open_process_token(
        current_process(),
        TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE,
    )?;
    let mut path = vec![0; ENVIRONMENT_PATH_UNITS];
    let length = u32::try_from(path.len()).expect("the pathname buffer length fits a u32");
    // Shell known-folder expansion can read the process's USERPROFILE, even with a token.
    // SAFETY: the token and the NUL-terminated variable name are live, and `path` has `length`
    // writable UTF-16 units.
    if unsafe {
        ExpandEnvironmentStringsForUserW(
            token.as_raw_handle(),
            w!("%LOCALAPPDATA%"),
            path.as_mut_ptr(),
            length,
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful expansion wrote a NUL-terminated wide string into the live buffer.
    Ok(PathBuf::from(unsafe {
        read_wide_string(path.as_mut_ptr())
    }))
}

/// The path of the known folder `folder` names (a `FOLDERID_*` constant), read through
/// `SHGetKnownFolderPath`. Fails with the system's error when the folder cannot be read.
pub(crate) fn known_folder(folder: &GUID) -> io::Result<PathBuf> {
    let mut path: PWSTR = std::ptr::null_mut();
    // SAFETY: `folder` is a live GUID, a null token names the calling account, and the call writes
    // one string pointer into the live local `path`.
    let result = unsafe {
        SHGetKnownFolderPath(
            folder,
            KF_FLAG_DEFAULT.cast_unsigned(),
            std::ptr::null_mut(),
            &raw mut path,
        )
    };
    let read = if result < 0 {
        Err(io::Error::from_raw_os_error(result))
    } else {
        // SAFETY: on success `path` holds a NUL-terminated wide string the system allocated.
        Ok(PathBuf::from(unsafe { read_wide_string(path) }))
    };
    // SAFETY: the string is freed on success and on failure alike, as the call's contract asks;
    // a null pointer, which a failure may leave, is no work for `CoTaskMemFree`.
    unsafe { CoTaskMemFree(path.cast_const().cast()) };
    read
}

/// The system folder (`System32`) as the system reports it, its usual path where that read fails
/// (logged); never fails.
pub(crate) fn system_folder() -> PathBuf {
    read_known_folder(&FOLDERID_System, SYSTEM_FOLDER_USUAL_PATH)
}

/// The computer-wide `Program Files` folder as the system reports it, its usual path where that
/// read fails (logged); never fails.
pub(crate) fn program_files_folder() -> PathBuf {
    read_known_folder(&FOLDERID_ProgramFiles, PROGRAM_FILES_USUAL_PATH)
}

/// The computer-wide `ProgramData` folder as the system reports it, its usual path where that read
/// fails (logged); never fails.
pub(crate) fn program_data_folder() -> PathBuf {
    read_known_folder(&FOLDERID_ProgramData, PROGRAM_DATA_USUAL_PATH)
}

// The known folder `folder`, or `usual_path` when the system cannot report it, which is logged.
fn read_known_folder(folder: &GUID, usual_path: &str) -> PathBuf {
    known_folder(folder).unwrap_or_else(|error| {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            usual_path,
            "a computer-wide folder could not be read; its usual path is used"
        );
        PathBuf::from(usual_path)
    })
}
