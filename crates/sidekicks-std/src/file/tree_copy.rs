//! The one recursive copy of a tree. The copy walks every entry under its source, nothing ignored
//! and no link followed: each folder is made and takes its source's mode once its entries are in,
//! each file is cloned where the file system makes one (its mode kept either way), and each link is
//! made again pointing where it pointed. A copy into a tree that has entries keeps them; a copy
//! into a folder of its own keeps each file's and link's times.

use std::ffi::OsString;
use std::fs::{File, FileTimes, Metadata, Permissions};
use std::io;
use std::path::{Path, PathBuf};
use std::vec::IntoIter;

use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, IdentifiedEntry, check_no_nested_mounts,
    entry_identity, real_path, recreate_link,
};

use crate::file::clone_or_copy::{CopyPolicy, CopyProgress, CopyRoot};
use crate::missing_entry::MissingEntry as _;

// Keep eight recent directory streams and selected pairs. Reserve room for
// wider ancestors and filesystems without persistent directory identities.
// At most 32 streams and 32 pairs stay open, independent of depth. Charge
// pending names across the entire walk, including each string's storage.
const OPEN_LEVELS: usize = 8;
const MAX_OPEN_LEVELS: usize = 32;
const PENDING_NAME_BYTES: usize = 2 * 1024 * 1024;

type ReserveFolder<'a> = &'a mut dyn FnMut(&HeldFolder) -> io::Result<()>;

/// What a copy does with what its destination already has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeCopyPolicy {
    /// A copy into a tree: an entry the tree already has is kept and logged by its path from the
    /// folder the copy lands in, never copied over, and a folder both have is copied into.
    KeepExisting,
    /// A copy into a folder of its own: the destination is made by the copy, every entry is new,
    /// and each file and link keeps its source's times; anything already there fails the copy.
    IntoEmpty,
}

/// The selected stage of a copy, for tracking progress or recording ownership.
pub trait TreeCopyFollower: Sync {
    /// Observe the active file before rename. An error stops publication
    /// and the copy owner discards its selected stage.
    fn file_began(&self, destination: &Path, stage: &File) -> io::Result<()>;

    /// The file last begun is copied whole, `bytes` long as the source read when it began.
    fn file_copied(&self, bytes: u64);
}

