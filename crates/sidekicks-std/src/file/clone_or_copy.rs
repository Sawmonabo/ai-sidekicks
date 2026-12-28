//! Copies from one selected file to a staged file in a selected directory.
//! A refused reflink falls back to a bounded read from the same handle.

use std::fs::{File, FileTimes};
use std::io::{self, Read, Seek as _};
use std::path::{Path, PathBuf};

use sidekicks_platforms::{
    CopyAccess, FileFacts, HeldFolder, IdentifiedEntry, entry_identity, file_facts_of,
    file_mode_from_metadata, file_mode_of,
};

use crate::cleanup_failures::CleanupFailures;
use crate::file::clone_open_file::clone_bytes;
use crate::missing_entry::MissingEntry as _;

/// Observe the staged file before publication. A failure discards the stage.
pub(super) type CopyProgress<'a> = &'a (dyn Fn(&File) -> io::Result<()> + Sync);

/// A trusted directory retained through selection and publication. Descendants
/// must remain below it, without links or a change of mount.
#[derive(Debug)]
pub struct CopyRoot {
    path: PathBuf,
    held: HeldFolder,
}

/// The copy's source, open until its last check before publication.
pub struct CopySource<'a> {
    root: &'a CopyRoot,
    path: &'a Path,
    parent: HeldFolder,
    file: File,
    facts: FileFacts,
    mode: u32,
    times: Option<FileTimes>,
    progress: Option<CopyProgress<'a>>,
    check_stream: Option<&'a (dyn Fn() -> io::Result<()> + Sync)>,
}

/// A completed copy, held through its caller's decision to keep or remove it.
/// Dropping the handles leaves the copy in place.
#[derive(Debug)]
pub struct PublishedCopy {
    parent: HeldFolder,
    path: PathBuf,
    file: File,
    facts: FileFacts,
}

/// The destination selected by a caller for one copy.
#[derive(Clone, Copy)]
pub enum CopyPolicy {
    /// Preserve the source mode and never replace an entry.
    Create,
    /// Preserve the source mode, replacing an isolated earlier copy if present.
    Replace,
    /// Create a writable private service record even from a read-only archive.
    Private,
}

impl CopyRoot {
    /// Select an existing root on its owning disk. Refuse a final link.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_if_present(path)?.ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// Select an optional root. Once opened, a change of name is an error.
    pub fn open_if_present(path: &Path) -> io::Result<Option<Self>> {
        let Some(held) = HeldFolder::open_stored(path, path).none_if_missing()? else {
            return Ok(None);
        };
        Self::from_held(path, held).map(Some)
    }

    /// Retain an already selected directory. Refuse a displaced name.
    pub fn from_held(path: &Path, held: HeldFolder) -> io::Result<Self> {
        held.require_named_entry(path)?;
        Ok(Self {
            path: path.to_owned(),
            held,
        })
    }

    /// Select the trusted directory containing a single file.
    pub fn parent_of(path: &Path) -> io::Result<Self> {
        Self::open(parent(path)?)
    }

    /// Verify this root and select one of its real directories.
    pub fn folder(&self, path: &Path) -> io::Result<HeldFolder> {
        self.folder_if_present(path)?
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// An absent child is optional. Losing the selected root always fails.
    pub fn folder_if_present(&self, path: &Path) -> io::Result<Option<HeldFolder>> {
        self.held.require_named_entry(&self.path)?;
        let folder = HeldFolder::open_stored(&self.path, path).none_if_missing()?;
        if let Some(held) = &folder {
            held.require_named_entry(path)?;
        }
        self.held.require_named_entry(&self.path)?;
        Ok(folder)
    }

    /// Select a single-name regular file. Return the open error unchanged
    /// before touching the destination. Blocks on the file system.
    pub fn source<'a>(&'a self, path: &'a Path) -> io::Result<CopySource<'a>> {
        self.source_if_present(path)?
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// Return none only for an absent file or subfolder beneath this live root.
    pub fn source_if_present<'a>(&'a self, path: &'a Path) -> io::Result<Option<CopySource<'a>>> {
        let folder = parent(path)?;
        let Some(held) = self.folder_if_present(folder)? else {
            return Ok(None);
        };
        let opened = held.open_isolated_file(folder, name(path)?)?;
        self.held.require_named_entry(&self.path)?;
        let Some((file, facts)) = opened else {
            return Ok(None);
        };
        let mode = file_mode_of(&file)?;
        Ok(Some(CopySource {
            root: self,
            path,
            parent: held,
            file,
            facts,
            mode,
            times: None,
            progress: None,
            check_stream: None,
        }))
    }

    /// Remove a previously published file after checking the original root,
    /// entry and recorded facts. A file already gone needs no removal.
    pub fn remove_copy(&self, path: &Path, facts: FileFacts) -> io::Result<()> {
        let folder = parent(path)?;
        let held = self.folder(folder)?;
        let Some((file, _)) = held.open_isolated_file(folder, name(path)?)? else {
            return Ok(());
        };
        PublishedCopy {
            parent: held,
            path: path.to_owned(),
            file,
            facts,
        }
        .remove(self)
    }

    // A user tree may itself contain several names for one file. Each gets
    // its own independent copy. Never follow a link substituted since listing.
    pub(super) fn tree_source<'a>(
        &'a self,
        path: &'a Path,
        entry: &IdentifiedEntry,
        times: Option<FileTimes>,
        progress: Option<CopyProgress<'a>>,
    ) -> io::Result<CopySource<'a>> {
        let folder = parent(path)?;
        let held = self.folder(folder)?;
        let (file, facts) = held
            .open_regular_file(folder, name(path)?)?
            .ok_or(io::ErrorKind::NotFound)?;
        let mode = file_mode_from_metadata(&entry.metadata);
        if facts.identity != entry.identity
            || facts.size != entry.metadata.len()
            || file.metadata()?.modified()? != entry.metadata.modified()?
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(CopySource {
            root: self,
            path,
            parent: held,
            file,
            facts,
            mode,
            times,
            progress,
            check_stream: None,
        })
    }
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

fn name(path: &Path) -> io::Result<&Path> {
    Ok(Path::new(
        path.file_name().ok_or(io::ErrorKind::InvalidInput)?,
    ))
}

impl<'a> CopySource<'a> {
    /// Check cancellation during a streaming fallback without changing the
    /// final ownership check or making ordinary copies give up kernel copying.
    #[must_use]
    pub fn check_stream(mut self, check: &'a (dyn Fn() -> io::Result<()> + Sync)) -> Self {
        self.check_stream = Some(check);
        self
    }

