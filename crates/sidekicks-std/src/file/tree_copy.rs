//! The one recursive copy of a tree. The copy walks every entry under its source, nothing ignored
//! and no link followed: each folder is made and takes its source's mode once its entries are in,
//! each file is cloned where the file system makes one (its mode kept either way), and each link is
//! made again pointing where it pointed. A copy into a tree that has entries keeps them; a copy
//! into a folder of its own keeps each file's and link's times.

use std::fs::{self, FileTimes, Metadata, Permissions};
use std::io;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use sidekicks_platforms::{HeldFolder, IdentifiedEntry, entry_identity, recreate_link};

use crate::file::clone_or_copy::{CopyPolicy, CopyRoot};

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

/// What a copy tells its follower as it goes, so a progress figure can read how much of the file
/// under way has reached its destination.
pub trait TreeCopyFollower: Sync {
    /// The copy begins the file at `destination`.
    fn file_began(&self, destination: &Path);

    /// The file last begun is copied whole, `bytes` long as the source read when it began.
    fn file_copied(&self, bytes: u64);
}

/// Why a copy stopped; what it copied before stays where it is.
#[derive(Debug, thiserror::Error)]
pub enum TreeCopyError {
    /// The walk of the source failed.
    #[error("the folder to copy could not be read")]
    Walk(#[source] ignore::Error),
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
    mut reserve: Option<&mut dyn FnMut(&HeldFolder) -> io::Result<()>>,
) -> Result<(), TreeCopyError> {
    let select = |path: &Path| {
        CopyRoot::open(path).map_err(|source| TreeCopyError::Entry {
            path: path.to_owned(),
            source,
        })
    };
    let from = select(source_root)?;
    let to = select(destination_root)?;
    let mut made_folders = Vec::new();
    let mut roots: Option<(HeldFolder, HeldFolder)> = None;
    copy_entries(source, destination, |path, target, entry| {
        if path == source
            && let Some(select) = reserve.take()
        {
            if !entry.is_folder || policy != TreeCopyPolicy::IntoEmpty {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let held = from.folder(source)?;
            if entry_identity(source)?.identity != entry.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let parent = destination.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let name = destination.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            let landing = to.folder(parent)?.create_held_private_child(parent, name)?;
            select(&landing)?;
            made_folders.push((destination.to_owned(), entry.metadata.permissions()));
            roots = Some((held, landing));
            return Ok(EntryCopy::Copied);
        }
        if let Some((from, to)) = &roots {
            from.require_named_entry(source)?;
            to.require_named_entry(destination)?;
        }
        let action = copy_entry(
            (&from, path),
            (&to, target),
            entry,
            policy,
            follower,
            &mut made_folders,
            || {
                if let Some((from, to)) = &roots {
                    from.require_named_entry(source)?;
                    to.require_named_entry(destination)?;
                }
                Ok(())
            },
        )?;
        if path == source && entry.is_folder && matches!(action, EntryCopy::Copied) {
            let held = from.folder(source)?;
            if entry_identity(source)?.identity != entry.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let landing = to.folder(destination)?;
            roots = Some((held, landing));
        }
        Ok(action)
    })?;
    // Apply folder modes deepest first so a read-only parent never blocks a child.
    for (folder, permissions) in made_folders.into_iter().rev() {
        let apply = || {
            if let Some((_, to)) = &roots {
                to.require_named_entry(destination)?;
            }
            fs::set_permissions(&folder, permissions)
        };
        apply().map_err(|source| TreeCopyError::Entry {
            path: folder,
            source,
        })?;
    }
    Ok(())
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
    let mut visit = |path: &Path, to: &Path| {
        let failure = |source| TreeCopyError::Entry {
            path: path.to_owned(),
            source,
        };
        let entry = entry_identity(path).map_err(failure)?;
        let action = copy(path, to, &entry).map_err(failure)?;
        if matches!(action, EntryCopy::Kept) {
            tracing::info!(
                path = %to.strip_prefix(landing).unwrap_or(to).display(),
                "A copy kept an entry the destination already has rather than copying over it"
            );
        }
        Ok::<_, TreeCopyError>((entry.is_folder, action))
    };
    if let (true, EntryCopy::Copied) = visit(source, destination)? {
        // Folders the destination kept as some other entry, whose entries are left out.
        let mut kept_folders: Vec<PathBuf> = Vec::new();
        let walk = WalkBuilder::new(source)
            .standard_filters(false)
            .follow_links(false)
            .build();
        for entry in walk {
            let entry = entry.map_err(TreeCopyError::Walk)?;
            let path = entry.path();
            if entry.depth() == 0 || kept_folders.iter().any(|kept| path.starts_with(kept)) {
                continue;
            }
            let entry_destination = destination.join(
                path.strip_prefix(source)
                    .expect("the walk yields only entries under its root"),
            );
            if let (true, EntryCopy::Kept) = visit(path, &entry_destination)? {
                kept_folders.push(path.to_path_buf());
            }
        }
    }
    Ok(())
}

fn copy_entry(
    (from, source): (&CopyRoot, &Path),
    (to, destination): (&CopyRoot, &Path),
    entry: &IdentifiedEntry,
    policy: TreeCopyPolicy,
    follower: Option<&dyn TreeCopyFollower>,
    made_folders: &mut Vec<(PathBuf, Permissions)>,
    check_roots: impl Fn() -> io::Result<()>,
) -> io::Result<EntryCopy> {
    let metadata = &entry.metadata;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        return match fs::create_dir(destination) {
            Ok(()) => {
                made_folders.push((destination.to_path_buf(), metadata.permissions()));
                Ok(EntryCopy::Copied)
            }
            Err(error)
                if policy == TreeCopyPolicy::KeepExisting
                    && error.kind() == io::ErrorKind::AlreadyExists =>
            {
                if fs::symlink_metadata(destination)?.is_dir() {
                    Ok(EntryCopy::Copied)
                } else {
                    Ok(EntryCopy::Kept)
                }
            }
            Err(error) => Err(error),
        };
    }
    if file_type.is_symlink() {
        return match recreate_link(source, destination) {
            Ok(()) => {
                if policy == TreeCopyPolicy::IntoEmpty {
                    fs::set_times_nofollow(destination, times_of(metadata)?)?;
                }
                Ok(EntryCopy::Copied)
            }
            Err(error) => keep_or_fail(error, policy),
        };
    }
    if !file_type.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the entry is neither a folder, a file nor a link",
        ));
    }
    let times = (policy == TreeCopyPolicy::IntoEmpty)
        .then(|| times_of(metadata))
        .transpose()?;
    check_roots()?;
    let file = from.tree_source(source, entry, times)?;
    let parent = destination.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let selected = to.folder(parent)?;
    if let Some(follower) = follower {
        follower.file_began(destination);
    }
    if let Err(error) = file.clone_or_copy(to, destination, CopyPolicy::Create, || {
        check_roots()?;
        selected.require_named_entry(parent)
    }) {
        return keep_or_fail(error, policy);
    }
    if let Some(follower) = follower {
        follower.file_copied(metadata.len());
    }
    Ok(EntryCopy::Copied)
}

// An entry the destination already has is kept under `KeepExisting`; every other failure stands.
fn keep_or_fail(error: io::Error, policy: TreeCopyPolicy) -> io::Result<EntryCopy> {
    if policy == TreeCopyPolicy::KeepExisting && error.kind() == io::ErrorKind::AlreadyExists {
        Ok(EntryCopy::Kept)
    } else {
        Err(error)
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
        fn file_began(&self, destination: &Path) {
            self.began
                .lock()
                .expect("the record is not poisoned")
                .push(destination.to_path_buf());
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