/// Why a copy stopped; what it copied before stays where it is.
#[derive(Debug, thiserror::Error)]
pub enum TreeCopyError {
    /// The walk of the source failed.
    #[error("the folder to copy could not be read")]
    Walk(#[source] io::Error),
    /// One entry could not be read or copied.
    #[error("{} could not be copied", .path.display())]
    Entry {
        /// The entry's source.
        path: PathBuf,
        /// The read's or the copy's failure.
        #[source]
        source: io::Error,
    },
}

/// What became of one entry in a tree copy.
pub enum EntryCopy {
    /// Copied, or for a folder both have, copied into.
    Copied,
    /// The destination's own entry kept; a folder kept so is not copied into.
    Kept,
}

/// Copies `source`, a folder, a file or a link, to `destination` under `policy`, telling
/// `follower` of each file. Blocks on the file system, so it runs on a blocking thread. Fails with
/// the walk's failure or the first entry that could not be copied.
pub fn copy_tree(
    source: &Path,
    destination: &Path,
    policy: TreeCopyPolicy,
    follower: Option<&dyn TreeCopyFollower>,
) -> Result<(), TreeCopyError> {
    let from = source.parent().ok_or_else(|| TreeCopyError::Entry {
        path: source.to_owned(),
        source: io::ErrorKind::InvalidInput.into(),
    })?;
    let to = destination.parent().ok_or_else(|| TreeCopyError::Entry {
        path: destination.to_owned(),
        source: io::ErrorKind::InvalidInput.into(),
    })?;
    copy_tree_beneath((from, source), (to, destination), policy, follower, None)
}

/// Copy as in [`copy_tree`], with the trusted root of each path supplied by
/// the caller. A nested file must remain under its root through publication.
/// Supplying a reservation selects an exclusively created directory by
/// its creation handle before any child is copied.
pub fn copy_tree_beneath(
    (source_root, source): (&Path, &Path),
    (destination_root, destination): (&Path, &Path),
    policy: TreeCopyPolicy,
    follower: Option<&dyn TreeCopyFollower>,
    mut reserve: Option<ReserveFolder<'_>>,
) -> Result<(), TreeCopyError> {
    let select = |path: &Path| {
        CopyRoot::open(path).map_err(|source| TreeCopyError::Entry {
            path: path.to_owned(),
            source,
        })
    };
    let from = select(source_root)?;
    let to = select(destination_root)?;
    let parents = FolderCopy::parents((&from, source), (&to, destination)).map_err(|failure| {
        TreeCopyError::Entry {
            path: source.to_owned(),
            source: failure,
        }
    })?;
    let mut folders: Vec<FolderCopy> = Vec::new();
    copy_entries(source, destination, |path, target, entry| {
        // Leave one branch before entering its sibling. Only the ancestors
        // of the current entry need handles, including for the final chmod.
        while folders
            .last()
            .is_some_and(|folder| !path.starts_with(&folder.source))
        {
            folders
                .pop()
                .expect("a selected folder")
                .finish(&from, &to)?;
        }
        if let Some(parent) = folders.last_mut() {
            parent.resume(&from, &to)?;
        }
        let current = folders.last().unwrap_or(&parents);
        let check = || {
            parents.verify()?;
            for folder in &folders {
                folder.verify()?;
            }
            Ok::<_, io::Error>(())
        };
        // Regular file selection opens both parents below the original roots.
        // Directory and link creation instead reuse the walk's retained handles.
        if !entry.metadata.is_file() {
            from.folder(&current.source)?;
            to.folder(&current.destination)?;
        }
        check()?;
        if reserve.is_some() && (!entry.is_folder || policy != TreeCopyPolicy::IntoEmpty) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if entry.is_folder {
            let Some(folder) = current.enter((&from, path), (&to, target), entry, policy)? else {
                return Ok(EntryCopy::Kept);
            };
            if let Some(select) = reserve.take() {
                select(folder.to.held())?;
            }
            check()?;
            folder.verify()?;
            if let Some(index) = folders.len().checked_sub(OPEN_LEVELS) {
                folders[index].suspend()?;
                if folders.iter().filter(|folder| folder.is_held()).count() >= MAX_OPEN_LEVELS {
                    return Err(too_many_handles());
                }
            }
            folders.push(folder);
            return Ok(EntryCopy::Copied);
        }
        let result = if entry.metadata.is_symlink() {
            recreate_link(
                (source_root, current.from.held(), path),
                (destination_root, current.to.held(), target),
                entry,
                policy == TreeCopyPolicy::IntoEmpty,
                check,
            )
        } else if entry.metadata.is_file() {
            let times = (policy == TreeCopyPolicy::IntoEmpty)
                .then(|| times_of(&entry.metadata))
                .transpose()?;
            let report = |staged: &File| {
                if let Some(follower) = follower {
                    follower.file_began(target, staged)?;
                }
                Ok(())
            };
            let progress = follower.map(|_| &report as CopyProgress<'_>);
            let file = from.tree_source(path, entry, times, progress)?;
            file.clone_or_copy(&to, target, CopyPolicy::Create, check)
                .map(|_| {
                    if let Some(follower) = follower {
                        follower.file_copied(entry.metadata.len());
                    }
                })
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the entry is neither a folder, a file nor a link",
            ));
        };
        match result {
            Ok(()) => Ok(EntryCopy::Copied),
            Err(error)
                if keep_existing(&error, policy)
                    && entry_identity(target).none_if_missing()?.is_some() =>
            {
                Ok(EntryCopy::Kept)
            }
            Err(error) => Err(error),
        }
    })?;
    for mut folder in folders.into_iter().rev() {
        folder
            .finish(&from, &to)
            .map_err(|source| TreeCopyError::Entry {
                path: folder.destination,
                source,
            })?;
    }
    Ok(())
}

struct FolderCopy {
    source: PathBuf,
    destination: PathBuf,
    from: Directory,
    to: Directory,
    permissions: Option<Permissions>,
}

