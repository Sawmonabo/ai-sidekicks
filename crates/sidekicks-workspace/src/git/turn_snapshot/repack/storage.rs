//! The capture and Git storage selected for one sweep. Keep parent handles through
//! Git calls, and pin each file during the operation that reads or retires it.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_platforms::wsl::GuestFolders;
use sidekicks_platforms::{DirectoryIdentity, FileFacts, HeldFolder, file_facts_of};
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};

use super::{PACK_SEGMENT, PackingError};
use crate::git::cat_file::object_lines;
use crate::git::turn_snapshot::capture_folder::{INDEXES_SEGMENT, OBJECTS_SEGMENT};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::turn_snapshot::service::prune::PruneTarget;

/// Keep the same private storage from recovery through reclaim.
pub(super) struct SweepStorage {
    pub(super) target: Arc<PruneTarget>,
    pub(super) objects: StoredTree,
    pub(super) packs: StoredTree,
    pub(super) indexes: StoredTree,
}

/// One regular, unshared child. Keep its identity live across the final check.
pub(super) struct SelectedFile {
    pub(super) name: PathBuf,
    pub(super) file: File,
    pub(super) facts: FileFacts,
}

impl SweepStorage {
    /// A pack keeps the same store from before it queues through a later background fold.
    /// Guest packs also require the daemon's original private mount.
    pub(super) async fn for_pack(
        folder: &Path,
        lineage: RepoMountId,
        guest: Option<GuestFolders>,
    ) -> Result<Arc<Self>, PackingError> {
        let path = folder.to_owned();
        joined(
            run_blocking(move || {
                let root = if let Some(guest) = &guest {
                    guest.verify()?;
                    guest.mounted_data.as_path()
                } else {
                    path.parent()
                        .and_then(Path::parent)
                        .ok_or(io::ErrorKind::InvalidInput)?
                };
                let capture = RemovalRoot::open(root)?.select(&path)?;
                Ok(Arc::new(Self::select(capture, lineage, guest)?))
            })
            .await,
        )
        .map_err(PackingError::Folder)
    }

    /// Bind all storage before touching it, rejecting links and mount crossings.
    pub(super) fn select(
        capture: StoredTree,
        lineage: RepoMountId,
        guest: Option<GuestFolders>,
    ) -> io::Result<Self> {
        let target = Arc::new(PruneTarget::select(capture, lineage, guest)?);
        let objects = select_child(&target.capture, OBJECTS_SEGMENT)?;
        let packs = select_child(&objects, PACK_SEGMENT)?;
        packs.held()?;
        let indexes = select_child(&target.capture, INDEXES_SEGMENT)?;
        let storage = Self {
            target,
            objects,
            packs,
            indexes,
        };
        storage.verify()?;
        Ok(storage)
    }

    /// Path used by Git while this selection is held.
    pub(super) fn folder(&self) -> &Path {
        self.target.capture.path()
    }

    /// Confirm the selection after waiting for Git or before accepting a pass.
    pub(super) async fn confirm(self: &Arc<Self>) -> Result<(), PackingError> {
        let selected = Arc::clone(self);
        joined(run_blocking(move || selected.verify()).await).map_err(PackingError::Folder)
    }

    /// Verify only this pack's inputs. Packed and borrowed objects need no loose entry.
    /// Keep checks grouped by fan-out to avoid opening a directory for every name.
    pub(super) async fn pack_input(
        self: &Arc<Self>,
        mut objects: Vec<GitObjectId>,
    ) -> Result<Vec<u8>, PackingError> {
        let selected = Arc::clone(self);
        joined(
            run_blocking(move || {
                objects.sort_unstable();
                for group in objects.chunk_by(|a, b| a.as_str()[..2] == b.as_str()[..2]) {
                    let fan_out = &group[0].as_str()[..2];
                    let folder = selected
                        .objects
                        .descendant(&selected.objects.path().join(fan_out))?;
                    if folder.is_present() {
                        let parent = folder.held()?;
                        for id in group {
                            drop(
                                parent.open_isolated_file(
                                    folder.path(),
                                    Path::new(&id.as_str()[2..]),
                                )?,
                            );
                        }
                        folder.verify()?;
                    }
                }
                selected.verify()?;
                Ok(object_lines(&objects))
            })
            .await,
        )
        .map_err(PackingError::Folder)
    }

