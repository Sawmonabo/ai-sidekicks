//! The daemon's one watch over the registries' folders: the agent files' origin folders and every
//! other registry's own, such as skills'. A registry registers its roots and receives only the
//! changes under them, with the feed's rescan and failure notices. A file watch takes its roots
//! once, so the owner starts a new one over every registered root each time a registration joins.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::is_native_command_path;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_workspace::file_watch::{
    FileWatch, FileWatchError, FileWatchNotice, WalkFilter, WatchedRoot,
};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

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
    native_only: bool,
    registrations: Vec<Registration>,
    watch: Option<FileWatch>,
}

// One registry's roots as the watch covers them, and where its notices go.
struct Registration {
    watched: Vec<WatchedPath>,
    notices: mpsc::Sender<RegistryNotice>,
}

struct WatchedPath {
    // A file or missing folder is watched through the nearest existing folder.
    folder: PathBuf,
    target: PathBuf,
    requested: RegistryRoot,
}

impl WatchedPath {
    // A directory replacement can change a file without naming it. Report each target
    // in the registry's spelling, even if its parent is a symlink.
    fn collect_change(&self, path: &Path, paths: &mut BTreeSet<PathBuf>) {
        if self.target.starts_with(path) {
            paths.insert(self.requested.path.clone());
            if self.target != self.requested.path && self.folder == self.target {
                paths.insert(self.target.clone());
            }
        } else if let Ok(suffix) = path.strip_prefix(&self.target) {
            paths.insert(self.requested.path.join(suffix));
            if self.target != self.requested.path {
                // The skill inventory keys children by the resolved path.
                paths.insert(path.to_owned());
            }
        }
    }
}

// The feed applies only the first matching folder's filter. Share that filter across all
// requested paths below the folder so one settings file cannot mask another.
fn watched_roots<'a>(registrations: impl Iterator<Item = &'a Registration>) -> Vec<WatchedRoot> {
    let mut watched: Vec<_> = registrations
        .flat_map(|registration| &registration.watched)
        .collect();
    watched.sort_unstable_by(|a, b| a.folder.cmp(&b.folder));
    let mut roots = BTreeMap::<&Path, Vec<PathBuf>>::new();
    for entry in watched {
        let root = entry
            .folder
            .ancestors()
            .find(|ancestor| roots.contains_key(*ancestor))
            .unwrap_or(&entry.folder);
        let relative = entry
            .target
            .strip_prefix(root)
            .expect("the watch covers this path");
        roots.entry(root).or_default().push(relative.to_owned());
    }
    roots
        .into_iter()
        .map(|(path, targets)| WatchedRoot {
            path: path.to_owned(),
            filter: WalkFilter::new(move |relative| {
                targets.iter().any(|target| {
                    target.starts_with(relative)
                        || relative
                            .strip_prefix(target)
                            .is_ok_and(|below| !below.iter().any(|part| part == ".git"))
                })
            }),
        })
        .collect()
}

impl RegistryFileWatch {
    /// Route a registry's own roots until the returned task is dropped. A
    /// failed optional root does not disarm the remaining readable ones.
    pub(crate) async fn route_roots(
        mut roots: Vec<RegistryRoot>,
        native_only: bool,
    ) -> Result<(AbortOnDropHandle<()>, mpsc::Receiver<RegistryNotice>), RegistryWatchError> {
        let mut watch = RegistryFileWatch {
            native_only,
            ..Self::default()
        };
        let changes = loop {
            match watch.register(roots.clone()).await {
                Ok(changes) => break changes,
                Err(RegistryWatchError::Root { root, failure }) if roots.len() > 1 => {
                    tracing::error!(
                        error = &failure as &dyn std::error::Error,
                        path = %root.display(),
                        "Cannot watch this registry root"
                    );
                    roots.retain(|entry| entry.path != root);
                }
                Err(error) => return Err(error),
            }
        };
        let routing = AbortOnDropHandle::new(tokio::spawn(async move {
            while watch.route_next_notice().await {}
        }));
        Ok((routing, changes))
    }