impl FolderCopy {
    fn parents(
        (from, source): (&CopyRoot, &Path),
        (to, destination): (&CopyRoot, &Path),
    ) -> io::Result<Self> {
        let source = source.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let destination = destination.parent().ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            from: Directory::Open(from.folder(source)?),
            to: Directory::Open(to.folder(destination)?),
            source: source.to_owned(),
            destination: destination.to_owned(),
            permissions: None,
        })
    }

    fn enter(
        &self,
        (from, source): (&CopyRoot, &Path),
        (to, destination): (&CopyRoot, &Path),
        entry: &IdentifiedEntry,
        policy: TreeCopyPolicy,
    ) -> io::Result<Option<Self>> {
        let held = from.folder(source)?;
        if held.identity()? != entry.identity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = destination.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let existing = |original: IdentifiedEntry| {
            if !original.is_folder {
                return Ok(None);
            }
            let child = to.folder(destination)?;
            if child.identity()? != original.identity {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            Ok(Some((child, None)))
        };
        // Do not require a writable parent to merge into an existing directory.
        let selected = if policy == TreeCopyPolicy::KeepExisting
            && let Some(original) = entry_identity(destination).none_if_missing()?
        {
            existing(original)?
        } else {
            match self
                .to
                .held()
                .create_held_copy_child(&self.destination, name)
            {
                Ok(child) => Some((child, Some(entry.metadata.permissions()))),
                Err(error) if keep_existing(&error, policy) => {
                    existing(entry_identity(destination)?)?
                }
                Err(error) => return Err(error),
            }
        };
        Ok(selected.map(|(child, permissions)| Self {
            source: source.to_owned(),
            destination: destination.to_owned(),
            from: Directory::Open(held),
            to: Directory::Open(child),
            permissions,
        }))
    }

    fn verify(&self) -> io::Result<()> {
        self.from.verify(&self.source)?;
        self.to.verify(&self.destination)
    }

    fn suspend(&mut self) -> io::Result<()> {
        self.from.suspend(&self.source)?;
        self.to.suspend(&self.destination)
    }

    fn is_held(&self) -> bool {
        matches!(self.from, Directory::Open(_)) || matches!(self.to, Directory::Open(_))
    }

    fn resume(&mut self, from: &CopyRoot, to: &CopyRoot) -> io::Result<()> {
        self.from.resume(from, &self.source)?;
        self.to.resume(to, &self.destination)
    }

    fn finish(&mut self, from: &CopyRoot, to: &CopyRoot) -> io::Result<()> {
        self.resume(from, to)?;
        from.folder(&self.source)?;
        to.folder(&self.destination)?;
        self.verify()?;
        if let Some(permissions) = &self.permissions {
            let original = entry_identity(&self.source)?;
            if original.identity != self.from.held().identity()?
                || original.metadata.permissions() != *permissions
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.to
                .held()
                .set_permissions(&self.destination, permissions.clone())?;
        }
        self.verify()
    }
}

enum Directory {
    Open(HeldFolder),
    Suspended(DirectoryIdentity),
}

impl Directory {
    fn held(&self) -> &HeldFolder {
        let Self::Open(held) = self else {
            unreachable!("the current directory was resumed")
        };
        held
    }

