//! A folder held open while its owner watches it, so the owner can read where the folder went once
//! its path names it no more: standing at another path, removed, or not readable. A delete in the
//! file manager moves the folder into the system's trash, so a folder found there reads as removed,
//! and one whose trash could not be read reads as not readable, never as standing: following it
//! could put its owner in the trash.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use crate::linux::descriptor_path::open_held_folder;
#[cfg(target_os = "linux")]
use crate::linux::trash::is_in_trash;
#[cfg(target_os = "macos")]
use crate::macos::descriptor_path::open_held_folder;
#[cfg(target_os = "macos")]
use crate::macos::trash::is_in_trash;
#[cfg(unix)]
use crate::posix::file_system::{
    create_held_child, entry_names, open_folder_beneath, remove_held_folder,
};
#[cfg(unix)]
use crate::posix::private_folder::verify_private_file;
use crate::read_descriptor_path;
// The entry's own open, shared so the folder can still be renamed and deleted while it is held.
#[cfg(target_os = "windows")]
use crate::windows::entry_identity::open_entry as open_held_folder;
#[cfg(target_os = "windows")]
use crate::windows::file_system::children::{create_held_child, entry_names, open_folder_beneath};
#[cfg(target_os = "windows")]
use crate::windows::file_system::remove_held_folder;
#[cfg(target_os = "windows")]
use crate::windows::private_folder::verify_private_file;
#[cfg(target_os = "windows")]
use crate::windows::recycle_bin::is_in_trash;

/// One folder held open, one handle for as long as the value lives; the folder can still be
/// renamed, moved and deleted meanwhile.
#[derive(Debug)]
pub struct HeldFolder {
    /// The retained native handle, used by platform-specific directory operations.
    pub(crate) folder: File,
}

/// Which contents, if any, the owner permits the native operation to remove.
#[derive(Clone, Copy)]
pub(crate) enum FolderRemoval<'a> {
    /// Refuse any child, including one created during removal.
    EmptyOnly,
    /// Remove descendants, refusing an optional reserved child of the root.
    Tree(Option<&'a OsStr>),
    /// An unpublished copy may already contain read-only directories.
    #[cfg(unix)]
    CopyStage,
}

/// Where a held folder is now, as [`HeldFolder::read_place`] reads it.
#[derive(Debug)]
pub enum HeldFolderPlace {
    /// The folder stands at this path, each link resolved: its own, or another it was moved to.
    Standing(PathBuf),
    /// The folder was removed, or moved into the system's trash.
    Removed,
    /// Where the folder is could not be read: its handle's path, or whether that path lies in the
    /// system's trash.
    Unreadable(io::Error),
}

/// The read of whether a held folder's path lies in the system's trash failed.
#[derive(Debug, thiserror::Error)]
#[error("whether {} lies in the system's trash could not be read", path.display())]
struct TrashReadError {
    path: PathBuf,
    #[source]
    source: io::Error,
}

