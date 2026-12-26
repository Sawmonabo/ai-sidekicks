//! A folder only its owner can read, write or enter, made on macOS and Linux with any missing
//! parents, where a folder that already exists is either made private again or left as it is, or
//! made alone where none exists yet.

use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt as _, PermissionsExt};
use std::path::Path;

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use nix::unistd::getuid;

use crate::entry_identity::require_named_entry;
#[cfg(target_os = "macos")]
use crate::macos::access_control_list::{FolderRights, grants_others};
use crate::posix::file_system::open_directory;
use crate::regular_file_open::LogAccess;

/// Read, write and enter for the owner alone.
pub(crate) const PRIVATE_FOLDER_MODE: u32 = 0o700;

/// How the open directory grants access to this account and others.
pub(super) enum FolderAccess {
    OwnerOnly,
    OtherOwner,
    SharedMode(u32),
    #[cfg(target_os = "macos")]
    SharedAccessList,
}

/// Makes `folder` and every missing folder above it readable by its owner alone, and sets that mode
/// on `folder` again, since a folder that already existed keeps its own. Fails with the system's
/// error from the make or the mode change.
pub fn create_private_folder(folder: &Path) -> io::Result<()> {
    create_missing_private_folders(folder)?;
    fs::set_permissions(folder, Permissions::from_mode(PRIVATE_FOLDER_MODE))
}

/// Set owner-only permissions on the open directory. Refuse another account's folder
/// and report a change of name before or during the mode change.
pub(super) fn make_owned_folder_private(folder: &Path, opened: &File) -> io::Result<()> {
    if opened.metadata()?.uid() != getuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another account", folder.display()),
        ));
    }
    require_named_entry(folder, opened)?;
    opened.set_permissions(Permissions::from_mode(PRIVATE_FOLDER_MODE))?;
    require_named_entry(folder, opened)
}

/// Makes `folder` and every missing folder above it readable by its owner alone, leaving the mode
/// of each one that already exists as it is. Fails with the system's error from the make.
pub fn create_missing_private_folders(folder: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_FOLDER_MODE)
        .create(folder)
}

/// Makes `folder`, readable by its owner alone from the moment it exists, and nothing above it.
/// Fails with the system's error from the make, `AlreadyExists` when `folder` exists and
/// `NotFound` when its parent is missing, leaving nothing made.
pub fn create_new_private_folder(folder: &Path) -> io::Result<()> {
    DirBuilder::new().mode(PRIVATE_FOLDER_MODE).create(folder)
}

/// Opens or creates a regular lock file in the user's state folder without following links
/// at either entry. Fails on a wrong owner, an accessible parent or any I/O error.
pub(crate) fn open_private_lock_file(path: &Path) -> io::Result<(File, File)> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    create_missing_private_folders(folder)?;
    let parent = open_directory(folder)?;
    verify_private_parent(&parent)?;
    let file = File::from(openat(
        &parent,
        name,
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )?);
    verify_owned_file(&file)?;
    Ok((file, parent))
}

/// Rechecks both handles after any wait for the lock. Fails on a change of access or owner.
pub(crate) fn verify_private_lock_file(file: &File, parent: &File) -> io::Result<()> {
    verify_private_parent(parent)?;
    verify_owned_file(file)
}

/// Open a direct child without following a link or waiting on a pipe.
/// Creation is exclusive and no open truncates. Fail on an open error.
pub(crate) fn open_log_child(parent: &File, name: &Path, access: LogAccess) -> io::Result<File> {
    let flags = match access {
        LogAccess::Create => OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL,
        LogAccess::ReadWrite => OFlag::O_RDWR,
        LogAccess::Append => OFlag::O_WRONLY | OFlag::O_APPEND,
    };
    Ok(File::from(openat(
        parent,
        name,
        flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )?))
}