    /// Registers `roots`, creating each missing one that asks for it, and starts the watch again
    /// over every registered root; the registries already there are told `Incomplete`, since a
    /// change between the two watches is not seen. Fails with [`RegistryWatchError`] when a root
    /// cannot be made ready or the watch cannot start, registering nothing.
    pub(crate) async fn register(
        &mut self,
        roots: Vec<RegistryRoot>,
    ) -> Result<mpsc::Receiver<RegistryNotice>, RegistryWatchError> {
        let watched = prepare_roots(roots, self.native_only).await?;
        let (notices, receiver) = mpsc::channel(REGISTRY_NOTICE_CAPACITY);
        let registration = Registration { watched, notices };
        let roots = watched_roots(self.registrations.iter().chain([&registration]));
        let (watch, _feed) = <FileWatch>::start(roots).await?;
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
                if matches!(failure, FileWatchError::RootRemoved { .. }) {
                    match self.rearm().await {
                        Ok(()) => {
                            self.send_to_each(|| RegistryNotice::Incomplete).await;
                            return true;
                        }
                        Err(error) => tracing::error!(%error, "Cannot restart the registry watch"),
                    }
                }
                let failure = Arc::new(failure);
                self.send_to_each(|| RegistryNotice::Failed(Arc::clone(&failure)))
                    .await;
            }
        }
        true
    }

    // Removal ends the feed for every root. Resolve the affected folders again, including
    // settings files whose parent may now need watching through its own parent.
    async fn rearm(&mut self) -> Result<(), RegistryWatchError> {
        for registration in &mut self.registrations {
            let requested = registration
                .watched
                .iter()
                .map(|entry| entry.requested.clone())
                .collect();
            registration.watched = prepare_roots(requested, self.native_only).await?;
        }
        let (watch, _feed) = <FileWatch>::start(watched_roots(self.registrations.iter())).await?;
        self.watch = Some(watch);
        Ok(())
    }

    async fn send_changes(&mut self, paths: &[PathBuf]) {
        let mut is_open = Vec::with_capacity(self.registrations.len());
        for registration in &self.registrations {
            let mut own_paths = BTreeSet::new();
            for path in paths {
                for entry in &registration.watched {
                    entry.collect_change(path, &mut own_paths);
                }
            }
            let is_delivered = own_paths.is_empty()
                || registration
                    .notices
                    .send(RegistryNotice::Changed(own_paths.into_iter().collect()))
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

// Existing provider paths belong to the disk serving this watch. A native
// login may name a distribution directly or through a link. Skip it before
// probing the path, including after replacement of an already watched root.
async fn prepare_roots(
    roots: Vec<RegistryRoot>,
    native_only: bool,
) -> Result<Vec<WatchedPath>, RegistryWatchError> {
    let mut watched = Vec::with_capacity(roots.len());
    for root in roots {
        if native_only
            && !read_within_ceiling(&root.path, |path| Ok(is_native_command_path(path)))
                .await
                .map_err(|failure| RegistryWatchError::Root {
                    root: root.path.clone(),
                    failure,
                })?
        {
            continue;
        }
        watched.push(prepare_root(root).await?);
    }
    Ok(watched)
}

async fn prepare_root(root: RegistryRoot) -> Result<WatchedPath, RegistryWatchError> {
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
        return Ok(WatchedPath {
            folder: real_root.clone(),
            target: real_root,
            requested: root,
        });
    }
    let parent = present_parent(&root.path).await.map_err(root_failure)?;
    let missing_part = root
        .path
        .strip_prefix(&parent)
        .expect("a parent from the root's own ancestors prefixes it");
    let folder = resolve_real_path(&parent).await.map_err(root_failure)?;
    Ok(WatchedPath {
        target: folder.join(missing_part),
        folder,
        requested: root,
    })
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