    fn verify(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::Open(held) => held.require_named_entry(path),
            Self::Suspended(id) if DirectoryIdentity::read(path)? == *id => Ok(()),
            Self::Suspended(_) => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn suspend(&mut self, path: &Path) -> io::Result<()> {
        if let Self::Open(held) = self {
            let id = DirectoryIdentity::read(path)?;
            if id.is_ambiguous() {
                // Without a generation, only this continuous hold proves
                // the directory number was not reused.
                return held.require_named_entry(path);
            }
            held.require_identity(path, id)?;
            *self = Self::Suspended(id);
        }
        Ok(())
    }

    fn resume(&mut self, root: &CopyRoot, path: &Path) -> io::Result<()> {
        if let Self::Suspended(id) = self {
            let held = root.folder(path)?;
            held.require_identity(path, *id)?;
            *self = Self::Open(held);
        }
        Ok(())
    }
}

fn keep_existing(error: &io::Error, policy: TreeCopyPolicy) -> bool {
    policy == TreeCopyPolicy::KeepExisting && error.kind() == io::ErrorKind::AlreadyExists
}

/// Visit the root and every descendant once, without following links. The copier
/// decides how to handle each entry. Keeping a directory omits all its children.
/// Blocks on disk and stops on the first walk or copy error.
pub fn copy_entries(
    source: &Path,
    destination: &Path,
    mut copy: impl FnMut(&Path, &Path, &IdentifiedEntry) -> io::Result<EntryCopy>,
) -> Result<(), TreeCopyError> {
    let landing = destination.parent().unwrap_or(destination);
    walk(source, false, |path, entry| {
        let relative = path
            .strip_prefix(source)
            .expect("descendant of the selected root");
        let target = if relative.as_os_str().is_empty() {
            destination.to_owned()
        } else {
            destination.join(relative)
        };
        let action = copy(path, &target, entry)?;
        if matches!(action, EntryCopy::Kept) {
            tracing::info!(
                path = %target.strip_prefix(landing).unwrap_or(&target).display(),
                "A copy kept an entry the destination already has rather than copying over it"
            );
        }
        Ok(action)
    })
}

/// Visit regular files in a selected tree for a size estimate. Ignore names
/// that vanished after listing. Fail on a changed root, mount or read error.
pub fn visit_file_sizes(
    source: &Path,
    held: &HeldFolder,
    mut count: impl FnMut(EntryIdentity, u64),
) -> Result<(), TreeCopyError> {
    held.require_named_entry(source)
        .map_err(TreeCopyError::Walk)?;
    real_path(source)
        .and_then(|folder| check_no_nested_mounts(&folder))
        .map_err(TreeCopyError::Walk)?;
    walk(source, true, |path, entry| {
        if path == source && held.identity()? != entry.identity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if entry.metadata.is_file() {
            count(entry.identity, entry.metadata.len());
        }
        Ok(EntryCopy::Copied)
    })?;
    held.require_named_entry(source)
        .map_err(TreeCopyError::Walk)
}

fn too_many_handles() -> io::Error {
    io::Error::other("the copy cannot safely release another open directory")
}

struct Names<I: Iterator> {
    stream: Option<std::iter::Peekable<I>>,
    queued: IntoIter<OsString>,
    bytes: usize,
}

impl<I: Iterator<Item = io::Result<OsString>>> Names<I> {
    fn new(stream: I) -> Self {
        Self {
            stream: Some(stream.peekable()),
            queued: IntoIter::default(),
            bytes: 0,
        }
    }

    // A wide ancestor keeps its exact stream and at most one lookahead
    // name. Consume the buffered prefix before continuing that stream.
    fn suspend(&mut self, available: usize) -> io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        if self.bytes != 0 {
            return Ok(());
        }
        let mut names = Vec::new();
        while let Some(next) = stream.peek() {
            if let Ok(name) = next {
                let bytes = size_of::<OsString>() + name.capacity();
                if bytes > available - self.bytes {
                    break;
                }
                self.bytes += bytes;
            }
            names.push(stream.next().expect("the entry just observed")?);
        }
        if stream.peek().is_none() {
            self.stream = None;
        }
        self.queued = names.into_boxed_slice().into_vec().into_iter();
        Ok(())
    }

    fn next(&mut self) -> io::Result<Option<OsString>> {
        if let Some(name) = self.queued.next() {
            if self.queued.len() == 0 {
                self.queued = IntoIter::default();
                self.bytes = 0;
            }
            return Ok(Some(name));
        }
        self.stream.as_mut().and_then(Iterator::next).transpose()
    }
}

fn walk(
    source: &Path,
    tolerate_missing: bool,
    mut visit: impl FnMut(&Path, &IdentifiedEntry) -> io::Result<EntryCopy>,
) -> Result<(), TreeCopyError> {
    let mut folders = Vec::new();
    let mut path = source.to_owned();
    loop {
        let failure = |source| TreeCopyError::Entry {
            path: path.clone(),
            source,
        };
        let entry = if tolerate_missing && path != source {
            entry_identity(&path).none_if_missing().map_err(failure)?
        } else {
            Some(entry_identity(&path).map_err(failure)?)
        };
        if let Some(entry) = entry
            && matches!(visit(&path, &entry).map_err(failure)?, EntryCopy::Copied)
            && entry.is_folder
        {
            let folder = HeldFolder::open_stored(source, &path).map_err(TreeCopyError::Walk)?;
            if folder.identity().map_err(failure)? != entry.identity {
                return Err(failure(io::ErrorKind::InvalidData.into()));
            }
            let names = folder.entry_names().map_err(TreeCopyError::Walk)?;
            folders.push((path, entry.identity, Names::new(names)));
            if let Some(index) = folders.len().checked_sub(OPEN_LEVELS + 1) {
                let used = folders
                    .iter()
                    .map(|(_, _, names)| names.bytes)
                    .sum::<usize>();
                folders[index]
                    .2
                    .suspend(PENDING_NAME_BYTES - used)
                    .map_err(TreeCopyError::Walk)?;
                if folders
                    .iter()
                    .filter(|(_, _, names)| names.stream.is_some())
                    .count()
                    > MAX_OPEN_LEVELS
                {
                    return Err(TreeCopyError::Walk(too_many_handles()));
                }
            }
        }
        loop {
            let Some((parent, identity, names)) = folders.last_mut() else {
                return Ok(());
            };
            if let Some(next) = names.next().map_err(TreeCopyError::Walk)? {
                // Even a buffered name belongs to the directory that yielded it.
                // Refuse a substituted parent before reading the child's metadata.
                let current =
                    HeldFolder::open_stored(source, parent).map_err(TreeCopyError::Walk)?;
                if current.identity().map_err(TreeCopyError::Walk)? != *identity {
                    return Err(TreeCopyError::Walk(io::ErrorKind::InvalidData.into()));
                }
                path = parent.join(next);
                break;
            }
            folders.pop();
        }
    }
}

