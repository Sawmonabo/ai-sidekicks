//! Keep the data folder and the selected tree open through waits for
//! capture folders, guest cleanup and the last local removal.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use sidekicks_platforms::{DirectoryIdentity, HeldFolder};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::scheduler::budget::run_blocking;

use super::WORKFLOW_RUNS_FOLDER_NAME;

// An empty-folder removal may briefly move the runs folder out of the way.
// Serialize that step with sibling publication on the machine doing the work.
static RUNS: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Selection {
    Existing,
    New,
    Ensure,
}

/// The data folder this operation may remove trees from.
#[derive(Clone)]
pub struct RemovalRoot {
    path: PathBuf,
    held: Arc<HeldFolder>,
}

/// Admit a capture write before touching the volume. The returned guard holds
/// the pending bytes until the write finishes, even on another worker.
pub type CaptureSpace = Arc<dyn Fn(u64) -> io::Result<Box<dyn Send>> + Send + Sync>;

/// A private file whose buffered writes must first fit the shared volume.
pub struct CaptureWriter<'a> {
    file: &'a File,
    owner: &'a StoredTree,
}

impl CaptureWriter<'_> {
    /// Size and identity of the open temporary, for bounded metadata checks.
    pub fn metadata(&self) -> io::Result<std::fs::Metadata> {
        self.owner.verify()?;
        self.file.metadata()
    }
}

impl Write for CaptureWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let _pending = self.owner.reserve_capture(bytes.len() as u64)?;
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// A session or run tree, including the case where it was never made.
#[derive(Clone)]
pub struct StoredTree {
    root: RemovalRoot,
    parents: Vec<(PathBuf, Arc<HeldFolder>)>,
    path: PathBuf,
    selected: Option<Arc<HeldFolder>>,
    capture: Option<CaptureSpace>,
}

/// The directories selected before a run was deleted, with no paths to replay.
/// An absent run never authorizes removing a later occupant or its parent.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunFolderIdentity {
    data: DirectoryIdentity,
    parents: Vec<DirectoryIdentity>,
    run: Option<DirectoryIdentity>,
}

fn require_descendant(parent: &Path, path: &Path) -> io::Result<()> {
    let relative = path.strip_prefix(parent).map_err(io::Error::other)?;
    if relative.file_name().is_none()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

impl RemovalRoot {
    /// Open the data folder itself. A missing or redirected root is an error.
    pub fn open(data: &Path) -> io::Result<Self> {
        Ok(Self {
            path: data.to_owned(),
            held: Arc::new(HeldFolder::open_stored(data, data)?),
        })
    }

    /// Resolve the original selection while it is still held. Process-wide
    /// callbacks must not keep the directory handle open after shutdown.
    pub fn downgrade(&self) -> impl Fn() -> Option<Self> + Send + Sync + use<> {
        let held = Arc::downgrade(&self.held);
        let path = self.path.clone();
        move || {
            held.upgrade().map(|held| Self {
                path: path.clone(),
                held,
            })
        }
    }

    /// The base for the session or workflow owner's names.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reject a missing data folder or replacement of the original root.
    pub fn verify(&self) -> io::Result<()> {
        self.held.require_named_entry(&self.path)
    }

    /// Borrow the original directory for a direct child operation.
    /// Fail if the data folder disappeared or was replaced.
    pub fn held(&self) -> io::Result<&HeldFolder> {
        self.verify()?;
        Ok(&self.held)
    }

    /// Select an existing tree or its absence. Reject changed ancestors,
    /// links and mounts below the data folder.
    pub fn select(&self, path: &Path) -> io::Result<StoredTree> {
        self.bind(path, Selection::Existing)
    }

    /// Hold a service folder, making any missing components private.
    /// Fail if the original data folder or any selected ancestor changed.
    pub fn ensure_private_folder(&self, path: &Path) -> io::Result<StoredTree> {
        self.bind(path, Selection::Ensure)
    }

    /// Create a new run folder and retain its creating handle for failed
    /// starts. Reject occupied names, unsafe ancestors and creation failures.
    pub async fn create_run(&self, path: PathBuf) -> io::Result<StoredTree> {
        self.publish_run(path, Selection::New, ()).await
    }

    /// Open a run's storage, creating it for first use. Reject unsafe ancestors
    /// and propagate creation or verification failures. The caller's admission
    /// stays with the worker even if the waiting future is dropped.
    pub async fn ensure_run(
        &self,
        path: PathBuf,
        admission: impl Send + 'static,
    ) -> io::Result<StoredTree> {
        self.publish_run(path, Selection::Ensure, admission).await
    }

    async fn publish_run(
        &self,
        path: PathBuf,
        selection: Selection,
        admission: impl Send + 'static,
    ) -> io::Result<StoredTree> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let held = RUNS.acquire(parent.to_owned()).await;
        let root = self.clone();
        run_on_blocking_thread(move || {
            let _held = (held, admission);
            root.bind(&path, selection)
        })
        .await
        .map_err(io::Error::from)
    }

    fn bind(&self, path: &Path, selection: Selection) -> io::Result<StoredTree> {
        require_descendant(&self.path, path)?;
        self.verify()?;
        let tree = StoredTree {
            root: self.clone(),
            parents: Vec::new(),
            path: path.to_owned(),
            selected: None,
            capture: None,
        };
        tree.finish_binding(selection)
    }
}

