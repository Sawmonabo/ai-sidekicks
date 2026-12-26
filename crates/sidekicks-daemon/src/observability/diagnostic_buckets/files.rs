//! Diagnostic files selected through their actual parent. Keep both handles across
//! a read or a wait so a replacement cannot inherit the selected file's removal.

use std::fs::{File, TryLockError};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use sidekicks_platforms::{DirectoryIdentity, FileFacts, HeldFolder, file_facts_of};

/// A directory selected below the app's data folder without crossing a link or mount.
pub(crate) struct DiagnosticFolder {
    /// The directory name to verify before use.
    pub(crate) path: PathBuf,
    /// The original directory through listing, selection and mutation.
    pub(crate) held: HeldFolder,
}

/// A regular file with exactly one name when selected.
pub(crate) struct DiagnosticFile {
    /// A direct child name.
    pub(crate) name: String,
    /// The original open file.
    pub(crate) file: File,
    /// The identity, link count, size and times at selection.
    pub(crate) facts: FileFacts,
}

impl DiagnosticFolder {
    /// Open an existing folder. Fail on a missing or redirected path.
    pub(crate) fn open(data: &Path, path: &Path) -> io::Result<Self> {
        Ok(Self {
            held: HeldFolder::open_stored(data, path)?,
            path: path.to_owned(),
        })
    }

    /// Create the missing directories one at a time through their selected parents.
    pub(crate) fn create(data: &Path, path: &Path) -> io::Result<Self> {
        let relative = path
            .strip_prefix(data)
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut parent = Self::open(data, data)?;
        for component in relative.iter() {
            let child = parent.path.join(component);
            let next = match Self::open(data, &child) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match parent
                        .held
                        .create_held_private_child(&parent.path, component)
                    {
                        Ok(held) => Self { held, path: child },
                        Err(race) if race.kind() == io::ErrorKind::AlreadyExists => {
                            Self::open(data, &child)?
                        }
                        Err(failure) => return Err(failure),
                    }
                }
                result => result?,
            };
            parent.held.require_named_entry(&parent.path)?;
            parent = next;
        }
        Ok(parent)
    }

    /// Visit direct children only. Non-UTF-8 names cannot belong to an app writer.
    pub(crate) fn names(&self) -> io::Result<impl Iterator<Item = io::Result<String>> + use<>> {
        // entry_names consumes its handle. Verify both handles against the same identity.
        let identity = DirectoryIdentity::read(&self.path)?;
        self.held.require_identity(&self.path, identity)?;
        let listing = HeldFolder::open_stored(&self.path, &self.path)?;
        listing.require_identity(&self.path, identity)?;
        Ok(listing
            .entry_names()?
            .filter_map(|entry| entry.map(|name| name.into_string().ok()).transpose()))
    }

    /// Refuse links, special files and shared entries. Only absence returns none.
    pub(crate) fn select(&self, name: &str) -> io::Result<Option<DiagnosticFile>> {
        Ok(self
            .held
            .open_isolated_file(&self.path, Path::new(name))?
            .map(|(file, facts)| DiagnosticFile {
                name: name.to_owned(),
                file,
                facts,
            }))
    }

    /// Retire the selected entry only if the original file and caller's decision still hold.
    pub(crate) fn remove_while(
        &self,
        selected: &DiagnosticFile,
        permits: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<bool> {
        self.held.remove_regular_file_while(
            &self.path,
            Path::new(&selected.name),
            &selected.file,
            || {
                if !permits()? {
                    return Ok(false);
                }
                if file_facts_of(&selected.file)? != selected.facts {
                    return Err(io::Error::other(
                        "the diagnostic file changed before removal",
                    ));
                }
                Ok(true)
            },
        )
    }
}

impl DiagnosticFile {
    /// Skip a file a writer still holds. The selected handle keeps this lock until drop.
    pub(crate) fn lock_if_idle(&self) -> io::Result<bool> {
        match self.file.try_lock_shared() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Reject oversized inputs before allocation. Read only the selected bytes.
    pub(crate) fn read(&self, limit: usize) -> io::Result<Vec<u8>> {
        if self.facts.size > limit as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let len = usize::try_from(self.facts.size).map_err(|_| io::ErrorKind::FileTooLarge)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(io::Error::other)?;
        data.resize(len, 0);
        (&self.file).read_exact(&mut data)?;
        if file_facts_of(&self.file)? != self.facts {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(data)
    }
}
