//! A folder for its owner on Windows, made with any missing parents or made alone where none
//! exists yet.

use std::fs::File;
use std::io;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Security::{PSID, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_SHARE_WRITE, READ_CONTROL,
};

use crate::HeldFolder;
use crate::regular_write::{StageCheck, StageSelection};
use crate::windows::file_facts::file_facts_of;
use crate::windows::folder_security::{FolderSecurity, is_admitted};
use crate::windows::process_user::{ProcessUser, UserOnlyDescriptor, read_user_sid_text};
use crate::windows::real_path::verbatim_path;

/// Makes `folder` and every missing folder above it; each inherits the access list of the folder
/// it is made in, so one under the account's profile keeps the profile's. Fails with the system's
/// error from the make.
pub fn create_private_folder(folder: &Path) -> io::Result<()> {
    create_missing_private_folders(folder)
}

/// Makes `folder` and every missing folder above it, each inheriting the access list of the folder
/// it is made in, and leaves the access list of each one that already exists as it is; the same
/// as [`create_private_folder`], since Windows sets nothing again on an existing folder. Fails
/// with the system's error from the make.
pub fn create_missing_private_folders(folder: &Path) -> io::Result<()> {
    std::fs::create_dir_all(folder)
}

/// Makes `folder` alone, inheriting the access list of the folder it is made in, and nothing above
/// it. Fails with the system's error from the make, `AlreadyExists` when `folder` exists and
/// `NotFound` when its parent is missing, leaving nothing made.
pub fn create_new_private_folder(folder: &Path) -> io::Result<()> {
    std::fs::create_dir(folder)
}

/// Opens or creates a regular lock file in a protected directory owned by the user. Neither
/// entry may be a reparse point. Deny delete sharing while the lock is open.
/// Fails on an unexpected owner or access list, a linked file or any I/O error.
pub(crate) fn open_private_lock_file(path: &Path) -> io::Result<(File, File)> {
    let (path, guard) = hold_private_parent(path, ParentAccess::CreateIfMissing)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    verify_private_file(&file)?;
    Ok((file, guard))
}

/// Rechecks the lock file and its directory after contention. Fails on an unsafe change.
pub(crate) fn verify_private_lock_file(file: &File, parent: &File) -> io::Result<()> {
    verify_private_parent(parent)?;
    verify_private_file(file)
}

/// Check the actual file's owner and grants, including inherited entries.
pub(crate) fn verify_private_file(file: &File) -> io::Result<()> {
    verify_file_access(file, ProcessUser::has_sid)
}

/// Check access to a selected app record or its directory. As for run folders, a
/// directory made by an elevated process may belong to Administrators or SYSTEM.
/// Refuse reparse points, other owners, unexpected grants and unreadable entries.
pub(crate) fn verify_record_access(entry: &File) -> io::Result<()> {
    let metadata = entry.metadata()?;
    if !metadata.is_dir() {
        return verify_private_file(entry);
    }
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    verify_owner_and_grants(entry, is_admitted)
}

/// A private writer holds DELETE without sharing it until the rename.
/// Skip a sharing refusal and fail on unsafe permissions or a removal error.
pub(crate) fn remove_idle_stage(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    selection: StageSelection<'_>,
    check: StageCheck<'_>,
) -> io::Result<bool> {
    if matches!(selection, StageSelection::Retirements) {
        return Ok(false);
    }
    if matches!(selection, StageSelection::Copies)
        && crate::entry_identity(&root.join(name))?.is_folder
    {
        return remove_guest_copy(parent, root, name, check);
    }
    let Some((file, facts)) = parent.open_isolated_file(root, name)? else {
        return Ok(false);
    };
    let removed = parent.remove_regular_file_while(root, name, &file, || {
        // Ordinary mirror stages inherit the directory grants. Verify the
        // owner and grants on both open entries even for inherited access.
        if !matches!(selection, StageSelection::Mirror) {
            FolderSecurity::check_private_file(&file)?;
        }
        parent.verify_record_target(root, name, Some(&file))?;
        Ok(file_facts_of(&file)? == facts
            && check(facts.identity, crate::entry_changed_at(&file.metadata()?)?)?)
    });
    match removed {
        Err(error) if crate::is_resource_busy(&error) => Ok(false),
        result => result,
    }
}

