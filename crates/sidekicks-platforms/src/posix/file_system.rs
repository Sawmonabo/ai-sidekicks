//! Making, opening, renaming and removing entries on macOS and Linux: `create_new_file` makes a
//! file only where nothing stands, `open_regular_file` opens one through no link,
//! `rename_replacing` renames over what is at the destination, and `remove_tree` removes a path
//! and everything under it, as `rm -rf` does.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat, renameat};
use nix::sys::stat::{Mode, fstat, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::ConditionalWrite::ReplacePreservingAccess;
use crate::held_folder::{FolderRemoval, check_child_name};
use crate::posix::c_string::c_string;
use crate::posix::private_folder::{verify_private_file, verify_private_parent};
use crate::regular_file_open::{RegularFileOpen, ReplacementMode, check_stays_beneath};
use crate::regular_write::{WritePermissions, finish_regular_write, staging_name, verify_parent};
use crate::{AtomicWriteError, HeldFolder, RegularFileChange};

/// Whether a path inside a folder [`make_unreadable`] made unreadable still opens, to name what is
/// or is not there: a mode-000 folder lets no path through it.
#[cfg(any(test, feature = "test-support"))]
pub const CAN_OPEN_INSIDE_UNREADABLE_FOLDER: bool = false;

/// Whether a folder holding a file another handle keeps open, as [`create_held_file`] holds one,
/// refuses a rename until the file is closed: never on macOS and Linux, which rename a folder
/// whatever is open inside it.
///
/// [`create_held_file`]: crate::create_held_file
#[cfg(any(test, feature = "test-support"))]
pub const DOES_HELD_FILE_REFUSE_RENAME: bool = false;

#[derive(Clone, Copy)]
enum MountPolicy {
    Allow,
    StayOnMount,
}

// Keep the staged file behind a private directory descriptor. A writer to the destination
// directory can change the directory's name but cannot redirect our source or cleanup.
struct StagingFolder<'a> {
    parent: &'a File,
    name: String,
    folder: File,
}

/// A file whose removal, and so its folder's, the system refuses until this is dropped: its folder
/// is made read-only (mode `0o555`) and given its mode back on drop. A process running as root
/// removes it anyway.
#[cfg(any(test, feature = "test-support"))]
pub struct UnremovableFile {
    path: std::path::PathBuf,
    folder_permissions: fs::Permissions,
}

/// A file or folder no one but root may read, or list, until this is dropped, when it gets its
/// mode back.
#[cfg(any(test, feature = "test-support"))]
pub struct UnreadableEntry {
    _mode: ChangedMode,
}

/// A file no one but root may write, or a folder no one but root may make or remove entries in,
/// until this is dropped, when it gets its mode back.
#[cfg(any(test, feature = "test-support"))]
pub struct UnwritableEntry {
    _mode: ChangedMode,
}

// An entry's mode changed until this drops, when the mode it had is given back.
#[cfg(any(test, feature = "test-support"))]
struct ChangedMode {
    path: std::path::PathBuf,
    permissions: fs::Permissions,
}

/// Makes a new file at `path`, open for writing, with `mode` less the process's umask. Fails with
/// `AlreadyExists` when anything is at `path`, a link included, or with the open's error.
pub fn create_new_file(path: &Path, mode: u32) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
}

/// Opens the regular file at `relative` under the folder `root` for reading, following no link in
/// `relative`, its folders' included, or answers what stood there instead: a link anywhere on the
/// way reads as a link. A pipe opens without waiting for a writer and is then answered as a special
/// file. Fails with `InvalidInput` before any open when `relative` is absolute or holds a `..`, or
/// with `root`'s open, or with the open's or the stat's other errors.
pub fn open_regular_file(root: &Path, relative: &Path) -> io::Result<RegularFileOpen> {
    check_stays_beneath(relative)?;
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(root)?;
    open_in_folder(&root, relative, MountPolicy::Allow)
}

