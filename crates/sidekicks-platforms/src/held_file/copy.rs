//! A locked copy retains both its parent and a verifiable identity through publication.

use std::fs::File;
use std::io;
use std::path::Path;

use super::{Cleanup, HeldTemporary, TemporaryAccess, check_child_name};
#[cfg(unix)]
use crate::AtomicWriteError;
use crate::{DirectoryIdentity, HeldFolder, LeftoverSweep};

impl HeldTemporary {
    /// Start a locked copy. On POSIX a private stage protects the source of the
    /// rename. Windows pins the file itself against deletion and other writers.
    /// Refuse a collision, an unsuccessful lock or a displaced parent.
    /// On Windows an original supplies the access list for a replacement
    /// before the stage receives any private bytes.
    pub fn create_copy(
        parent: &HeldFolder,
        folder: &Path,
        original: Option<&File>,
    ) -> io::Result<Self> {
        let name = crate::regular_write::staging_name()?;
        let path = folder.join(&name);
        let access = TemporaryAccess::Mode(0o600);
        let destination = HeldFolder {
            folder: parent.folder.try_clone()?,
        };
        #[cfg(unix)]
        let (parent, file, path) = {
            use nix::fcntl::OFlag;
            use nix::sys::stat::Mode;

            if let Some(file) = original
                && parent.replacement_access(file)?.is_none()
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }

            let stage = parent.create_held_private_child(folder, name.as_ref())?;
            let contents = Path::new(crate::regular_write::STAGE_CONTENTS);
            let file = stage
                .lock_copy_stage(&path)
                .and_then(|()| {
                    stage.create_file(contents, OFlag::O_RDWR, Mode::S_IRUSR | Mode::S_IWUSR)
                })
                .map_err(
                    |failure| match stage.remove_copy_stage(&destination, &path) {
                        Ok(()) => failure,
                        Err(cleanup) => io::Error::other(AtomicWriteError {
                            failure,
                            removal_failure: Some(cleanup),
                        }),
                    },
                )?;
            (stage, file, path.join(contents))
        };
        #[cfg(target_os = "windows")]
        let (parent, file) = (
            destination,
            parent.create_copy_child(folder, Path::new(&name), original)?,
        );
        // Even a failed first stat can leave a provably empty entry to retire.
        let facts = crate::file_facts_of(&file);
        let copy = Self {
            file,
            parent,
            path,
            access,
            sweep: LeftoverSweep::Swept,
            cleanup: Cleanup::EmptyCopy {
                facts: facts.as_ref().ok().copied(),
                #[cfg(unix)]
                destination,
            },
        };
        if let Err(failure) = facts
            .and_then(|_| copy.file.try_lock().map_err(io::Error::from))
            .and_then(|()| copy.verify())
        {
            return Err(io::Error::new(failure.kind(), copy.failed(failure)));
        }
        Ok(copy)
    }

    /// Transfer cleanup to the caller's receipt before writing any bytes.
    /// Refuse changes made while the reservation was being recorded.
    pub fn begin_copy(&mut self) -> io::Result<&File> {
        if !matches!(self.cleanup, Cleanup::EmptyCopy { .. }) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.verify()?;
        self.cleanup = Cleanup::Keep;
        Ok(&self.file)
    }

    /// The direct entry holding this copy, with its directory generation if
    /// the system uses a directory stage. Fail on a lost selection.
    pub fn copy_entry(&self) -> io::Result<(&Path, Option<DirectoryIdentity>)> {
        self.verify()?;
        #[cfg(unix)]
        {
            let identity = DirectoryIdentity::from_open_directory(&self.parent.folder)?;
            Ok((self.folder(), Some(identity)))
        }
        #[cfg(target_os = "windows")]
        Ok((self.path(), None))
    }

    /// Publish an exclusively created copy into the originally selected parent.
    /// Refuse a changed copy, a failed check, a lost name or a creation race.
    pub fn publish_copy_while(
        self,
        destination: &HeldFolder,
        target: &Path,
        ready: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if !matches!(self.cleanup, Cleanup::Keep) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        check_child_name(target.as_os_str())?;
        let (entry, _) = self.copy_entry()?;
        let path = entry.parent().ok_or(io::ErrorKind::InvalidInput)?;
        destination.require_named_entry(path)?;
        #[cfg(unix)]
        {
            ready()?;
            self.verify()?;
            self.parent
                .publish_copy_payload(self.folder(), &self.file, destination, target)
        }
        #[cfg(target_os = "windows")]
        {
            let mut copy = self;
            copy.publish_new_while(target, ready)
        }
    }

    /// Apply the saved permissions on the locked stage only. Refuse changes
    /// to the selected access list or any loss of the stage before publication.
    pub fn finish_copy(&self, mode: u32, original: Option<&File>) -> io::Result<()> {
        if !matches!(self.cleanup, Cleanup::Keep) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.verify()?;
        self.set_copy_permissions(mode, original)?;
        crate::flush_open_file(&self.file)?;
        #[cfg(unix)]
        self.parent.flush(self.folder())?;
        if crate::file_mode_of(&self.file)? != mode {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.verify()
    }
}

impl HeldFolder {
    /// Move an existing regular file to a unique, reserved sibling before
    /// publishing its replacement. Refuse a collision or changed selection.
    /// A competing entry may return only into the original, still-vacant name.
    pub fn claim_regular_file_while(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        claim: &Path,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            check_child_name(name.as_os_str())?;
            check_child_name(claim.as_os_str())?;
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.claim_selected_file(folder, name, file, claim, check)
        }
        // The Windows operation pins the original by handle before the check.
        #[cfg(target_os = "windows")]
        self.rename_regular_file_while(folder, name, file, claim, check)
    }
}