impl HeldFolder {
    /// Holds the folder at `path` open. Fails with the system's open error, as for a path that
    /// names no folder.
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            folder: open_held_folder(path)?,
        })
    }

    /// Open a folder for listing below a trusted root without following any link.
    /// An empty path selects the root itself. Missing and non-directory entries
    /// return none, other filesystem errors propagate.
    pub fn open_beneath(root: &Path, relative: &Path) -> io::Result<Option<Self>> {
        crate::regular_file_open::check_stays_beneath(relative)?;
        match open_folder_beneath(root, relative) {
            Ok(folder) => Ok(folder.map(|folder| Self { folder })),
            Err(error) if crate::is_path_gone(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Open a service folder below its trusted root. Fail on any link,
    /// reparse point or change of mount, including a same-volume bind mount.
    pub fn open_stored(root: &Path, path: &Path) -> io::Result<Self> {
        let relative = path
            .strip_prefix(root)
            .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
        crate::regular_file_open::check_stays_beneath(relative)?;
        #[cfg(unix)]
        let folder = crate::posix::file_system::open_stored_folder(root, relative)?;
        #[cfg(target_os = "windows")]
        let folder = open_folder_beneath(root, relative)?.ok_or(ErrorKind::NotADirectory)?;
        Ok(Self { folder })
    }

    /// Project a file's creation permissions from its nearest existing parent.
    /// Missing directories inherit the creation policy. Never walk through a link
    /// or file. Unknown permissions return none, other filesystem errors propagate.
    pub fn creation_mode_beneath(
        root: &Path,
        relative: &Path,
        requested: u32,
    ) -> io::Result<Option<u32>> {
        crate::regular_file_open::check_stays_beneath(relative)?;
        if relative.file_name().is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        for parent in relative.ancestors().skip(1) {
            match open_folder_beneath(root, parent) {
                Ok(Some(folder)) => {
                    let selected = Self { folder };
                    let mode = selected.creation_mode(requested)?;
                    selected.require_named_entry(&root.join(parent))?;
                    return Ok(mode);
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) if error.kind() == ErrorKind::NotADirectory => return Ok(None),
                Err(error) => return Err(error),
                Ok(None) => return Ok(None),
            }
        }
        Ok(None)
    }

    /// List one entry at a time from this same open directory, skipping dot
    /// entries. Fails if the handle lacks list access or a directory read fails.
    pub fn entry_names(self) -> io::Result<impl Iterator<Item = io::Result<OsString>> + Send> {
        entry_names(self.folder)
    }

    /// Identify the open folder even if its path no longer names it. Fail on a
    /// metadata error. Keep the handle open to prevent identity reuse.
    pub fn identity(&self) -> io::Result<crate::EntryIdentity> {
        crate::open_file_identity(&self.folder)
    }

    /// The mount pinned by this folder. Fails if its descriptor cannot be identified.
    #[cfg(target_os = "linux")]
    pub(crate) fn mount_id(&self) -> io::Result<String> {
        crate::linux::mount_info::descriptor_mount_id(&self.folder)
    }

    /// Require the name to still identify this open folder, without following a final
    /// link. A replacement, even at the same path, returns `NotFound`.
    pub fn require_named_entry(&self, path: &Path) -> io::Result<()> {
        let entry = crate::entry_identity(path)?;
        if !entry.is_folder || entry.identity != self.identity()? {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }

    /// Check access to this named directory and the open file being published through it.
    /// Refuse a displaced directory, unsafe grants, a non-regular file or another link.
    pub fn verify_private_file(&self, path: &Path, file: &File) -> io::Result<()> {
        self.require_named_entry(path)?;
        crate::check_private_run_folder(path).map_err(io::Error::other)?;
        verify_private_file(file)?;
        self.require_named_entry(path)
    }

    /// Require the open directory and its named entry to match the recorded identity.
    /// Refuse a mismatch or unreadable entry. Without a continuous hold, reject
    /// ambiguous records before selecting the directory.
    pub fn require_identity(
        &self,
        path: &Path,
        expected: crate::DirectoryIdentity,
    ) -> io::Result<()> {
        if self.identity()? != expected.identity
            || crate::DirectoryIdentity::read(path)? != expected
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn require_removable(&self, path: &Path) -> io::Result<()> {
        if path.file_name().is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.require_named_entry(path)
    }

    /// Remove only this empty directory. Refuse a changed entry or any contents.
    pub fn remove_empty(&self, path: &Path) -> io::Result<()> {
        self.require_removable(path)?;
        remove_held_folder(self, path, FolderRemoval::EmptyOnly)
    }

    /// Check a parent before installing children that might need removal
    /// after interruption. POSIX claims rely on exclusive write access to
    /// the parent. Windows uses deletion through the selected handle.
    pub fn require_retirement_access(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        crate::posix::private_folder::verify_record_access(&self.folder)?;
        self.require_named_entry(path)
    }

    /// A newly generated folder may inherit write access from the process
    /// umask. Remove only those grants before accepting the folder for rollback.
    /// Fail on a changed entry, another owner or remaining unsafe grants.
    pub fn restrict_generated_folder(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let mut permissions = self.folder.metadata()?.permissions();
            if permissions.mode() & 0o022 != 0 {
                permissions.set_mode(permissions.mode() & !0o022);
                self.set_permissions(path, permissions)?;
            }
        }
        self.require_retirement_access(path)
    }

    /// Remove a selected empty child without creating a retirement directory
    /// in a parent that must itself be removed on retry. Refuse an unsafe
    /// parent, a changed entry or any contents.
    pub fn remove_empty_in(&self, parent: &Self, path: &Path) -> io::Result<()> {
        self.require_removable(path)?;
        parent.require_named_entry(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
        #[cfg(unix)]
        return parent.unlink_empty_child(path.file_name().ok_or(ErrorKind::InvalidInput)?, self);
        #[cfg(target_os = "windows")]
        self.remove_empty(path)
    }

    /// Remove this directory and its contents without following links or crossing mounts.
    /// A changed root, a reserved child reappearing at its top level or any removal failure errs.
    pub fn remove_tree(&self, path: &Path, reserved_child: Option<&OsStr>) -> io::Result<()> {
        self.require_removable(path)?;
        if let Some(name) = reserved_child {
            check_child_name(name)?;
            match crate::entry_identity(&path.join(name)) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
            }
        }
        crate::check_no_nested_mounts(&crate::real_path(path)?)?;
        remove_held_folder(self, path, FolderRemoval::Tree(reserved_child))
    }

    /// Discard an unpublished copy owned by the caller. On POSIX only,
    /// regain owner access to copied directories during removal. Fail on a
    /// changed root, a nested mount or any incomplete cleanup.
    pub fn remove_copy_stage(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.require_removable(path)?;
            crate::check_no_nested_mounts(&crate::real_path(path)?)?;
            remove_held_folder(self, path, FolderRemoval::CopyStage)
        }
        #[cfg(windows)]
        self.remove_tree(path, None)
    }

    /// Open a disposable read/write file on this directory's filesystem. Where a name is
    /// needed, the caller supplies one recoverable by its usual orphan cleanup.
    /// Never reuse an occupied entry or return a file that needs caller cleanup.
    pub fn temporary_file(&self, parent: &Path, name: &Path) -> io::Result<File> {
        check_child_name(name.as_os_str())?;
        self.require_named_entry(parent)?;
        #[cfg(target_os = "windows")]
        {
            crate::windows::file_system::children::temporary_file(&self.folder, name.as_os_str())
        }
        #[cfg(unix)]
        {
            #[cfg(target_os = "linux")]
            {
                use nix::fcntl::{OFlag, openat};
                use nix::sys::stat::Mode;

                // O_EXCL forbids linking this anonymous file into the namespace.
                let flags = OFlag::O_TMPFILE | OFlag::O_EXCL | OFlag::O_RDWR | OFlag::O_CLOEXEC;
                match openat(&self.folder, ".", flags, Mode::empty()) {
                    Ok(descriptor) => return Ok(File::from(descriptor)),
                    Err(
                        nix::errno::Errno::EOPNOTSUPP
                        | nix::errno::Errno::EISDIR
                        | nix::errno::Errno::ENOENT,
                    ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            // No access through the temporary name, even before unlink.
            let file = self.create_file(
                name,
                nix::fcntl::OFlag::O_RDWR,
                nix::sys::stat::Mode::empty(),
            )?;
            if !self.remove_regular_file_while(parent, name, &file, || Ok(true))? {
                return Err(ErrorKind::InvalidData.into());
            }
            Ok(file)
        }
    }

    /// Create a regular file relative to this directory. Refuse an occupied name.
    #[cfg(unix)]
    pub(crate) fn create_file(
        &self,
        name: &Path,
        access: nix::fcntl::OFlag,
        mode: nix::sys::stat::Mode,
    ) -> io::Result<File> {
        use nix::fcntl::{OFlag, openat};

        let flags = access | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        Ok(File::from(openat(&self.folder, name, flags, mode)?))
    }

    /// Clone an open source into one exclusively created child in this directory.
    /// The final name identifies an interrupted clone to its owner from the first byte.
    /// On systems where the clone creates its own entry, the open-file writer is unused.
    /// Report any failure to remove a partially filled file with the original error.
    pub fn clone_child(
        &self,
        parent: &Path,
        name: &Path,
        source: &File,
        write: impl FnOnce(&File, &File) -> io::Result<()>,
    ) -> Result<(), crate::AtomicWriteError> {
        check_child_name(name.as_os_str())?;
        self.require_named_entry(parent)?;
        #[cfg(target_os = "macos")]
        {
            let _ = write;
            crate::macos::volume::clone_child(source, &self.folder, name)?;
            self.require_named_entry(parent)?;
        }
        #[cfg(target_os = "linux")]
        {
            use nix::sys::statfs::fstatfs;

            // A mounted host folder can refuse private staging. Do not create
            // a doomed clone there when the source uses a different filesystem.
            if let (Ok(from), Ok(to)) = (fstatfs(source), fstatfs(&self.folder))
                && from.filesystem_type() != to.filesystem_type()
            {
                use nix::fcntl::AtFlags;
                use nix::sys::stat::fstatat;

                match fstatat(&self.folder, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                    Ok(_) => return Err(io::Error::from(ErrorKind::AlreadyExists).into()),
                    Err(nix::errno::Errno::ENOENT) => {}
                    Err(error) => return Err(io::Error::from(error).into()),
                }
                return Err(io::Error::from_raw_os_error(libc::EXDEV).into());
            }
        }
        #[cfg(not(target_os = "macos"))]
        self.create_written_child(parent, name, |file| write(source, file))?;
        Ok(())
    }

    /// Create a new empty file in this directory without following or
    /// replacing another entry. Flush the mark and check its original name.
    /// Fail on a collision, a changed parent or a displaced or linked file.
    pub fn create_empty_child(
        &self,
        parent: &Path,
        name: &Path,
    ) -> Result<File, crate::AtomicWriteError> {
        check_child_name(name.as_os_str())?;
        self.require_named_entry(parent)?;
        let mut identity = None;
        self.create_written_child(parent, name, |file| {
            identity = Some(crate::open_file_identity(file)?);
            file.sync_all()
        })?;
        let (file, facts) = self
            .open_isolated_file(parent, name)?
            .ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        if Some(facts.identity) != identity || facts.size != 0 {
            return Err(io::Error::from(ErrorKind::InvalidData).into());
        }
        Ok(file)
    }

    fn create_written_child(
        &self,
        parent: &Path,
        name: &Path,
        write: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<(), crate::AtomicWriteError> {
        #[cfg(unix)]
        {
            let file = self.create_file(
                name,
                nix::fcntl::OFlag::O_WRONLY,
                nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
            )?;
            if let Err(failure) = write(&file) {
                let removal_failure = self
                    .remove_regular_file_while(parent, name, &file, || Ok(true))
                    .err();
                return Err(crate::AtomicWriteError {
                    failure,
                    removal_failure,
                });
            }
        }
        #[cfg(target_os = "windows")]
        crate::windows::file_system::children::create_file(&self.folder, name.as_os_str(), write)?;
        self.require_named_entry(parent)?;
        Ok(())
    }

    /// Create a private directory and retain its original handle through publication.
    /// Refuse an occupied name, a displaced parent or a replacement child.
    pub fn create_held_private_child(&self, parent: &Path, name: &OsStr) -> io::Result<Self> {
        self.create_child(parent, name, true)
    }

    /// Create one directory with ordinary inherited access. Return its
    /// creation handle or fail on collision, redirection or a displaced name.
    pub fn create_held_child(&self, parent: &Path, name: &OsStr) -> io::Result<Self> {
        self.create_child(parent, name, false)
    }

    /// Create a directory for copied contents. Refuse a collision, redirection
    /// or displaced name. POSIX copies retain owner-only access unless the
    /// caller applies the source mode. Windows copies inherit the parent's ACL.
    pub fn create_held_copy_child(&self, parent: &Path, name: &OsStr) -> io::Result<Self> {
        self.create_child(parent, name, cfg!(unix))
    }

    fn create_child(&self, parent: &Path, name: &OsStr, private: bool) -> io::Result<Self> {
        check_child_name(name)?;
        self.require_named_entry(parent)?;
        let child = Self {
            folder: create_held_child(&self.folder, name, private)?,
        };
        self.require_named_entry(parent)?;
        child.require_named_entry(&parent.join(name))?;
        Ok(child)
    }

    /// Apply a copied directory's permissions by handle. Refuse a displaced
    /// name or a mode that would prevent the owner from reopening the copy.
    pub fn set_permissions(&self, path: &Path, permissions: Permissions) -> io::Result<()> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        self.require_named_entry(path)?;
        #[cfg(unix)]
        let expected = {
            // Group or other access to the original does not transfer to
            // the new owner. Verification and cleanup need read and search.
            let mode = permissions.mode();
            if mode & 0o500 != 0o500 {
                return Err(ErrorKind::PermissionDenied.into());
            }
            self.folder.set_permissions(permissions)?;
            mode
        };
        #[cfg(target_os = "windows")]
        let expected = {
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
            };

            let folder = crate::windows::entry_identity::open_entry_with_access(
                path,
                FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
            )?;
            if crate::open_file_identity(&folder)? != self.identity()? {
                return Err(ErrorKind::InvalidData.into());
            }
            self.require_named_entry(path)?;
            let readonly = permissions.readonly();
            folder.set_permissions(permissions)?;
            readonly
        };
        let applied = self.folder.metadata()?.permissions();
        #[cfg(unix)]
        let matches = applied.mode() == expected;
        #[cfg(windows)]
        let matches = applied.readonly() == expected;
        if !matches {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.require_named_entry(path)
    }

    /// Create a private child in one step without leaving staging entries beside it.
    /// Refuse an occupied name, a displaced parent or a system failure.
    pub fn create_private_child(&self, parent: &Path, name: &OsStr) -> io::Result<()> {
        #[cfg(unix)]
        {
            use nix::sys::stat::{Mode, mkdirat};

            check_child_name(name)?;
            self.require_named_entry(parent)?;
            mkdirat(&self.folder, name, Mode::S_IRWXU)?;
            self.require_named_entry(parent)
        }
        #[cfg(target_os = "windows")]
        {
            self.create_held_private_child(parent, name).map(drop)
        }
    }

    /// Where the held folder is now: a read of its handle's path and, where it stands, of whether
    /// that path lies in the system's trash. Blocks on the file system, so it runs off the async
    /// workers.
    pub fn read_place(&self) -> HeldFolderPlace {
        let path = match read_descriptor_path(&self.folder) {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => return HeldFolderPlace::Removed,
            Err(error) => return HeldFolderPlace::Unreadable(error),
        };
        match is_in_trash(&path) {
            Ok(true) => HeldFolderPlace::Removed,
            Ok(false) => HeldFolderPlace::Standing(path),
            Err(source) => HeldFolderPlace::Unreadable(io::Error::new(
                source.kind(),
                TrashReadError { path, source },
            )),
        }
    }
}

/// Refuse anything other than one direct entry name in a selected directory.
pub(crate) fn check_child_name(name: &OsStr) -> io::Result<()> {
    if Path::new(name).file_name() != Some(name) {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(())
}