/// Bind a child read to the same directory descriptor that passed the caller's check.
pub(crate) fn open_selected_child(
    root: &Path,
    name: &Path,
    check: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<RegularFileOpen> {
    let (folder, name) = open_parent(root, name, false)?;
    check(&folder)?;
    open_in_folder(&folder, name, MountPolicy::StayOnMount)
}

fn open_in_folder(
    root: &File,
    relative: &Path,
    mounts: MountPolicy,
) -> io::Result<RegularFileOpen> {
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = match open_through_no_link(root, relative, flags, mounts) {
        Ok(descriptor) => File::from(descriptor),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(RegularFileOpen::Gone);
        }
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(RegularFileOpen::Link);
        }
        // A socket refuses an open: `ENXIO` on Linux, `EOPNOTSUPP` on macOS.
        Err(error)
            if error
                .raw_os_error()
                .is_some_and(|code| code == libc::ENXIO || code == libc::EOPNOTSUPP) =>
        {
            return Ok(RegularFileOpen::SpecialFile);
        }
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Ok(RegularFileOpen::SpecialFile);
    }
    Ok(RegularFileOpen::Opened(file))
}

/// Select a directory through its trusted root, refusing links in every component.
pub(crate) fn open_folder_beneath(root: &Path, relative: &Path) -> io::Result<Option<File>> {
    match open_directory_beneath(open_directory(root)?, relative, MountPolicy::Allow) {
        Ok(folder) => Ok(Some(folder)),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Open a stored directory through the original mount, refusing every link.
pub(crate) fn open_stored_folder(root: &Path, relative: &Path) -> io::Result<File> {
    open_directory_beneath(open_directory(root)?, relative, MountPolicy::StayOnMount)
}

fn open_directory_beneath(folder: File, relative: &Path, mounts: MountPolicy) -> io::Result<File> {
    if relative.as_os_str().is_empty() {
        return Ok(folder);
    }
    let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    open_through_no_link(&folder, relative, flags, mounts).map(File::from)
}

/// Consume the open descriptor as a directory stream.
pub(crate) fn entry_names(
    folder: File,
) -> io::Result<impl Iterator<Item = io::Result<OsString>> + Send> {
    let entries = Dir::from_fd(folder.into())?;
    Ok(entries.into_iter().filter_map(|entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Some(Err(error.into())),
        };
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            return None;
        }
        let name = OsStr::from_bytes(bytes);
        Some(check_child_name(name).map(|()| name.to_owned()))
    }))
}

/// Reports whether a real directory stands beneath the root, following no links.
/// Missing entries return false and invalid names or inaccessible entries fail.
pub fn is_folder_beneath(root: &Path, relative: &Path) -> io::Result<bool> {
    let opened = open_parent(root, relative, false).and_then(|(parent, name)| {
        let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        openat(&parent, name, flags, Mode::empty()).map_err(io::Error::from)
    });
    match opened {
        Ok(_) => Ok(true),
        Err(error) => match error.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => Ok(false),
            _ => Err(error),
        },
    }
}

/// Open a directory for reading. Refuse a final link, a file or an unreadable entry.
pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

// Open each component relative to the last descriptor, creating missing parents on a write.
// The final rename or removal uses this same descriptor even if a directory is exchanged.
fn open_parent<'path>(
    root: &Path,
    relative: &'path Path,
    create: bool,
) -> io::Result<(File, &'path Path)> {
    check_stays_beneath(relative)?;
    let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let mut folder = open_directory(root)?;
    let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    for part in relative.parent().expect("a file has a parent").iter() {
        let descriptor = match openat(&folder, part, flags, Mode::empty()) {
            Err(Errno::ENOENT) if create => {
                match mkdirat(&folder, part, Mode::from_bits_truncate(0o777)) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                openat(&folder, part, flags, Mode::empty())?
            }
            result => result?,
        };
        folder = File::from(descriptor);
    }
    Ok((folder, Path::new(name)))
}

impl<'a> StagingFolder<'a> {
    fn create(parent: &'a File) -> io::Result<Self> {
        let name = staging_name()?;
        mkdirat(parent, name.as_str(), Mode::S_IRWXU)?;
        let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let folder = File::from(openat(parent, name.as_str(), flags, Mode::empty())?);
        verify_private_parent(&folder)?;
        require_entry(parent, &name, &folder)?;
        Ok(Self {
            parent,
            name,
            folder,
        })
    }