fn times_of(metadata: &Metadata) -> io::Result<FileTimes> {
    Ok(FileTimes::new()
        .set_accessed(metadata.accessed()?)
        .set_modified(metadata.modified()?))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime};

    use sidekicks_platforms::make_file_link;

    use super::{TreeCopyError, TreeCopyFollower, TreeCopyPolicy, copy_tree};

    #[derive(Default)]
    struct RecordedFiles {
        began: Mutex<Vec<PathBuf>>,
        copied_bytes: Mutex<Vec<u64>>,
    }

    impl TreeCopyFollower for RecordedFiles {
        fn file_began(&self, destination: &Path, _stage: &fs::File) -> io::Result<()> {
            self.began
                .lock()
                .expect("the record is not poisoned")
                .push(destination.to_path_buf());
            Ok(())
        }

        fn file_copied(&self, bytes: u64) {
            self.copied_bytes
                .lock()
                .expect("the record is not poisoned")
                .push(bytes);
        }
    }

    #[test]
    fn a_copy_into_a_new_folder_keeps_every_entry_and_its_times_and_tells_each_file() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let source = scratch.path().join("tree");
        fs::create_dir_all(source.join("nested/empty")).expect("the folders are made");
        fs::write(source.join("nested/file.txt"), b"twelve bytes").expect("the file is written");
        let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(source.join("nested/file.txt"))
            .expect("the file opens")
            .set_modified(an_hour_ago)
            .expect("its time is set");
        make_file_link(Path::new("../gone"), &source.join("nested/link"))
            .expect("the link is made");
        let read_only = source.join("nested/read-only.txt");
        fs::write(&read_only, b"kept").expect("the file is written");
        let mut permissions = fs::metadata(&read_only)
            .expect("the file reads")
            .permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&read_only, permissions).expect("the file is made read-only");
        let destination = scratch.path().join("copy");
        let follower = RecordedFiles::default();

        copy_tree(
            &source,
            &destination,
            TreeCopyPolicy::IntoEmpty,
            Some(&follower),
        )
        .expect("the tree is copied");

        assert_eq!(
            fs::read(destination.join("nested/file.txt")).expect("the file is copied"),
            b"twelve bytes"
        );
        assert_eq!(
            fs::metadata(destination.join("nested/file.txt"))
                .and_then(|metadata| metadata.modified())
                .expect("the copy's time reads"),
            an_hour_ago
        );
        assert!(destination.join("nested/empty").is_dir());
        assert_eq!(
            fs::read(destination.join("nested/read-only.txt")).expect("the file is copied"),
            b"kept"
        );
        assert_eq!(
            fs::read_link(destination.join("nested/link")).expect("the link is made again"),
            Path::new("../gone")
        );
        let mut began = follower
            .began
            .lock()
            .expect("the record is not poisoned")
            .clone();
        began.sort();
        assert_eq!(
            began,
            [
                destination.join("nested/file.txt"),
                destination.join("nested/read-only.txt")
            ]
        );
        let mut copied_bytes = follower
            .copied_bytes
            .lock()
            .expect("the record is not poisoned")
            .clone();
        copied_bytes.sort_unstable();
        assert_eq!(copied_bytes, [4, 12]);

        let refusal = copy_tree(&source, &destination, TreeCopyPolicy::IntoEmpty, None)
            .expect_err("a copy into a folder already there fails");
        assert!(matches!(
            refusal,
            TreeCopyError::Entry { source, .. } if source.kind() == io::ErrorKind::AlreadyExists
        ));
    }
}