    /// Facts read from the selected file that this copy will use.
    pub fn facts(&self) -> FileFacts {
        self.facts
    }

    /// Place this file under `root`, checking caller ownership after the flush.
    /// Retain the completed file for the caller. An occupied create returns
    /// `AlreadyExists`. A displaced file or a failed cleanup is an error.
    pub fn clone_or_copy(
        self,
        root: &CopyRoot,
        destination: &Path,
        policy: CopyPolicy,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<PublishedCopy> {
        // Empty files need neither a clone nor the source's file system support.
        let clone = self.facts.size != 0;
        self.publish(root, destination, policy, clone, check)
    }

    fn verify(&self) -> io::Result<()> {
        let folder = parent(self.path)?;
        self.root.folder(folder)?;
        self.parent.require_named_entry(folder)?;
        if entry_identity(self.path)?.identity != self.facts.identity
            || file_mode_of(&self.file)? != self.mode
            || file_facts_of(&self.file)? != self.facts
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn publish(
        self,
        root: &CopyRoot,
        destination: &Path,
        policy: CopyPolicy,
        clone: bool,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<PublishedCopy> {
        self.verify()?;
        let folder = parent(destination)?;
        let leaf = name(destination)?;
        let held = root.folder(folder)?;
        let previous = match policy {
            CopyPolicy::Replace => held.open_isolated_file(folder, leaf)?,
            CopyPolicy::Create | CopyPolicy::Private => {
                if entry_identity(destination).none_if_missing()?.is_some() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                None
            }
        };
        if previous
            .as_ref()
            .is_some_and(|(_, facts)| facts.identity == self.facts.identity)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let access = match policy {
            CopyPolicy::Private => CopyAccess::Private {
                require_clone_refusal: false,
            },
            CopyPolicy::Create | CopyPolicy::Replace => CopyAccess::Exact {
                mode: self.mode,
                replacing: previous.as_ref().map(|(file, _)| file),
            },
        };
        let staged = held
            .copy_file_while(
                destination,
                access,
                clone.then_some(&self.file),
                clone_bytes,
                |file, cloned| {
                    if let Some(progress) = self.progress {
                        progress(file)?;
                    }
                    if !cloned {
                        let mut source = &self.file;
                        source.rewind()?;
                        let mut reader = source.take(self.facts.size);
                        let copied = if let Some(check) = self.check_stream {
                            io::copy(&mut reader, &mut super::write_while(&mut *file, check))?
                        } else {
                            io::copy(&mut reader, file)?
                        };
                        if copied != self.facts.size {
                            return Err(io::ErrorKind::UnexpectedEof.into());
                        }
                    }
                    if file.metadata()?.len() != self.facts.size {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if let Some(times) = self.times {
                        file.set_times(times)?;
                    }
                    Ok(())
                },
                || {
                    self.verify()?;
                    root.folder(folder)?;
                    if let Some((original, facts)) = &previous
                        && file_facts_of(original)? != *facts
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    check()
                },
            )
            .map_err(|error| match error.removal_failure {
                Some(cleanup) => {
                    CleanupFailures::new(error.failure, vec![cleanup], "copying the file")
                        .into_io_error()
                }
                None => error.failure,
            })?
            .ok_or(io::ErrorKind::AlreadyExists)?;
        // The staged handle retains identity even when the mode or ACL of
        // the new copy would deny another read. Never reopen it by name.
        let facts = file_facts_of(&staged).map_err(|failure| {
            if previous.is_some() {
                failure
            } else {
                unconfirmed_copy(failure)
            }
        })?;
        if facts.size != self.facts.size || facts.link_count != 1 {
            // A later write or link is not ours to remove.
            return Err(unconfirmed_copy(io::ErrorKind::InvalidData.into()));
        }
        let published = PublishedCopy {
            parent: held,
            path: destination.to_owned(),
            file: staged,
            facts,
        };
        if let Err(failure) = published.confirm(root) {
            return Err(if previous.is_none() {
                published.rollback(root, failure)
            } else {
                failure
            });
        }
        Ok(published)
    }
}

impl PublishedCopy {
    /// Keep only the facts for later removal if the published copy can be
    /// opened for reading. Otherwise undo this creation while it is held.
    pub fn into_readable_facts(self, root: &CopyRoot) -> io::Result<FileFacts> {
        let checked = root.source(&self.path).and_then(|opened| {
            if opened.facts != self.facts {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(self.facts)
        });
        checked.map_err(|failure| self.rollback(root, failure))
    }

    fn rollback(self, root: &CopyRoot, failure: io::Error) -> io::Error {
        match self.remove(root) {
            Ok(()) => failure,
            Err(cleanup) => {
                CleanupFailures::new(failure, vec![cleanup], "publishing the copy").into_io_error()
            }
        }
    }

    /// Undo only the unchanged copy under the original root. A later edit,
    /// additional name or replacement fails the removal. Blocks on disk.
    pub fn remove(self, root: &CopyRoot) -> io::Result<()> {
        let removed = self.parent.remove_regular_file_while(
            parent(&self.path)?,
            name(&self.path)?,
            &self.file,
            || {
                self.confirm(root)?;
                Ok(true)
            },
        )?;
        if !removed {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn confirm(&self, root: &CopyRoot) -> io::Result<()> {
        let folder = parent(&self.path)?;
        root.folder(folder)?;
        self.parent.require_named_entry(folder)?;
        if entry_identity(&self.path)?.identity != self.facts.identity
            || file_facts_of(&self.file)? != self.facts
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

fn unconfirmed_copy(failure: io::Error) -> io::Error {
    let cleanup = io::Error::other("the published copy could not be verified for removal");
    CleanupFailures::new(failure, vec![cleanup], "publishing the copy").into_io_error()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;

    use sidekicks_platforms::{is_superuser, make_unreadable};

    use super::{CopyPolicy, CopyRoot};

    // Kills the truncating byte copy the clone falls back to.
    #[test]
    fn a_copy_is_published_whole_and_failures_leave_the_target_as_it_was() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let root = CopyRoot::open(scratch.path()).expect("a selected parent");
        let copy = |source: &std::path::Path, destination: &std::path::Path, clone| {
            root.source(source)?
                .publish(&root, destination, CopyPolicy::Create, clone, || Ok(()))
        };
        let unreadable = scratch.path().join("folder");
        fs::create_dir(&unreadable).expect("a folder whose read fails is made");
        let destination = scratch.path().join("destination");

        assert!(copy(&unreadable, &destination, false).is_err());
        assert!(
            !destination.exists(),
            "a failed copy leaves nothing at the target"
        );
        assert_eq!(
            fs::read_dir(scratch.path())
                .expect("the scratch folder lists")
                .count(),
            1,
            "nor a temporary file beside it"
        );

        let source = scratch.path().join("source");
        fs::write(&source, b"the source's bytes").expect("the source is written");
        fs::write(&destination, b"written since").expect("the target is written");
        for clone in [true, false] {
            let refusal =
                copy(&source, &destination, clone).expect_err("an entry is never replaced");
            assert_eq!(refusal.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(
                fs::read(&destination).expect("the target reads"),
                b"written since"
            );
        }

        fs::remove_file(&destination).expect("the target is removed");
        copy(&source, &destination, false).expect("the copy is made");
        assert_eq!(
            fs::read(&destination).expect("the copy reads"),
            b"the source's bytes"
        );

        // A superuser can still read the source after its read permission is removed.
        if is_superuser() {
            return;
        }
        fs::write(&destination, b"written before").expect("the target is rewritten");
        let _unreadable = make_unreadable(&source).expect("the source is made unreadable");

        let refusal =
            copy(&source, &destination, true).expect_err("an unreadable source is not copied");
        assert_eq!(refusal.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            fs::read(&destination).expect("the target reads"),
            b"written before"
        );
    }
}