    /// Git can prune any loose child, including names added since the pack was chosen.
    pub(super) async fn before_prune(self: &Arc<Self>) -> Result<(), PackingError> {
        let selected = Arc::clone(self);
        joined(
            run_blocking(move || {
                if !selected.loose_objects(None)?.shared.is_empty() {
                    return Err(shared_object());
                }
                Ok(())
            })
            .await,
        )
        .map_err(PackingError::Folder)
    }

    /// Fail if the original guest mount, owner, lineage or private storage changed.
    pub(super) fn verify(&self) -> io::Result<()> {
        self.target.verify()?;
        self.packs.verify()?;
        self.indexes.verify()
    }
}

/// A fan-out uses the first byte of a Git object id. Refuse case aliases.
pub(super) fn fan_out_name(name: &OsStr) -> io::Result<Option<&str>> {
    let candidate = name
        .to_str()
        .filter(|name| name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if candidate.is_some_and(|name| name.bytes().any(|byte| byte.is_ascii_uppercase())) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(candidate)
}

impl SelectedFile {
    /// Only a missing child answers none. A redirected or shared file fails selection.
    pub(super) fn open(parent: &StoredTree, name: &Path) -> io::Result<Option<Self>> {
        Ok(parent
            .held()?
            .open_isolated_file(parent.path(), name)?
            .map(|(file, facts)| Self {
                name: name.to_owned(),
                file,
                facts,
            }))
    }

    /// Reopen a listed file and require its original identity, link count, times and size.
    pub(super) fn require(
        parent: &StoredTree,
        name: &Path,
        expected: FileFacts,
    ) -> io::Result<Self> {
        Self::open(parent, name)?
            .filter(|selected| selected.facts == expected)
            .ok_or_else(changed)
    }

    /// Reject a displaced or modified file.
    pub(super) fn verify(&self, parent: &StoredTree) -> io::Result<()> {
        Self::require(parent, &self.name, self.facts).map(drop)
    }

    /// Set aside or restore this file without replacing an occupied name. A rename
    /// can change the metadata time. Keep the new facts for the next check.
    pub(super) fn rename(
        &mut self,
        parent: &StoredTree,
        target: &Path,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        parent.held()?.rename_regular_file_while(
            parent.path(),
            &self.name,
            &self.file,
            target,
            || {
                check()?;
                require_exact_name(parent.held()?, parent.path(), self.name.as_os_str())?;
                self.verify_facts()
            },
        )?;
        target.clone_into(&mut self.name);
        self.facts = file_facts_of(&self.file)?;
        self.verify(parent)
    }

    /// Remove this file under its original parent, refusing a changed selection.
    pub(super) fn remove(
        &self,
        parent: &StoredTree,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let removed = parent.held()?.remove_regular_file_while(
            parent.path(),
            &self.name,
            &self.file,
            || {
                check()?;
                require_exact_name(parent.held()?, parent.path(), self.name.as_os_str())?;
                self.verify_facts()?;
                Ok(true)
            },
        )?;
        if !removed {
            return Err(changed());
        }
        Ok(())
    }

    fn verify_facts(&self) -> io::Result<()> {
        if file_facts_of(&self.file)? != self.facts {
            return Err(changed());
        }
        Ok(())
    }
}

pub(super) fn shared_object() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "a loose capture object has another name",
    )
}

fn changed() -> io::Error {
    io::Error::other("the selected capture file changed")
}

/// Select a known directory or its absence. Reject alias spellings.
pub(super) fn select_child(parent: &StoredTree, name: &str) -> io::Result<StoredTree> {
    let selected = parent.descendant(&parent.path().join(name))?;
    if selected.is_present() {
        require_exact_name(parent.held()?, parent.path(), OsStr::new(name))?;
    }
    Ok(selected)
}

/// Reject aliases by requiring the actual directory entry under the same parent.
pub(super) fn require_exact_name(
    parent: &HeldFolder,
    path: &Path,
    expected: &OsStr,
) -> io::Result<()> {
    for name in listed_entries(parent, path)? {
        if name? == expected {
            return parent.require_named_entry(path);
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

/// Enumerate the original directory. Fail if its name or identity changed.
pub(super) fn listed_entries(
    parent: &HeldFolder,
    path: &Path,
) -> io::Result<impl Iterator<Item = io::Result<OsString>>> {
    let identity = DirectoryIdentity::read(path)?;
    parent.require_identity(path, identity)?;
    let listing = HeldFolder::open_stored(path, path)?;
    listing.require_identity(path, identity)?;
    listing.entry_names()
}
