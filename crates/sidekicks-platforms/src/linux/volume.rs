//! The volume holding a path on Linux, read from the mount table: the mount a lookup of the path
//! ends in, its device known by its file system's UUID where it has one, and a tmpfs by the
//! identity its own superblock supplies.

use std::borrow::Cow;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd as _;
use std::path::Path;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::sys::statfs::{TMPFS_MAGIC, fstatfs};

use crate::linux::mount_info::{MOUNT_INFO_PATH, mount_holding};
use crate::real_path;
use crate::volume::{Volume, VolumeId};

// The folder of links udev names by each file system's UUID, each to its device node.
const DEVICES_BY_UUID_FOLDER: &str = "/dev/disk/by-uuid";

/// The volume holding `path`, a real path as [`real_path`](crate::real_path) gives it: its top is
/// the mount point of the mount a lookup of the path ends in, and its id that mount's source, root
/// and file system type as the mount table writes them, a device node's source written as
/// `UUID=<its file system's UUID>` where udev names one, so a disk plugged in again under another
/// node keeps its id. A tmpfs also names its filesystem instance. A bind mount of the same root
/// shares that identity. Fails with `NotFound` when no mount holds the path or its tmpfs mount
/// changes during the read, `Unsupported` when tmpfs reports no instance id, and other system
/// errors as the reads fail.
pub fn read_volume(path: &Path) -> io::Result<Volume> {
    let mount_info = fs::read_to_string(MOUNT_INFO_PATH)?;
    let mount = mount_holding(&mount_info, path).ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            format!("no mount holds {}", path.display()),
        )
    })?;
    if mount.file_system_type == "tmpfs" {
        return read_tmpfs_volume(path);
    }
    let source = if mount.source.starts_with("/dev/") {
        stable_source(Path::new(DEVICES_BY_UUID_FOLDER), mount.source)?
    } else {
        Cow::Borrowed(mount.source)
    };
    Ok(Volume {
        id: VolumeId::new(format!(
            "{source} {} {}",
            mount.written_root, mount.file_system_type
        )),
        top: mount.mount_point,
    })
}

// Reads the tmpfs instance from the same pinned mount that supplies its path and name.
fn read_tmpfs_volume(path: &Path) -> io::Result<Volume> {
    let opened =
        open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()).map_err(io::Error::from)?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", opened.as_raw_fd()))?;
    let mount_id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(str::trim);
    // Read with the mount pinned, so a reused mount ID cannot match a stale table entry.
    let mounts = fs::read_to_string(MOUNT_INFO_PATH)?;
    let mount = mount_holding(&mounts, path)
        .filter(|mount| Some(mount.id) == mount_id && mount.file_system_type == "tmpfs")
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "the path's tmpfs mount changed"))?;
    let filesystem = fstatfs(&opened).map_err(io::Error::from)?;
    if filesystem.filesystem_type() != TMPFS_MAGIC {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "the path's tmpfs mount changed",
        ));
    }
    // SAFETY: Linux's fsid_t is a C struct containing exactly two 32-bit integers.
    let [first, second] =
        unsafe { std::mem::transmute::<libc::fsid_t, [u32; 2]>(filesystem.filesystem_id()) };
    if [first, second] == [0, 0] {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "tmpfs did not report a filesystem instance id",
        ));
    }
    Ok(Volume {
        id: VolumeId::new(format!(
            "{} {} {} {first:08x}{second:08x}",
            mount.source, mount.written_root, mount.file_system_type
        )),
        top: mount.mount_point,
    })
}

// The device node `source` as `UUID=<uuid>` when a link in `by_uuid_folder` resolves to it, the
// smallest name where several do, so the folder's listing order cannot change the id; else
// `source` itself, as for a node or a folder of links this system lacks.
fn stable_source<'a>(by_uuid_folder: &Path, source: &'a str) -> io::Result<Cow<'a, str>> {
    let device = match real_path(Path::new(source)) {
        Ok(device) => device,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Cow::Borrowed(source)),
        Err(error) => return Err(error),
    };
    let links = match fs::read_dir(by_uuid_folder) {
        Ok(links) => links,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Cow::Borrowed(source)),
        Err(error) => return Err(error),
    };
    let mut named: Option<String> = None;
    for link in links {
        let link = link?;
        // A link whose device went since the listing names no device.
        match real_path(&link.path()) {
            Ok(target) if target == device => {
                let name = link.file_name().to_string_lossy().into_owned();
                if named.as_ref().is_none_or(|smallest| name < *smallest) {
                    named = Some(name);
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(named.map_or(Cow::Borrowed(source), |name| {
        Cow::Owned(format!("UUID={name}"))
    }))
}
