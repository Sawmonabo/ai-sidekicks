//! The daemon's one watch over the registries' folders: the agent files' origin folders and every
//! other registry's own, such as skills'. A registry registers its roots and receives only the
//! changes under them, with the feed's rescan and failure notices. A file watch takes its roots
//! once, so the owner starts a new one over every registered root each time a registration joins.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_workspace::file_watch::{
    FileWatch, FileWatchError, FileWatchNotice, WalkFilter, WatchedRoot,
};
use tokio::sync::mpsc;

// How many notices wait for one registry before the owner waits for it to read.
const REGISTRY_NOTICE_CAPACITY: usize = 64;

/// A folder a registry asks the watch to cover.
#[derive(Clone, Debug)]
pub(crate) struct RegistryRoot {
    /// The folder.
    pub(crate) path: PathBuf,
    /// Whether a missing folder is created, as in the home folder; inside a repository nothing is
    /// created, and the missing folder's nearest parent is watched for it to appear.
    pub(crate) is_created_when_missing: bool,
}

/// What the watch tells one registry.
#[derive(Debug)]
pub(crate) enum RegistryNotice {
    /// Entries under the registry's roots that may have changed; one may name an entry since
    /// removed.
    Changed(Vec<PathBuf>),
    /// Changes may have been missed (folders the system could not watch, or the watch started
    /// again over a new root set), so the registry reads its roots again.
    Incomplete,
    /// The watch failed and tells nothing more until a registration starts it again.
    Failed(Arc<FileWatchError>),
}

