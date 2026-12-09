//! The path an open handle names, as Windows reads it back with `GetFinalPathNameByHandleW`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::path::PathBuf;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_NAME_NORMALIZED, GETFINALPATHNAMEBYHANDLE_FLAGS, GetFinalPathNameByHandleW,
    VOLUME_NAME_DOS,
};

use crate::entry_identity::require_named_entry;
use crate::windows::entry_identity::is_marked_for_deletion;
use crate::windows::real_path::strip_verbatim_prefix;

// Room for a short path, grown when the path is longer.
const FIRST_PATH_UNITS: usize = 128;

/// The path the file or folder `descriptor` has open sits at now, each link resolved, in the form
/// [`real_path`](crate::real_path) answers: the drive or share form, its verbatim prefix stripped.
/// Fails with the system's error when the handle names no file in the file system, as a pipe's
/// does not, and with `NotFound` when its entry was removed: marked for deletion while another
/// handle holds it, or no longer named by the path read back.
pub fn read_descriptor_path(descriptor: impl AsHandle) -> io::Result<PathBuf> {
    let file = File::from(descriptor.as_handle().try_clone_to_owned()?);
    if is_marked_for_deletion(&file)? {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "the handle's entry was removed",
        ));
    }
    let final_path = read_final_path(&file, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS)?;
    let path = PathBuf::from(OsString::from_wide(&strip_verbatim_prefix(&final_path)?));
    require_named_entry(&path, &file)?;
    Ok(path)
}

/// The final path of the open file or folder `file` in the form `form` asks for, as UTF-16 units
/// with no NUL. Fails with the system's error, as a network share's file does for a volume GUID
/// path.
pub(crate) fn read_final_path(
    file: &File,
    form: GETFINALPATHNAMEBYHANDLE_FLAGS,
) -> io::Result<Vec<u16>> {
    let mut path = vec![0_u16; FIRST_PATH_UNITS];
    loop {
        let room = u32::try_from(path.len()).map_err(io::Error::other)?;
        // SAFETY: the handle is the open file's, alive for the call, and `path` is a live buffer
        // of the length given.
        let written = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), room, form)
        };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        let written = usize::try_from(written).map_err(io::Error::other)?;
        // A path that fits comes back without its NUL; one that does not answers the room it
        // needs, its NUL included.
        if written < path.len() {
            path.truncate(written);
            return Ok(path);
        }
        path.resize(written, 0);
    }
}