// The host has excluded pending guest writes. A mounted guest makes the same
// directory and payload as a Linux keeper. Claim only that isolated payload
// and let the filesystem refuse to remove a directory that acquired a child.
fn remove_guest_copy(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    check: StageCheck<'_>,
) -> io::Result<bool> {
    let path = root.join(name);
    let stage = HeldFolder::open_stored(root, &path)?;
    let contents = Path::new(crate::regular_write::STAGE_CONTENTS);
    let Some((file, facts)) = stage.open_isolated_file(&path, contents)? else {
        return Ok(false);
    };
    let entries = HeldFolder::open_stored(root, &path)?;
    if entries.identity()? != stage.identity()? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut names = entries.entry_names()?;
    if names.next().transpose()?.as_deref() != Some(contents.as_os_str())
        || names.next().transpose()?.is_some()
    {
        return Ok(false);
    }
    drop(names);
    if !stage.remove_regular_file_while(&path, contents, &file, || {
        parent.verify_record_target(root, name, None)?;
        stage.verify_record_target(&path, contents, Some(&file))?;
        Ok(file_facts_of(&file)? == facts
            && check(facts.identity, crate::entry_changed_at(&file.metadata()?)?)?)
    })? {
        return Ok(false);
    }
    drop(file);
    parent.require_named_entry(root)?;
    stage.remove_empty(&path)?;
    Ok(true)
}

/// A service run file can also belong to SYSTEM or the elevated Administrators group.
/// Keep the same checks on links and grants as for a personal file.
pub(crate) fn verify_run_file(file: &File) -> io::Result<()> {
    verify_file_access(file, is_admitted)
}

fn verify_file_access(file: &File, may_own: fn(&ProcessUser, PSID) -> bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || file_facts_of(file)?.link_count != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    verify_owner_and_grants(file, may_own)
}

fn verify_owner_and_grants(
    entry: &File,
    may_own: fn(&ProcessUser, PSID) -> bool,
) -> io::Result<()> {
    let security = FolderSecurity::read(entry)?;
    let user = ProcessUser::of_this_process()?;
    if security.owner.is_null()
        || !may_own(&user, security.owner)
        || security.first_other_account(&user)?.is_some()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// How a caller treats a missing private directory.
pub(crate) enum ParentAccess {
    /// Only the owner of a socket may publish its folder.
    Existing,
    /// A start lock needs its protected state folder before the first launch.
    CreateIfMissing,
}

/// Holds a service's private parent directory against replacement during a dial or file open.
/// Resolves its ancestors alone. Refuses reparse points or a different owner or grant.
pub(crate) fn hold_private_parent(
    path: &Path,
    access: ParentAccess,
) -> io::Result<(PathBuf, File)> {
    let path = std::path::absolute(path)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if matches!(access, ParentAccess::CreateIfMissing) {
        create_missing_private_folders(parent)?;
    }
    let folder =
        crate::real_path(parent)?.join(folder.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    if matches!(access, ParentAccess::CreateIfMissing) {
        create_user_only_folder(&folder, &read_user_sid_text()?)?;
    }
    // Listing access makes omission of delete sharing effective for a directory handle.
    let guard = File::options()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&folder)?;
    verify_private_parent(&guard)?;
    Ok((folder.join(name), guard))
}

/// Require the private folder owner and inheritable grant on this handle.
/// Refuse reparses, ignored descriptors and any security read failure.
pub(super) fn verify_private_parent(guard: &File) -> io::Result<()> {
    let metadata = guard.metadata()?;
    if !metadata.is_dir()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !FolderSecurity::read(guard)?.is_user_only(&ProcessUser::of_this_process()?)?
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the service directory is not private to this account",
        ));
    }
    Ok(())
}

/// Makes the folder with a protected, inheritable grant for this user alone. Existing entries
/// are left unchanged for the caller to check by handle. Fails on any other creation error.
pub(crate) fn create_user_only_folder(folder: &Path, user_sid: &str) -> io::Result<()> {
    let descriptor = UserOnlyDescriptor::for_folder(user_sid)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
            .expect("the attributes' size fits a u32"),
        lpSecurityDescriptor: descriptor.as_raw(),
        bInheritHandle: FALSE,
    };
    let mut wide_folder = verbatim_path(folder)?;
    wide_folder.push(0);
    // SAFETY: the path is NUL-ended, and the attributes and descriptor outlive the call.
    if unsafe { CreateDirectoryW(wide_folder.as_ptr(), &raw const attributes) } == FALSE {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    Ok(())
}
