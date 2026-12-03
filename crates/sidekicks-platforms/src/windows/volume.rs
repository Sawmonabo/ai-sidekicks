//! The volume holding a path on Windows: its root, read by the path's verbatim form, which is its
//! top, and its volume GUID path, read through a handle open on the path, which is its id.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetFinalPathNameByHandleW, GetVolumePathNameW, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
};

use crate::volume::{Volume, VolumeId};
use crate::windows::file_facts::open_for_attributes;
use crate::windows::real_path::{strip_verbatim_prefix, verbatim_path};

pub(crate) mod folder;

// The UTF-16 units a volume GUID path's prefix takes before its first separator: `\\?\`.
const VERBATIM_PREFIX_UNITS: usize = 4;

// Room for a volume GUID path and a short path under it, grown when the path is longer.
const FIRST_PATH_UNITS: usize = 128;

/// The root of a volume, read by a verbatim path, so it comes back verbatim too (`\\?\C:\`,
/// `\\?\UNC\server\share\`): UTF-16 units ending in one NUL, the form a system call takes it in.
pub(crate) struct VolumeRoot(Vec<u16>);

/// The volume holding `path`, a real path as [`real_path`](crate::real_path) gives it: its top is
/// the volume's root without the verbatim prefix, so it compares with `real_path`'s paths, and its
/// id the volume GUID path of a handle open on `path`, the read the clone compare makes. Fails with
/// `Unsupported` for a network share, which has no volume GUID path, `InvalidInput` when the path
/// holds a NUL, and the system's error otherwise.
pub fn read_volume(path: &Path) -> io::Result<Volume> {
    let root = read_volume_root(path)?;
    if is_remote_root(&root) {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "a network share has no volume GUID path",
        ));
    }
    let top = top_of(&root)?;
    let id = String::from_utf16(&volume_guid_path(&open_for_attributes(path)?)?)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    Ok(Volume {
        top,
        id: VolumeId::new(id),
    })
}

/// The root of the network share holding `path`, a real path as [`real_path`](crate::real_path)
/// gives it, in `real_path`'s form: `\\server\share\`, or a mapped drive's root. Fails with
/// `InvalidInput` when the path holds a NUL, and with the system's error otherwise.
pub(crate) fn read_share_root(path: &Path) -> io::Result<PathBuf> {
    top_of(&read_volume_root(path)?)
}

impl VolumeRoot {
    // The root's units without its NUL.
    fn units(&self) -> &[u16] {
        let (_, units) = self.0.split_last().expect("the root ends in its NUL");
        units
    }

    // The root as a NUL-terminated string for a system call, live while `self` is.
    fn as_ptr(&self) -> *const u16 {
        self.0.as_ptr()
    }
}

/// The root of the volume holding `path`, read by the path's verbatim form. Fails with
/// `InvalidInput` when the path holds a NUL, and with the system's error when its volume cannot be
/// read.
pub(crate) fn read_volume_root(path: &Path) -> io::Result<VolumeRoot> {
    let mut verbatim = verbatim_path(path)?;
    verbatim.push(0);
    // A volume's root is never longer than the path inside it, plus the separator the system adds
    // to a root given without one (`\\server\share` comes back `\\server\share\`).
    let mut volume_root = vec![0_u16; verbatim.len() + 1];
    let root_length = u32::try_from(volume_root.len()).map_err(io::Error::other)?;
    // SAFETY: `verbatim` is NUL-terminated, and `volume_root` is a live buffer of the length given.
    let is_read =
        unsafe { GetVolumePathNameW(verbatim.as_ptr(), volume_root.as_mut_ptr(), root_length) };
    if is_read == 0 {
        return Err(io::Error::last_os_error());
    }
    // The call wrote a NUL-terminated root, so a NUL is found.
    let end = volume_root
        .iter()
        .position(|&unit| unit == 0)
        .expect("the root read ends in a NUL");
    volume_root.truncate(end + 1);
    Ok(VolumeRoot(volume_root))
}

/// Whether the volume root `root` is a network share's, a mapped drive included.
pub(crate) fn is_remote_root(root: &VolumeRoot) -> bool {
    // SAFETY: a `VolumeRoot` is a live NUL-terminated string.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

/// Whether `path` names a path on a local drive, checking the drive letter before opening the path.
pub(crate) fn is_local_drive_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a live NUL-terminated drive root.
    let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
    matches!(
        drive_type,
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
    )
}

/// The volume GUID path (`\\?\Volume{…}\`) of the volume holding the open file or folder `file`,
/// read through its handle and cut after its first separator past the `\\?\` prefix, so two entries
/// on one volume read the same. Fails with the system's error, as a network share's file does, and
/// with `InvalidData` for a path with no separator past the prefix.
pub(crate) fn volume_guid_path(file: &File) -> io::Result<Vec<u16>> {
    let mut path = vec![0_u16; FIRST_PATH_UNITS];
    loop {
        let room = u32::try_from(path.len()).map_err(io::Error::other)?;
        // SAFETY: the handle is the open file's, alive for the call, and `path` is a live buffer
        // of the length given.
        let written = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                room,
                VOLUME_NAME_GUID,
            )
        };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        let written = usize::try_from(written).map_err(io::Error::other)?;
        // A path that fits comes back without its NUL; one that does not answers the room it
        // needs, its NUL included.
        if written < path.len() {
            path.truncate(written);
            break;
        }
        path.resize(written, 0);
    }
    let separator = path
        .iter()
        .skip(VERBATIM_PREFIX_UNITS)
        .position(|&unit| unit == u16::from(b'\\'))
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                "the volume GUID path holds no separator after its volume",
            )
        })?;
    path.truncate(VERBATIM_PREFIX_UNITS + separator + 1);
    Ok(path)
}

// The volume root `root` without its verbatim prefix: a root read by a verbatim path comes back
// verbatim, and its prefix goes as `real_path`'s does.
fn top_of(root: &VolumeRoot) -> io::Result<PathBuf> {
    Ok(PathBuf::from(OsString::from_wide(&strip_verbatim_prefix(
        root.units(),
    )?)))
}
