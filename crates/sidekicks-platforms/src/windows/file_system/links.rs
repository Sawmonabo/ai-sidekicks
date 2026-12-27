//! Make a sibling of the destination while its parents are pinned. The
//! creating junction handle or the verified symbolic link excludes writers
//! and deleters through times, publication and failure cleanup.

use std::fs::{self, File, FileTimes};
use std::io;
use std::os::windows::fs::{FileTypeExt as _, OpenOptionsExt as _, symlink_dir, symlink_file};
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES, MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT};
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

use super::{children, discard_open_file, rename_open_file};
use crate::entry_identity::require_named_entry;
use crate::regular_write::staging_name;
use crate::windows::entry_identity::is_junction;
use crate::{
    AtomicWriteError, EntryIdentity, HeldFolder, IdentifiedEntry, file_facts_of, open_file_identity,
};

impl HeldFolder {
    /// Pin the selected link itself through the final check and disposition.
    /// Fail on a changed parent, type or identity without following the link.
    pub fn remove_selected_link(
        &self,
        folder: &Path,
        name: &Path,
        identity: EntryIdentity,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        let parents = super::hold_parents(folder, name, false)?;
        let parent = parents.last().expect("the open includes the root folder");
        crate::regular_write::verify_parent(Some(self), folder, parent)?;
        let link = File::options()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(folder.join(name))?;
        if open_file_identity(&link)? != identity || !link.metadata()?.is_symlink() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        check()?;
        self.require_named_entry(folder)?;
        discard_open_file(&link, None, 0)
    }
}

/// Keep native junctions distinct from symbolic links. Fail on a changed
/// entry or any native refusal. Never request additional token privileges.
pub(crate) fn copy(
    source: &Path,
    parent: &File,
    destination: &Path,
    entry: &IdentifiedEntry,
    preserve_times: bool,
    ready: impl FnOnce() -> io::Result<()>,
) -> io::Result<File> {
    let flags = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS;
    let original = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(flags)
        .open(source)?;
    if open_file_identity(&original)? != entry.identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let junction = is_junction(source)?;
    // A setup link needs no metadata changes. Create it exclusively in
    // place, so there is no temporary name to lose before the first open.
    if !junction && !preserve_times {
        let target = fs::read_link(source)?;
        ready()?;
        return make_symlink(&target, destination, entry, FILE_READ_ATTRIBUTES);
    }
    let stage = destination.with_file_name(staging_name()?);
    let link = if junction {
        children::create_junction(parent, stage.file_name().expect("a staged name"))?
    } else {
        make_symlink(
            &fs::read_link(source)?,
            &stage,
            entry,
            DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
        )?
    };
    let publish = || {
        if junction {
            copy_junction(&original, &link)?;
        }
        if preserve_times {
            link.set_times(
                FileTimes::new()
                    .set_accessed(entry.metadata.accessed()?)
                    .set_modified(entry.metadata.modified()?),
            )?;
        }
        ready()?;
        require_named_entry(source, &original)?;
        require_named_entry(&stage, &link)?;
        rename_open_file(&link, destination, false)
    };
    if let Err(failure) = publish() {
        if let Err(cleanup) = discard_open_file(&link, None, 0) {
            return Err(io::Error::other(AtomicWriteError {
                failure,
                removal_failure: Some(cleanup),
            }));
        }
        return Err(failure);
    }
    Ok(link)
}

// Use the system's symbolic link API to keep developer-mode support.
// Never remove or change a name that no longer identifies the intended link.
fn make_symlink(
    target: &Path,
    path: &Path,
    entry: &IdentifiedEntry,
    access: u32,
) -> io::Result<File> {
    let directory = entry.metadata.file_type().is_symlink_dir();
    if directory {
        symlink_dir(target, path)?;
    } else {
        symlink_file(target, path)?;
    }
    let link = File::options()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let kind = link.metadata()?.file_type();
    if !kind.is_symlink()
        || kind.is_symlink_dir() != directory
        || is_junction(path)?
        || fs::read_link(path)?.as_os_str() != target.as_os_str()
        || file_facts_of(&link)?.link_count != 1
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(link)
}

// A junction stores both a print name and a substitute name. Transfer both
// exactly, never replaying an unrelated reparse tag or an incomplete record.
fn copy_junction(original: &File, directory: &File) -> io::Result<()> {
    let mut data = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let mut bytes = 0;
    // SAFETY: the synchronous call borrows a live handle and writes at most
    // the supplied capacity. Both outputs stay alive through the call.
    let read = unsafe {
        DeviceIoControl(
            original.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            ptr::null(),
            0,
            data.as_mut_ptr().cast(),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
            &raw mut bytes,
            ptr::null_mut(),
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    // The common header carries a 32-bit tag, 16-bit payload size and
    // 16 reserved bits. The mount-point payload starts with four offsets/lengths.
    if bytes < 16
        || bytes > MAXIMUM_REPARSE_DATA_BUFFER_SIZE
        || data[..4] != IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes()
        || u32::from(u16::from_le_bytes([data[4], data[5]])) + 8 != bytes
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: the initialized record and returned count outlive this
    // synchronous call on the held empty directory. There is no output buffer.
    let set = unsafe {
        DeviceIoControl(
            directory.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            bytes,
            ptr::null_mut(),
            0,
            &raw mut bytes,
            ptr::null_mut(),
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