    // POSIX unlink takes a name. Claim it first, then check the claimed entry
    // against the original open file before removing it in private.
    fn retire(&self, name: &Path, file: &File, flags: UnlinkatFlags) -> io::Result<()> {
        let retired = Path::new("retired");
        verify_private_parent(&self.folder)?;
        require_entry(self.parent, name, file)?;
        rename_exclusive(
            self.parent.as_raw_fd(),
            name,
            self.folder.as_raw_fd(),
            retired,
        )?;
        let removed = unlink_entry(&self.folder, retired, file, flags);
        if removed.is_err()
            && let Err(error) = rename_exclusive(
                self.folder.as_raw_fd(),
                retired,
                self.parent.as_raw_fd(),
                name,
            )
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                stage = self.name.as_str(),
                "an entry could not be restored from its private staging directory"
            );
        }
        removed
    }
}

impl Drop for StagingFolder<'_> {
    fn drop(&mut self) {
        // The file's publication is already decided. Never turn a successful rename
        // into a repeatable failure because removal of the empty directory failed.
        if let Err(error) = unlink_entry(
            self.parent,
            &self.name,
            &self.folder,
            UnlinkatFlags::RemoveDir,
        ) {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not remove a temporary staging directory"
            );
        }
    }
}

fn require_entry(parent: &File, name: impl AsRef<Path>, file: &File) -> io::Result<()> {
    let identity = fstat(file)?;
    let named = fstatat(parent, name.as_ref(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if named.st_dev != identity.st_dev || named.st_ino != identity.st_ino {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn unlink_entry(
    parent: &File,
    name: impl AsRef<Path>,
    file: &File,
    flags: UnlinkatFlags,
) -> io::Result<()> {
    let name = name.as_ref();
    require_entry(parent, name, file)?;
    unlinkat(parent, name, flags)?;
    Ok(())
}

/// Open the new directory inside private staging before exposing it to other writers.
/// A concurrent creation at the requested name wins without becoming our selection.
pub(crate) fn create_held_child(parent: &File, name: &OsStr) -> io::Result<File> {
    let staging = StagingFolder::create(parent)?;
    let temporary = Path::new("child");
    mkdirat(&staging.folder, temporary, Mode::S_IRWXU)?;
    let child = open_tree_folder(&staging.folder, temporary)?;
    let publish = || {
        verify_private_parent(&child)?;
        verify_private_parent(&staging.folder)?;
        require_entry(&staging.folder, temporary, &child)?;
        rename_exclusive(
            staging.folder.as_raw_fd(),
            temporary,
            parent.as_raw_fd(),
            Path::new(name),
        )
    };
    if let Err(error) = publish() {
        if let Err(cleanup) =
            unlink_entry(&staging.folder, temporary, &child, UnlinkatFlags::RemoveDir)
        {
            tracing::warn!(
                kind = ?cleanup.kind(),
                "an unpublished private directory could not be removed"
            );
        }
        return Err(error);
    }
    require_entry(parent, name, &child)?;
    Ok(child)
}

/// Retire only the selected directory via its checked descriptor. Refuse a changed
/// name or disallowed contents and propagate failures to the owner for recovery.
pub(crate) fn remove_held_folder(
    selected: &HeldFolder,
    path: &Path,
    removal: FolderRemoval<'_>,
) -> io::Result<()> {
    let parent_path = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let (parent, name) = open_parent(parent_path, name, false)?;
    let root = open_tree_folder(&parent, name)?;
    require_entry(&parent, name, &root)?;
    verify_parent(Some(selected), path, &root)?;
    let staging = StagingFolder::create(&parent)?;
    selected.require_named_entry(path)?;
    empty_tree(&root, removal)?;
    // Keep contents at the recoverable name until only the empty directory remains.
    selected.require_named_entry(path)?;
    staging.retire(name, &root, UnlinkatFlags::RemoveDir)
}

// Walk one entry at a time without recursing on the process stack. Directory streams
// own a second descriptor so every child operation can use the same open directory.
fn empty_tree(root: &File, removal: FolderRemoval<'_>) -> io::Result<()> {
    let entries = Dir::from_fd(root.try_clone()?.into())?;
    let mut stack = vec![(None::<PathBuf>, root.try_clone()?, entries.into_iter())];
    while let Some((directory, folder, entries)) = stack.last_mut() {
        let Some(entry) = entries.next().transpose()? else {
            let (name, finished, _) = stack.pop().expect("the open directory");
            if let Some(name) = name {
                let (_, parent, _) = stack.last().expect("a child has a parent");
                unlink_entry(parent, &name, &finished, UnlinkatFlags::RemoveDir)?;
            }
            continue;
        };
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        let FolderRemoval::Tree(reserved_child) = removal else {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        };
        let name = Path::new(OsStr::from_bytes(bytes));
        check_child_name(name.as_os_str())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if directory.is_none()
            && let Some(reserved) = reserved_child
        {
            // Also ask the file system about aliases, including on case-folding volumes.
            if name.as_os_str().eq_ignore_ascii_case(reserved) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            match fstatat(&*folder, reserved, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Err(Errno::ENOENT) => {}
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            }
        }
        let stat = fstatat(&*folder, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
            let child = open_tree_folder(folder, name)?;
            let entries = Dir::from_fd(child.try_clone()?.into())?;
            stack.push((Some(name.to_owned()), child, entries.into_iter()));
        } else {
            unlinkat(&*folder, name, UnlinkatFlags::NoRemoveDir)?;
        }
    }
    Ok(())
}

fn open_tree_folder(parent: &File, name: &Path) -> io::Result<File> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    open_through_no_link(parent, name, flags, MountPolicy::StayOnMount).map(File::from)
}

/// Keep the destination and private staging directories open through publication or cleanup.
pub(crate) fn write_regular_file(
    root: &Path,
    relative: &Path,
    permissions: WritePermissions<'_>,
    selected: Option<&HeldFolder>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    check: impl FnOnce() -> io::Result<RegularFileChange>,
    permit: impl FnOnce(ReplacementMode) -> io::Result<bool>,
) -> Result<bool, AtomicWriteError> {
    let mode = permissions.mode()?;
    let (folder, name) = open_parent(root, relative, selected.is_none())?;
    let destination = root.join(relative);
    let parent = destination.parent().expect("a file has a parent");
    verify_parent(selected, parent, &folder)?;
    let mut preserve = None;
    if let WritePermissions::Conditional(ReplacePreservingAccess(original), _) = permissions {
        let parent = selected.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if !parent.has_no_default_acl()? {
            return Ok(false);
        }
        preserve = Some((parent, original));
    }
    let staging = StagingFolder::create(&folder)?;
    let temporary = "contents";
    let flags = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_WRONLY;
    let initial_mode = match mode {
        ReplacementMode::Exact(_) => Mode::S_IRUSR | Mode::S_IWUSR,
        ReplacementMode::Create(bits) => Mode::from_bits_truncate(bits),
    };
    let descriptor =
        openat(&staging.folder, temporary, flags, initial_mode).map_err(io::Error::from)?;
    let mut file = File::from(descriptor);
    let written = (|| -> io::Result<bool> {
        if matches!(permissions, WritePermissions::RunFile(_)) {
            verify_private_file(&file)?;
        }
        write(&mut file)?;
        if let ReplacementMode::Exact(bits) = mode {
            file.set_permissions(fs::Permissions::from_mode(bits))?;
        }
        let ready = crate::file_facts_of(&file)?;
        if permissions.should_flush() {
            crate::flush_open_file(&file)?;
        }
        let change = check()?;
        if change == RegularFileChange::Skip {
            return Ok(false);
        }
        let (current, _) = open_parent(root, relative, false)?;
        if crate::open_file_identity(&current)? != crate::open_file_identity(&folder)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        verify_parent(selected, parent, &folder)?;
        if ready.link_count != 1 || crate::file_facts_of(&file)? != ready {
            return Err(io::ErrorKind::InvalidData.into());
        }
        verify_private_parent(&staging.folder)?;
        if matches!(permissions, WritePermissions::RunFile(_)) {
            verify_private_file(&file)?;
        }
        require_entry(&staging.folder, temporary, &file)?;
        if let Some((parent, original)) = preserve
            && !parent.matches_replacement_access(original, &file)?
        {
            return Ok(false);
        }
        if !permit(mode)? {
            return Ok(false);
        }
        if change == RegularFileChange::Create {
            match rename_exclusive(
                staging.folder.as_raw_fd(),
                Path::new(temporary),
                folder.as_raw_fd(),
                name,
            ) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
                other => other?,
            }
        } else {
            renameat(&staging.folder, temporary, &folder, name)?;
        }
        Ok(true)
    })();
    finish_regular_write(written, || {
        unlink_entry(
            &staging.folder,
            temporary,
            &file,
            UnlinkatFlags::NoRemoveDir,
        )
    })
}

/// Check and retire a file through the original directory. A changed entry or
/// failed removal returns an error. A refused check leaves the name in place.
pub(crate) fn remove_selected_file(
    selected: &HeldFolder,
    root: &Path,
    name: &Path,
    file: &File,
    check: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    let (folder, name) = open_parent(root, name, false)?;
    verify_parent(Some(selected), root, &folder)?;
    let staging = StagingFolder::create(&folder)?;
    if !check()? {
        return Ok(false);
    }
    selected.require_named_entry(root)?;
    staging.retire(name, file, UnlinkatFlags::NoRemoveDir)?;
    Ok(true)
}

/// Removes a checked regular file beneath a real folder, following no links in its parents.
pub fn remove_regular_file(root: &Path, relative: &Path) -> io::Result<()> {
    let (folder, name) = open_parent(root, relative, false)?;
    unlinkat(&folder, name, UnlinkatFlags::NoRemoveDir)?;
    Ok(())
}

/// Whether the entry at `path`, never followed through a link, has exactly the mode bits `mode`:
/// its permission, set-id and sticky bits. Fails with the stat's error.
pub fn has_file_mode(path: &Path, mode: u32) -> io::Result<bool> {
    Ok(file_mode(path)? == mode)
}

/// The mode bits of the entry at `path`, never followed through a link: its permission, set-id and
/// sticky bits. Fails with the stat's error, `NotFound` where nothing is there.
pub fn file_mode(path: &Path) -> io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

/// Renames `from` to `to` in one step: a file at `to` is replaced, and a folder renamed onto an
/// empty folder replaces it. Fails with the rename's error: `CrossesDevices` across volumes, and
/// `DirectoryNotEmpty` or `AlreadyExists` for a folder at `to` that holds anything.
pub fn rename_replacing(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/// Renames an entry only if the destination is free, in one filesystem operation. Fails
/// with the system error for an occupied name, an unsupported volume or a failed rename.
/// Never falls back to a separate existence check and replacing rename.
pub fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    rename_exclusive(libc::AT_FDCWD, from, libc::AT_FDCWD, to)
}

fn rename_exclusive(source: RawFd, from: &Path, target: RawFd, to: &Path) -> io::Result<()> {
    let from = c_string(from.as_os_str())?;
    let to = c_string(to.as_os_str())?;
    #[cfg(target_os = "linux")]
    // SAFETY: both strings and the caller's directory descriptors (or AT_FDCWD) remain
    // valid for the duration of the system call.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            source,
            from.as_ptr(),
            target,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: both strings and the caller's directory descriptors remain live throughout.
    let result = unsafe {
        libc::renameatx_np(
            source,
            from.as_ptr(),
            target,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Removes `path` and everything under it, as `rm -rf` does: a link is removed and never followed,
/// and a pipe or a socket inside goes without being opened. A path already gone is `Ok`; fails with
/// the first other error of the stat or the removal.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    // std's folder removal opens each folder with `O_NOFOLLOW | O_DIRECTORY` and unlinks every
    // other entry unopened; an entry of unknown type gets that same open, which a non-folder
    // refuses at once, before it is unlinked.
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(failure) => Err(failure),
    };
    match removed {
        // Missing at the start, or removed meanwhile by another remover.
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Removes the link at `path` itself, a link to a folder included, never what it leads to: a folder
/// standing there is refused, never emptied. Fails with the removal's error, `NotFound` where
/// nothing is there.
pub fn remove_link(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

#[cfg(any(test, feature = "test-support"))]
impl UnremovableFile {
    /// Makes the file `name` in `folder` and refuses its removal. Fails with the write's or the
    /// mode change's error.
    pub fn create_in(folder: &Path, name: &str) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let path = folder.join(name);
        fs::write(&path, b"held")?;
        let folder_permissions = fs::metadata(folder)?.permissions();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o555))?;
        Ok(Self {
            path,
            folder_permissions,
        })
    }

    /// Where the file is.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for UnremovableFile {
    fn drop(&mut self) {
        let folder = self
            .path
            .parent()
            .expect("the file was made inside a folder");
        fs::set_permissions(folder, self.folder_permissions.clone())
            .expect("the folder's mode is given back");
    }
}

/// Whether this process runs as root, which reads a file and lists a folder whatever its mode, so
/// a test of an unreadable file or folder has nothing to show.
#[cfg(any(test, feature = "test-support"))]
pub fn is_superuser() -> bool {
    nix::unistd::geteuid().is_root()
}

/// Makes `link` a symbolic link to the folder `target`, an absolute path, which any process may
/// make. Fails with the system's error, `AlreadyExists` where anything is at `link`.
pub fn make_folder_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Makes `link` a symbolic link to the file `target`, as written. Fails with the system's error,
/// which [`is_link_refusal`] never reads as a refusal here.
///
/// [`is_link_refusal`]: crate::is_link_refusal
pub fn make_file_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Makes the file or folder at `path` unreadable (mode `0o000`) until the returned guard drops.
/// Fails with the stat's or the mode change's error.
#[cfg(any(test, feature = "test-support"))]
pub fn make_unreadable(path: &Path) -> io::Result<UnreadableEntry> {
    Ok(UnreadableEntry {
        _mode: ChangedMode::change(path, |_| 0o000)?,
    })
}

/// Makes the file or folder at `path` unwritable (its write bits cleared) until the returned guard
/// drops. Fails with the stat's or the mode change's error.
#[cfg(any(test, feature = "test-support"))]
pub fn make_unwritable(path: &Path) -> io::Result<UnwritableEntry> {
    Ok(UnwritableEntry {
        _mode: ChangedMode::change(path, |mode| mode & !0o222)?,
    })
}

#[cfg(any(test, feature = "test-support"))]
impl ChangedMode {
    // Sets the mode at `path` to what `changed` makes of its current one.
    fn change(path: &Path, changed: impl FnOnce(u32) -> u32) -> io::Result<Self> {
        let permissions = fs::metadata(path)?.permissions();
        let changed_mode = changed(permissions.mode());
        fs::set_permissions(path, fs::Permissions::from_mode(changed_mode))?;
        Ok(Self {
            path: path.to_path_buf(),
            permissions,
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ChangedMode {
    fn drop(&mut self) {
        fs::set_permissions(&self.path, self.permissions.clone())
            .expect("the entry's mode is given back");
    }
}

// Opens `relative` under `root` with `flags`, refusing a link at any component with `ELOOP`.
#[cfg(target_os = "macos")]
fn open_through_no_link(
    root: &File,
    relative: &Path,
    flags: OFlag,
    mounts: MountPolicy,
) -> io::Result<OwnedFd> {
    let no_link = OFlag::from_bits_retain(libc::O_NOFOLLOW_ANY);
    let child = openat(root, relative, flags | no_link, Mode::empty())?;
    if matches!(mounts, MountPolicy::StayOnMount) && fstat(&child)?.st_dev != fstat(root)?.st_dev {
        return Err(io::ErrorKind::CrossesDevices.into());
    }
    Ok(child)
}

// Opens `relative` under `root` with `flags`, refusing a link at any component with `ELOOP` and a
// path that leaves `root`.
#[cfg(target_os = "linux")]
fn open_through_no_link(
    root: &File,
    relative: &Path,
    flags: OFlag,
    mounts: MountPolicy,
) -> io::Result<OwnedFd> {
    use nix::fcntl::{OpenHow, ResolveFlag};

    let mut resolve = ResolveFlag::RESOLVE_NO_SYMLINKS | ResolveFlag::RESOLVE_BENEATH;
    if matches!(mounts, MountPolicy::StayOnMount) {
        // The device number alone cannot detect a bind mount over a single file.
        resolve |= ResolveFlag::RESOLVE_NO_XDEV;
    }
    let how = OpenHow::new()
        .flags(flags | OFlag::O_NOFOLLOW)
        .resolve(resolve);
    Ok(nix::fcntl::openat2(root, relative, how)?)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    use nix::sys::stat::Mode;

    use super::{create_new_file, open_regular_file, remove_tree};
    use crate::regular_file_open::RegularFileOpen;

    // A secret written at 0o600 must not be readable by others, and a second writer must never
    // open the first one's file.
    #[test]
    fn a_new_file_takes_its_mode_and_refuses_a_taken_name() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let path = scratch.path().join("secret");

        create_new_file(&path, 0o600).expect("the file is made");
        let mode = fs::metadata(&path)
            .expect("the file reads")
            .permissions()
            .mode();
        let refusal = create_new_file(&path, 0o600).expect_err("the name is taken");

        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(refusal.kind(), ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_link_to_a_folder_is_removed_and_its_target_kept() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let target = scratch.path().join("target");
        fs::create_dir(&target).expect("the target is made");
        fs::write(target.join("kept"), b"kept").expect("the target's file is written");
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("the link is made");

        remove_tree(&link).expect("the link is removed");

        assert!(
            fs::symlink_metadata(&link).is_err_and(|error| error.kind() == ErrorKind::NotFound)
        );
        assert!(target.join("kept").is_file());
    }

    // Mutation: drop the no-link flag (`O_NOFOLLOW_ANY` on macOS, `RESOLVE_NO_SYMLINKS` on Linux),
    // and the open follows the folder link into the folder it names.
    #[test]
    fn a_folder_link_in_the_middle_of_the_path_is_not_followed() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let real = scratch.path().join("real");
        fs::create_dir(&real).expect("the folder is made");
        fs::write(real.join("file.txt"), b"secret").expect("the file is written");
        std::os::unix::fs::symlink(&real, scratch.path().join("linked"))
            .expect("the folder link is made");

        let through_link = open_regular_file(scratch.path(), Path::new("linked/file.txt"))
            .expect("the open answers");
        let direct = open_regular_file(scratch.path(), Path::new("real/file.txt"))
            .expect("the open answers");

        assert!(
            matches!(through_link, RegularFileOpen::Link),
            "{through_link:?}"
        );
        assert!(matches!(direct, RegularFileOpen::Opened(_)), "{direct:?}");
    }

    // Mutation: drop the check before the open, and macOS opens `../` and an absolute path outside
    // the folder.
    #[test]
    fn a_path_that_leaves_the_folder_is_refused_before_the_open() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let root = scratch.path().join("root");
        fs::create_dir(&root).expect("the folder is made");
        let outside = scratch.path().join("outside.txt");
        fs::write(&outside, b"secret").expect("the file is written");

        for relative in [Path::new("../outside.txt"), outside.as_path()] {
            let refusal = open_regular_file(&root, relative).expect_err("the path is refused");
            assert_eq!(refusal.kind(), ErrorKind::InvalidInput, "{relative:?}");
        }
    }

    // git leaves its file-system monitor's socket in a worktree's record folder; opening a pipe
    // would wait for a writer forever, so the removal runs on a thread the test waits on.
    #[test]
    fn a_folder_holding_a_pipe_and_a_bound_socket_is_removed() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        // Short names, so the socket's path fits the system's socket path limit.
        let folder = scratch.path().join("f");
        fs::create_dir(&folder).expect("the folder is made");
        nix::unistd::mkfifo(folder.join("p").as_path(), Mode::S_IRUSR | Mode::S_IWUSR)
            .expect("the pipe is made");
        let listener = UnixListener::bind(folder.join("s")).expect("the socket is bound");

        let (sender, receiver) = mpsc::channel();
        let removed_folder = folder.clone();
        std::thread::spawn(move || {
            sender
                .send(remove_tree(&removed_folder))
                .expect("the test waits for the removal");
        });
        let removed = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the removal ends within 10 s");
        drop(listener);

        removed.expect("the folder is removed");
        assert!(!folder.exists());
    }
}
