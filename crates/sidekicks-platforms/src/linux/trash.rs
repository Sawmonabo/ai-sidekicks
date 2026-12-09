//! Whether a path lies in a trash, where the freedesktop.org trash specification places them: the
//! home trash under the data home, and on the path's own mount the administrators' `.Trash/<uid>`,
//! used only while `.Trash` is a sticky folder and no link, and the user's `.Trash-<uid>`. A file
//! manager's delete moves an entry into a trash's `files` folder.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nix::unistd::getuid;

use crate::linux::mount_info::{MOUNT_INFO_PATH, mount_holding};
use crate::real_path;

// The sticky bit a shared `.Trash` must carry before any user's trash inside it counts.
const STICKY_BIT: u32 = 0o1000;

/// Whether `path`, a resolved path, lies inside a trash's `files` folder. Fails when the mount
/// table cannot be read.
pub(crate) fn is_in_trash(path: &Path) -> io::Result<bool> {
    let user = getuid().as_raw();
    let mut trashes: Vec<PathBuf> = data_home()
        .map(|home| home.join("Trash"))
        .into_iter()
        .collect();
    let mount_info = fs::read_to_string(MOUNT_INFO_PATH)?;
    if let Some(mount) = mount_holding(&mount_info, path) {
        let shared = mount.mount_point.join(".Trash");
        if is_shared_trash(&shared) {
            trashes.push(shared.join(user.to_string()));
        }
        trashes.push(mount.mount_point.join(format!(".Trash-{user}")));
    }
    Ok(trashes.iter().any(|trash| {
        // A trash that does not exist holds nothing; the data home's may sit behind a link.
        real_path(&trash.join("files")).is_ok_and(|files| path.starts_with(&files) && path != files)
    }))
}

// `$XDG_DATA_HOME` when it is an absolute path, else `<home>/.local/share`, as the base directory
// specification has it.
fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")))
}

// Whether `folder` is a shared trash the specification lets a user's trash sit in: a folder itself,
// not a link to one, with the sticky bit set. One that cannot be read fails the check, so it is
// not used.
fn is_shared_trash(folder: &Path) -> bool {
    fs::symlink_metadata(folder)
        .is_ok_and(|metadata| metadata.is_dir() && metadata.permissions().mode() & STICKY_BIT != 0)
}
