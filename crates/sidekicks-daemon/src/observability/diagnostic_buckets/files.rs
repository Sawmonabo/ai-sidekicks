//! Diagnostic files selected through their actual parent. Keep both handles across
//! a read or a wait so a replacement cannot inherit the selected file's removal.

use std::fs::{File, TryLockError};
use std::io::{self, Read as _};
use std::path::Path;

use sidekicks_platforms::{DirectoryIdentity, FileFacts, HeldFolder, file_facts_of};
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};

/// Keep the original data folder and every selected ancestor across waits.
pub(crate) enum DiagnosticFolder {
    /// The crash report key sits directly in the data folder.
    Root(RemovalRoot),
    /// A selected log, dump or report folder.
    Tree(StoredTree),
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
    /// Only an absent child is optional. Fail on a missing or redirected data folder.
    pub(crate) fn open(data: &RemovalRoot, path: &Path) -> io::Result<Option<Self>> {
        if path == data.path() {
            data.verify()?;
            return Ok(Some(Self::Root(data.clone())));
        }
        let tree = data.select(path)?;
        Ok(tree.is_present().then_some(Self::Tree(tree)))
    }

    /// The path bound to the original directory.
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Root(root) => root.path(),
            Self::Tree(tree) => tree.path(),
        }
    }

    /// Borrow the selected folder. Fail if it or its ancestry changed.
    pub(crate) fn held(&self) -> io::Result<&HeldFolder> {
        match self {
            Self::Root(root) => root.held(),
            Self::Tree(tree) => tree.held(),
        }
    }

    /// Visit direct children only. Non-UTF-8 names cannot belong to an app writer.
    pub(crate) fn names(&self) -> io::Result<impl Iterator<Item = io::Result<String>> + use<>> {
        // entry_names consumes its handle. Verify both handles against the same identity.
        let identity = DirectoryIdentity::read(self.path())?;
        let listing = HeldFolder::open_stored(self.path(), self.path())?;
        listing.require_identity(self.path(), identity)?;
        self.held()?.require_identity(self.path(), identity)?;
        Ok(listing
            .entry_names()?
            .filter_map(|entry| entry.map(|name| name.into_string().ok()).transpose()))
    }

    /// Refuse links, special files and shared entries. Only absence returns none.
    pub(crate) fn select(&self, name: &str) -> io::Result<Option<DiagnosticFile>> {
        let selected = self
            .held()?
            .open_isolated_file(self.path(), Path::new(name))?;
        self.held()?;
        Ok(selected.map(|(file, facts)| DiagnosticFile {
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
        self.held()?.remove_regular_file_while(
            self.path(),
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
                self.held()?;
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
        let len = usize::try_from(self.facts.size)
            .map_err(|error| io::Error::new(io::ErrorKind::FileTooLarge, error))?;
        if len > limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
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