/// Check one entry for ownership and unsafe writes. Log privacy also depends
/// on the other entry. Fail on a different owner, unsafe access or a read error.
pub(crate) fn verify_record_access(entry: &File) -> io::Result<()> {
    if access_refusal(entry, 0o022)?.is_some() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// A log readable by others is safe only behind a private parent.
/// Fail on a metadata error. The caller checks owners and ACLs separately.
pub(crate) fn log_needs_protection(parent: &File, file: &File) -> io::Result<bool> {
    Ok(parent.metadata()?.mode() & 0o077 != 0 && file.metadata()?.mode() & 0o077 != 0)
}

/// Tighten only a selected writer's own single-link file. Refuse unsafe
/// access or a failed mode change before any new payload reaches the log.
pub(crate) fn protect_log(file: &File) -> io::Result<()> {
    verify_owned_file(file)?;
    verify_record_access(file)?;
    file.set_permissions(Permissions::from_mode(file.metadata()?.mode() & 0o600))?;
    verify_private_file(file)
}

/// Check owner, mode and grants on the same directory handle. Fail on a metadata or ACL error.
pub(super) fn read_folder_access(parent: &File) -> io::Result<FolderAccess> {
    Ok(access_refusal(parent, 0o077)?.unwrap_or(FolderAccess::OwnerOnly))
}

fn access_refusal(entry: &File, forbidden: u32) -> io::Result<Option<FolderAccess>> {
    let user = getuid().as_raw();
    let metadata = entry.metadata()?;
    if metadata.uid() != user {
        return Ok(Some(FolderAccess::OtherOwner));
    }
    if metadata.mode() & forbidden != 0 {
        return Ok(Some(FolderAccess::SharedMode(metadata.mode() & 0o777)));
    }
    #[cfg(target_os = "macos")]
    if grants_others(entry, user, FolderRights::Any)? {
        return Ok(Some(FolderAccess::SharedAccessList));
    }
    Ok(None)
}

/// Refuse a parent owned by another account, open to others or unreadable.
pub(super) fn verify_private_parent(parent: &File) -> io::Result<()> {
    if !matches!(read_folder_access(parent)?, FolderAccess::OwnerOnly) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// A private payload also requires owner-only mode and grants on the open file.
pub(crate) fn verify_private_file(file: &File) -> io::Result<()> {
    verify_owned_file(file)?;
    verify_private_parent(file)
}

/// Require a regular file belonging to this user with only one link.
pub(super) fn verify_owned_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    // A provider can create its lock with the user's umask, including mode 0664.
    // The private parent and single link keep it out of reach of other accounts.
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != getuid().as_raw() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::{create_missing_private_folders, create_new_private_folder, create_private_folder};

    fn mode_of(folder: &Path) -> u32 {
        fs::symlink_metadata(folder)
            .expect("the folder reads")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn private_folder_creation_only_changes_existing_permissions_when_asked() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let existing = scratch.path().join("existing");
        fs::create_dir(&existing).expect("the existing folder is made");
        fs::set_permissions(&existing, Permissions::from_mode(0o755)).expect("the mode is set");
        let child = existing.join("child");
        create_missing_private_folders(&existing).expect("the existing folder is left");
        create_missing_private_folders(&child).expect("the child is made");
        assert_eq!(mode_of(&existing), 0o755);
        assert_eq!(mode_of(&child), 0o700);

        let fresh = scratch.path().join("fresh");
        let nested = fresh.join("nested");
        let alone = scratch.path().join("alone");

        create_private_folder(&existing).expect("the existing folder is made private");
        create_private_folder(&nested).expect("the nested folder is made");
        create_new_private_folder(&alone).expect("the folder is made alone");

        assert_eq!(mode_of(&existing), 0o700);
        assert_eq!(mode_of(&fresh), 0o700);
        assert_eq!(mode_of(&nested), 0o700);
        assert_eq!(mode_of(&alone), 0o700);
        assert_eq!(
            create_new_private_folder(&alone).map_err(|error| error.kind()),
            Err(io::ErrorKind::AlreadyExists)
        );
    }
}