/// Why a registration was refused; nothing is registered then.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RegistryWatchError {
    /// A root could not be created, or its folder or nearest parent could not be read.
    #[error("the folder `{}` could not be made ready to watch", .root.display())]
    Root {
        /// The root as the registry named it.
        root: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// The watch over every registered root could not start.
    #[error(transparent)]
    Watch(#[from] FileWatchError),
}

/// Owns the one watch over every registered root and hands each registry the changes under its
/// own roots.
#[derive(Default)]
pub(crate) struct RegistryFileWatch {
    registrations: Vec<Registration>,
    watch: Option<FileWatch>,
}

// One registry's roots as the watch covers them, and where its notices go.
struct Registration {
    // The folder each root is watched through, with the filter that keeps the root.
    watched: Vec<(PathBuf, WalkFilter)>,
    // Each root's real path, under which the watch names its changes.
    real_roots: Vec<PathBuf>,
    notices: mpsc::Sender<RegistryNotice>,
}

impl RegistryFileWatch {
    /// Registers `roots`, creating each missing one that asks for it, and starts the watch again
    /// over every registered root; the registries already there are told `Incomplete`, since a
    /// change between the two watches is not seen. Fails with [`RegistryWatchError`] when a root
    /// cannot be made ready or the watch cannot start, registering nothing.
    pub(crate) async fn register(
        &mut self,
        roots: Vec<RegistryRoot>,
    ) -> Result<mpsc::Receiver<RegistryNotice>, RegistryWatchError> {
        let mut watched = Vec::with_capacity(roots.len());
        let mut real_roots = Vec::with_capacity(roots.len());
        for root in roots {
            let (watched_root, real_root) = prepare_root(root).await?;
            watched.push(watched_root);
            real_roots.push(real_root);
        }
        let (notices, receiver) = mpsc::channel(REGISTRY_NOTICE_CAPACITY);
        let registration = Registration {
            watched,
            real_roots,
            notices,
        };
        let watched_roots = self
            .registrations
            .iter()
            .chain([&registration])
            .flat_map(|registration| registration.watched.iter())
            .map(|(path, filter)| WatchedRoot {
                path: path.clone(),
                filter: filter.clone(),
            })
            .collect();
        let (watch, _feed) = <FileWatch>::start(watched_roots).await?;
        self.watch = Some(watch);
        self.send_to_each(|| RegistryNotice::Incomplete).await;
        self.registrations.push(registration);
        Ok(receiver)
    }

    /// Waits for the watch's next notice and hands it to each registry it concerns: a change only
    /// to the registries whose roots hold it. Answers `false` once no watch runs.
    pub(crate) async fn route_next_notice(&mut self) -> bool {
        let Some(watch) = self.watch.as_mut() else {
            return false;
        };
        let Some(notice) = watch.next_notice().await else {
            self.watch = None;
            return false;
        };
        match notice {
            FileWatchNotice::Changed(paths) => self.send_changes(&paths).await,
            FileWatchNotice::Incomplete => self.send_to_each(|| RegistryNotice::Incomplete).await,
            FileWatchNotice::Failed(failure) => {
                let failure = Arc::new(failure);
                self.send_to_each(|| RegistryNotice::Failed(Arc::clone(&failure)))
                    .await;
            }
        }
        true
    }

    async fn send_changes(&mut self, paths: &[PathBuf]) {
        let mut is_open = Vec::with_capacity(self.registrations.len());
        for registration in &self.registrations {
            let own_paths: Vec<PathBuf> = paths
                .iter()
                .filter(|path| {
                    registration
                        .real_roots
                        .iter()
                        .any(|root| path.starts_with(root))
                })
                .cloned()
                .collect();
            let is_delivered = own_paths.is_empty()
                || registration
                    .notices
                    .send(RegistryNotice::Changed(own_paths))
                    .await
                    .is_ok();
            is_open.push(is_delivered);
        }
        self.keep_open(is_open);
    }

    async fn send_to_each(&mut self, notice: impl Fn() -> RegistryNotice) {
        let mut is_open = Vec::with_capacity(self.registrations.len());
        for registration in &self.registrations {
            is_open.push(registration.notices.send(notice()).await.is_ok());
        }
        self.keep_open(is_open);
    }

    // Drops each registration whose registry stopped reading; its roots leave at the next start.
    fn keep_open(&mut self, is_open: Vec<bool>) {
        let mut is_open = is_open.into_iter();
        self.registrations
            .retain(|_| is_open.next().unwrap_or(false));
    }
}

// The folder a root is watched through with its filter, and the root's real path: the root itself
// when it is there or is created, else its nearest parent there, filtered to the path down to it.
async fn prepare_root(
    root: RegistryRoot,
) -> Result<((PathBuf, WalkFilter), PathBuf), RegistryWatchError> {
    let root_failure = |failure| RegistryWatchError::Root {
        root: root.path.clone(),
        failure,
    };
    let is_present = tokio::fs::try_exists(&root.path)
        .await
        .map_err(root_failure)?;
    // A settings file may itself be atomically replaced. Watch its parent so the new
    // directory entry continues to be observed.
    if root.is_created_when_missing
        || (is_present
            && tokio::fs::metadata(&root.path)
                .await
                .map_err(root_failure)?
                .is_dir())
    {
        if !is_present {
            tokio::fs::create_dir_all(&root.path)
                .await
                .map_err(root_failure)?;
        }
        let real_root = resolve_real_path(&root.path).await.map_err(root_failure)?;
        let keeps_all = WalkFilter::new(|path| !path.ends_with(".git"));
        return Ok(((root.path, keeps_all), real_root));
    }
    let parent = present_parent(&root.path).await.map_err(root_failure)?;
    let missing_part = root
        .path
        .strip_prefix(&parent)
        .expect("a parent from the root's own ancestors prefixes it")
        .to_path_buf();
    let real_root = resolve_real_path(&parent)
        .await
        .map_err(root_failure)?
        .join(&missing_part);
    // Keeps the folders down to the root and everything under it, refusing every other subtree.
    let keeps_path_to_root = WalkFilter::new(move |relative_path| {
        missing_part.starts_with(relative_path) || relative_path.starts_with(&missing_part)
    });
    Ok(((parent, keeps_path_to_root), real_root))
}

// The nearest of `path`'s ancestors that is there.
async fn present_parent(path: &Path) -> io::Result<PathBuf> {
    for ancestor in path.ancestors().skip(1) {
        if tokio::fs::try_exists(ancestor).await? {
            return Ok(ancestor.to_path_buf());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no folder above the root is there",
    ))
}