impl StoredTree {
    /// Bind this source and every selected descendant to the same capture ledger.
    #[must_use]
    pub fn with_capture_space(mut self, space: CaptureSpace) -> Self {
        self.capture = Some(space);
        self
    }

    /// Reserve one write on a capture worker. Other operations already own
    /// their destination reservation or do not participate in a source capture.
    pub fn reserve_capture(&self, bytes: u64) -> io::Result<Box<dyn Send>> {
        match &self.capture {
            Some(reserve) => reserve(bytes),
            None => Ok(Box::new(())),
        }
    }

    /// Wrap a temporary before writing a record of initially unknown length.
    pub fn capture_writer<'a>(&'a self, file: &'a File) -> CaptureWriter<'a> {
        CaptureWriter { file, owner: self }
    }

    // Resume at the last held ancestor. A replacement must not silently adopt
    // another parent when it creates its new directory.
    fn finish_binding(mut self, selection: Selection) -> io::Result<Self> {
        let mut parent = self
            .parents
            .last()
            .map_or_else(|| self.root.path.clone(), |(path, _)| path.clone());
        let path = self.path.as_path();
        let relative = path.strip_prefix(&parent).map_err(io::Error::other)?;
        for part in relative {
            let child = parent.join(part);
            let held = if let Some(existing) =
                HeldFolder::open_stored(&self.root.path, &child).none_if_missing()?
            {
                if selection == Selection::New && child == path {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                existing
            } else if selection != Selection::Existing {
                let previous = self
                    .parents
                    .last()
                    .map_or(&self.root.held, |(_, held)| held);
                match previous.create_held_private_child(&parent, part) {
                    Err(error) if child != path && error.kind() == io::ErrorKind::AlreadyExists => {
                        HeldFolder::open_stored(&self.root.path, &child)?
                    }
                    result => result?,
                }
            } else {
                break;
            };
            if child == path {
                self.selected = Some(Arc::new(held));
                break;
            }
            self.parents.push((child.clone(), Arc::new(held)));
            parent = child;
        }
        self.verify()?;
        Ok(self)
    }

    /// Replace only this selected tree with a private, empty folder. Refuse
    /// a displaced selection or a competing creation, even for an absent tree.
    pub fn recreate(mut self) -> io::Result<Self> {
        self.remove_selected()?;
        self.verify()?;
        self.finish_binding(Selection::New)
    }

    /// The selected tree's name, whether or not it was present.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether an existing folder was selected.
    pub fn is_present(&self) -> bool {
        self.selected.is_some()
    }

    /// Create one private child of this selected directory. Do not recreate
    /// an ancestor if its entry disappeared since selection.
    pub fn create_private_child(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
        let path = self.path.join(name);
        let created = self.held()?.create_held_private_child(&self.path, name)?;
        let selected = self.descendant(&path)?;
        created.require_named_entry(&path)?;
        self.held()?.flush(&self.path)?;
        Ok(selected)
    }

    /// Bind an existing descendant under this same owner. Fail for absent or
    /// changed owners, paths outside their tree and unsafe storage.
    pub fn descendant(&self, path: &Path) -> io::Result<Self> {
        require_descendant(&self.path, path)?;
        self.verify()?;
        let mut child = self.clone();
        let selected = child.selected.take().ok_or(io::ErrorKind::NotFound)?;
        let parent = std::mem::replace(&mut child.path, path.to_owned());
        child.parents.push((parent, selected));
        child.finish_binding(Selection::Existing)
    }

    /// Flush the selection and then each directory naming it, through the data root.
    /// Fail if a flush fails or the held lineage no longer names these entries.
    pub fn flush_ancestry(&self) -> io::Result<()> {
        self.verify()?;
        if let Some(folder) = &self.selected {
            folder.flush(&self.path)?;
        }
        for (path, parent) in self.parents.iter().rev() {
            parent.flush(path)?;
        }
        self.root.held.flush(self.root.path())?;
        self.verify()
    }

    /// Return the selected directory for a relative operation. Fail on absence
    /// or if this selection or its original ancestry changed.
    pub fn held(&self) -> io::Result<&HeldFolder> {
        self.verify()?;
        self.selected
            .as_deref()
            .ok_or(io::ErrorKind::NotFound.into())
    }

    /// Confirm the same data root, ancestors, mount and selected entry or absence.
    pub fn verify(&self) -> io::Result<()> {
        self.root.verify()?;
        for (path, parent) in &self.parents {
            parent.require_named_entry(path)?;
        }
        let current = HeldFolder::open_stored(&self.root.path, &self.path).none_if_missing()?;
        match (&self.selected, current) {
            (Some(held), Some(current)) => {
                current.require_named_entry(&self.path)?;
                held.require_named_entry(&self.path)?;
            }
            (None, None) => {}
            _ => return Err(io::Error::other("the selected storage folder changed")),
        }
        self.root.verify()
    }

    /// Record this run's original ancestry for a later removal. A bare file
    /// number cannot distinguish an original directory from a reused number.
    pub fn run_identity(&self) -> io::Result<RunFolderIdentity> {
        fn identify(path: &Path, held: &HeldFolder) -> io::Result<DirectoryIdentity> {
            let identity = DirectoryIdentity::read(path)?;
            if identity.is_ambiguous() {
                return Err(io::Error::other("the run folder generation is unavailable"));
            }
            held.require_identity(path, identity)?;
            Ok(identity)
        }
        self.verify()?;
        let original = RunFolderIdentity {
            data: identify(self.root.path(), &self.root.held)?,
            parents: self
                .parents
                .iter()
                .map(|(path, held)| identify(path, held))
                .collect::<io::Result<_>>()?,
            run: self
                .selected
                .as_ref()
                .map(|held| identify(&self.path, held))
                .transpose()?,
        };
        self.verify()?;
        Ok(original)
    }

    /// Require the original tree or a missing suffix of its recorded ancestry.
    /// Fail on a different data root, a substituted parent or a replacement tree.
    pub fn require_recorded_tree(&self, original: &RunFolderIdentity) -> io::Result<()> {
        let current = self.checked_run(original)?;
        if original.run.is_none()
            || original.parents.len() + 1 != self.depth()?
            || !original.parents.starts_with(&current.parents)
        {
            return Err(io::Error::other("the recorded storage folder changed"));
        }
        Ok(())
    }

    /// Check the original run after interruption. Return whether its original
    /// parent can still be removed if empty. A sibling can create a new parent
    /// after this run and the old parent have already been removed.
    pub fn require_run(&self, original: &RunFolderIdentity) -> io::Result<bool> {
        let current = self.checked_run(original)?;
        Ok(original.run.is_some()
            && original.parents.len() + 1 == self.depth()?
            && current.parents == original.parents)
    }

    fn depth(&self) -> io::Result<usize> {
        Ok(self
            .path
            .strip_prefix(self.root.path())
            .map_err(io::Error::other)?
            .components()
            .count())
    }

    /// Return false for a missing or replaced tree. Fail when the data root
    /// changed or a stable comparison is unavailable. This grants no removal.
    pub fn matches_recorded_tree(&self, original: &RunFolderIdentity) -> io::Result<bool> {
        if original.run.is_none() || original.parents.len() + 1 != self.depth()? {
            return Err(io::Error::other("the recorded storage folder changed"));
        }
        let (current, same) = self.compare_run(original)?;
        Ok(current.run.is_some() && same)
    }

    fn compare_run(&self, original: &RunFolderIdentity) -> io::Result<(RunFolderIdentity, bool)> {
        let current = self.run_identity()?;
        if current.data != original.data {
            return Err(io::Error::other("the recorded storage folder changed"));
        }
        let same = current.run == original.run
            && current.parents == original.parents
            && original.parents.len() + 1 == self.depth()?;
        Ok((current, same))
    }

    fn checked_run(&self, original: &RunFolderIdentity) -> io::Result<RunFolderIdentity> {
        let (current, same) = self.compare_run(original)?;
        if current.run.is_some() && !same {
            return Err(io::Error::other("the recorded storage folder changed"));
        }
        Ok(current)
    }

    /// Remove only the selected tree. Refuse a changed entry or failed removal.
    pub fn remove(mut self) -> io::Result<()> {
        self.remove_selected()?;
        self.verify()
    }

    /// Remove only this selection and flush the parent entries before retiring its record.
    /// Fail if the entry changed or removal or a directory flush failed.
    pub fn remove_durable(mut self) -> io::Result<()> {
        self.remove_selected()?;
        self.flush_ancestry()
    }

    /// Remove a run's tree and the original runs folder if empty. Report
    /// the folder that could not be removed and the cause.
    pub async fn remove_run(self) -> Result<(), (PathBuf, io::Error)> {
        self.remove_run_selected(None).await
    }

    /// Remove only a previously recorded run. Retry its empty parent even
    /// if a previous removal stopped just after deleting the run itself.
    pub async fn remove_recorded_run(
        self,
        original: RunFolderIdentity,
    ) -> Result<(), (PathBuf, io::Error)> {
        self.remove_run_selected(Some(original)).await
    }

    async fn remove_run_selected(
        mut self,
        original: Option<RunFolderIdentity>,
    ) -> Result<(), (PathBuf, io::Error)> {
        let path = self.path.clone();
        let (remaining, remove_parent) = run_on_blocking_thread(move || {
            let remove_parent = if let Some(original) = original {
                self.require_run(&original)?
            } else {
                self.selected.is_some()
            };
            self.remove_selected()?;
            Ok((self, remove_parent))
        })
        .await
        .map_err(|error| (path.clone(), io::Error::from(error)))?;
        if !remove_parent {
            return Ok(());
        }
        let held = RUNS
            .acquire(
                path.parent()
                    .expect("a selected run has a parent")
                    .to_owned(),
            )
            .await;
        run_blocking(move || {
            let _held = held;
            remaining.remove_parent()
        })
        .await
        .map_err(|error| (path, io::Error::other(error)))?
    }

    fn remove_parent(mut self) -> Result<(), (PathBuf, io::Error)> {
        let Some((path, parent)) = self.parents.pop() else {
            return Err((self.path, io::ErrorKind::InvalidInput.into()));
        };
        self.verify().map_err(|error| (path.clone(), error))?;
        self.remove_empty(&path, &parent)
            .map_err(|error| (path, error))
    }

    /// Retire only an empty, unchanged workflow folder. Use the same gate as
    /// publication of its runs, including when there was no runs folder yet.
    /// Fail if the selection changed or the directory could not be inspected.
    pub async fn remove_empty_workflow(self) -> io::Result<()> {
        let held = RUNS
            .acquire(self.path.join(WORKFLOW_RUNS_FOLDER_NAME))
            .await;
        run_on_blocking_thread(move || {
            let _held = held;
            self.verify()?;
            if let Some(folder) = &self.selected {
                self.remove_empty(&self.path, folder)?;
            }
            Ok(())
        })
        .await
        .map_err(io::Error::from)
    }

    fn remove_empty(&self, path: &Path, folder: &HeldFolder) -> io::Result<()> {
        let Some(current) = HeldFolder::open_stored(self.root.path(), path).none_if_missing()?
        else {
            return Ok(());
        };
        let has_children = current.entry_names()?.next().transpose()?.is_some();
        folder.require_named_entry(path)?;
        if has_children {
            return Ok(());
        }
        match folder.remove_empty(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                folder.require_named_entry(path)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match HeldFolder::open_stored(self.root.path(), path).none_if_missing()? {
                    None => Ok(()),
                    Some(_) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn remove_selected(&mut self) -> io::Result<()> {
        self.verify()?;
        if let Some(held) = self.selected.take() {
            held.remove_tree(&self.path, None)?;
        }
        Ok(())
    }
}
