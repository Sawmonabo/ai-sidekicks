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
        Self::open_copy(parent, folder, original, false)
    }

    /// Reserve a locked copy outside the final directory. On Windows the
    /// temporary itself must be private even if its parent is shared.
    pub fn create_private_copy(parent: &HeldFolder, folder: &Path) -> io::Result<Self> {
        Self::open_copy(parent, folder, None, true)
    }

    fn open_copy(
        parent: &HeldFolder,
        folder: &Path,
        original: Option<&File>,
        private: bool,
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

            // Both modes always use a private directory on POSIX.
            let _ = private;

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
                    |failure| match stage.remove_empty_copy_stage(&destination, &path) {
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
            if private {
                parent.create_temporary_child(
                    folder,
                    Path::new(&name),
                    TemporaryAccess::Private,
                    true,
                )?
            } else {
                parent.create_copy_child(folder, Path::new(&name), original)?
            },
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

    /// Move a completed copy between selected parents on one volume. Fail
    /// on a displaced file, an occupied target or a failed check. Keep the
    /// receipt responsible for an interrupted move until both parents flush.
    pub fn move_copy_while(
        self,
        source: &HeldFolder,
        destination: &HeldFolder,
        path: &Path,
        ready: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<crate::FileFacts> {
        if !matches!(self.cleanup, Cleanup::Keep) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let entry = self.copy_entry()?.0.to_owned();
        let parent = entry.parent().ok_or(io::ErrorKind::InvalidInput)?;
        source.require_named_entry(parent)?;
        let file = crate::retain_file_attributes(&self.file)?;
        #[cfg(unix)]
        self.parent.move_regular_file_while(
            self.folder(),
            self.name(),
            &file,
            destination,
            path,
            ready,
        )?;
        #[cfg(target_os = "windows")]
        {
            // Release the writer before acquiring DELETE through the selected file.
            self.keep();
            let name = Path::new(entry.file_name().ok_or(io::ErrorKind::InvalidInput)?);
            source.move_regular_file_while(parent, name, &file, destination, path, ready)?;
        }
        destination.flush(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        #[cfg(unix)]
        {
            self.parent.flush(self.folder())?;
            self.parent.remove_empty_copy_stage(source, self.folder())?;
        }
        source.flush(parent)?;
        crate::file_facts_of(&file)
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
    /// Check the nearest existing parent's permissions without writing. Refuse
    /// a displaced original or known failure to retain its access on publication.
    pub fn check_copy_access(
        &self,
        folder: &Path,
        original: Option<(&Path, &File)>,
        needs_directory: bool,
    ) -> io::Result<()> {
        self.require_named_entry(folder)?;
        if let Some((name, file)) = original {
            check_child_name(name.as_os_str())?;
            crate::entry_identity::require_named_entry(&folder.join(name), file)?;
            if self.replacement_access(file)?.is_none() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        self.require_copy_access(folder, original, needs_directory)?;
        self.require_named_entry(folder)
    }

    /// Reserve the location of a displaced original. POSIX uses one private
    /// folder through retirement. Windows renames and deletes by pinned handle.
    /// Refuse an ambiguous stage before moving any user file.
    pub fn reserve_claim(
        &self,
        folder: &Path,
        name: &Path,
    ) -> io::Result<Option<DirectoryIdentity>> {
        check_child_name(name.as_os_str())?;
        self.require_named_entry(folder)?;
        #[cfg(unix)]
        {
            let stage = self.create_held_private_child(folder, name.as_os_str())?;
            let path = folder.join(name);
            let result = stage
                .lock_copy_stage(&path)
                .and_then(|()| DirectoryIdentity::from_open_directory(&stage.folder))
                .and_then(|identity| {
                    if identity.is_ambiguous() {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                    Ok(Some(identity))
                });
            if result.is_err() {
                stage.remove_empty_copy_stage(self, &path)?;
            }
            result
        }
        #[cfg(target_os = "windows")]
        Ok(None)
    }

    /// Open only the recorded claim, including an interrupted retirement.
    /// A missing claim has no original to return. Refuse a changed folder.
    pub fn claimed_file(
        &self,
        folder: &Path,
        name: &Path,
        directory: Option<DirectoryIdentity>,
    ) -> io::Result<Option<File>> {
        check_child_name(name.as_os_str())?;
        self.require_named_entry(folder)?;
        #[cfg(unix)]
        {
            let path = folder.join(name);
            let stage = match self.claim_stage(folder, name, directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                result => result?,
            };
            Ok(stage.copy_payload(&path)?.map(|(_, file, _)| file))
        }
        #[cfg(target_os = "windows")]
        {
            if directory.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(self.open_isolated_file(folder, name)?.map(|(file, _)| file))
        }
    }

    /// Move an existing regular file into its reserved location. Refuse a
    /// collision or changed selection. Never replace an occupied name.
    pub fn claim_regular_file_while(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        claim: &Path,
        directory: Option<DirectoryIdentity>,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            check_child_name(name.as_os_str())?;
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.claim_selected_file(folder, name, file, claim, directory, check)
        }
        #[cfg(target_os = "windows")]
        {
            if directory.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.rename_regular_file_while(folder, name, file, claim, check)
        }
    }

    /// Return an unpublished claim exclusively to its original name. Fail on a
    /// different file, changed reservation or a later occupant of that name.
    pub fn return_claim_while(
        &self,
        folder: &Path,
        claim: &Path,
        directory: Option<DirectoryIdentity>,
        file: &File,
        target: &Path,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            check_child_name(target.as_os_str())?;
            let stage = self.claim_stage(folder, claim, directory)?;
            check()?;
            stage.publish_copy_payload(&folder.join(claim), file, self, target)
        }
        #[cfg(target_os = "windows")]
        {
            if directory.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.rename_regular_file_while(folder, claim, file, target, check)
        }
    }
}
