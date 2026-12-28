//! A service watches the personal setup on its own disk. One login may change its config
//! folder between launches, and several sign-ins can use a retained conversation home.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{LoginEnvironment, PathRules};
use sidekicks_provider::account::credential_home::prepare_setup_home;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_workspace::file_watch::{
    FileWatch, FileWatchError, FileWatchNotice, WalkFilter, WatchedRoot,
};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::{
    ClaudeOwnSetupError, INSTRUCTIONS_FILE, LINKED_FOLDERS, SKILLS_FOLDER, failure_at,
    hand_over_claude_own_setup, read_copy, read_skill_entries,
};
use crate::DESCRIPTOR;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::spawn::environment::claude_config_folder;

/// The shared writer and update subscriptions on one disk.
pub(super) struct SetupCopies {
    /// This installation's private root.
    pub(super) data: PathBuf,
    mounted_data: Option<PathBuf>,
    /// Serializes each write, including plugin and trust changes.
    pub(super) handed_over: Arc<tokio::sync::Mutex<HandedOverFolders>>,
}

/// Live users by managed folder and real settings watches by personal source.
#[derive(Default)]
pub(super) struct HandedOverFolders {
    homes: BTreeMap<PathBuf, HandedOverHome>,
    watches: BTreeMap<PathBuf, SetupWatch>,
}

struct HandedOverHome {
    source: PathBuf,
    users: HashSet<ProviderAccountId>,
}

struct SetupWatch {
    paths: SourcePaths,
    task: AbortOnDropHandle<()>,
}

impl HandedOverFolders {
    /// Homes still using this sign-in after the person changed the account on a session.
    pub(super) fn retained_homes(&self, account: &ProviderAccountId) -> Vec<PathBuf> {
        self.homes
            .iter()
            .filter(|(_, home)| home.users.contains(account))
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn retire_unused(&mut self) {
        self.homes.retain(|_, home| !home.users.is_empty());
        self.watches
            .retain(|root, _| self.homes.values().any(|home| &home.source == root));
    }
}

impl SetupCopies {
    /// A native or guest process's shared hand-over owner.
    pub(super) fn new(data: PathBuf, mounted_data: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            data,
            mounted_data,
            handed_over: Arc::default(),
        })
    }

    /// Leave other active sign-ins on this conversation's home subscribed.
    pub(super) async fn forget(&self, user: &ProviderAccountId) {
        let mut folders = self.handed_over.lock().await;
        for home in folders.homes.values_mut() {
            home.users.remove(user);
        }
        folders.retire_unused();
    }

    /// Register each sign-in only after a successful copy. False means the home is absent.
    pub(super) async fn hand_over(
        self: &Arc<Self>,
        mut folders: tokio::sync::OwnedMutexGuard<HandedOverFolders>,
        login: LoginEnvironment,
        folder: &Path,
        user: Option<ProviderAccountId>,
    ) -> Result<bool, ClaudeOwnSetupError> {
        // Keep the lock until the blocking writer finishes even if its caller stops waiting.
        let copies = Arc::clone(self);
        let place = folder.to_path_buf();
        let cancelled = CancellationToken::new();
        let _cancel = cancelled.clone().drop_guard();
        tokio::spawn(async move {
            if cancelled.is_cancelled() {
                return Ok(false);
            }
            let source = claude_config_folder(&login.snapshot(), PathRules::NATIVE)
                .ok_or_else(|| failure_at(&place)(io::ErrorKind::NotFound.into()))?;
            let watch = user.is_some() || folders.homes.contains_key(&place);
            let copied = match copies.settings_copy(&source, watch, &mut folders).await {
                Ok(settings) => {
                    let previous = folders
                        .homes
                        .get(&place)
                        .map_or(&source, |home| &home.source);
                    copies.copy(&source, &place, previous, settings).await
                }
                Err(error) => Err(error),
            };
            if matches!(copied, Ok(true)) {
                let home = folders
                    .homes
                    .entry(place.clone())
                    .or_insert_with(|| HandedOverHome {
                        source: source.clone(),
                        users: HashSet::new(),
                    });
                home.source = source;
                if let Some(user) = user
                    && !cancelled.is_cancelled()
                {
                    home.users.insert(user);
                }
            } else if matches!(copied, Ok(false)) {
                folders.homes.remove(&place);
            }
            folders.retire_unused();
            copied
        })
        .await
        .map_err(|failure| failure_at(folder)(io::Error::other(failure)))?
    }

    // Read one version for all accounts. Recheck the source after the watch is armed and
    // the bytes read, so a link replaced while starting the watch cannot strand the copy.
    async fn settings_copy(
        self: &Arc<Self>,
        source: &Path,
        watch: bool,
        folders: &mut HandedOverFolders,
    ) -> Result<Option<Arc<[u8]>>, ClaudeOwnSetupError> {
        const SOURCE_READ_TRIES: usize = 3;
        for _try in 0..SOURCE_READ_TRIES {
            let paths = self.check_source(source).await?;
            if watch {
                self.keep_watch(source, &paths, folders).await;
            }
            let logical = source.join(CLAUDE_USER_SETTINGS_FILE);
            let settings =
                read_within_ceiling(&paths.settings, move |path| read_copy(&logical, path)).await;
            let after = read_within_ceiling(source, SourcePaths::read)
                .await
                .map_err(failure_at(source))?;
            if after == paths {
                return settings
                    .map(|bytes| bytes.map(Arc::from))
                    .map_err(failure_at(&paths.settings));
            }
        }
        Err(failure_at(source)(io::Error::other(
            "Claude Code's setup changed during the read",
        )))
    }

    async fn copy(
        &self,
        source: &Path,
        folder: &Path,
        previous: &Path,
        settings: Option<Arc<[u8]>>,
    ) -> Result<bool, ClaudeOwnSetupError> {
        let source = source.to_owned();
        let place = folder.to_owned();
        let previous = previous.to_owned();
        let data = self.data.clone();
        let mounted = self.mounted_data.clone();
        run_on_blocking_thread(move || {
            if !prepare_setup_home(&data, mounted.as_deref(), &DESCRIPTOR, &place)? {
                return Ok(Ok(false));
            }
            Ok(hand_over_claude_own_setup(
                &source,
                &place,
                &previous,
                settings.as_deref(),
            ))
        })
        .await
        .map_err(io::Error::from)
        .map_err(failure_at(folder))?
    }

    // Both the native service and a distribution must reject private storage as a source.
    async fn check_source(&self, folder: &Path) -> Result<SourcePaths, ClaudeOwnSetupError> {
        self.check_path(folder).await?;
        for name in LINKED_FOLDERS
            .into_iter()
            .chain([INSTRUCTIONS_FILE, SKILLS_FOLDER])
        {
            self.check_path(&folder.join(name)).await?;
        }
        let paths = read_within_ceiling(folder, SourcePaths::read)
            .await
            .map_err(failure_at(folder))?;
        self.check_path(&paths.source).await?;
        self.check_path(&paths.settings).await?;
        self.check_path(&paths.skills).await?;
        for link in &paths.links {
            if let Some(parent) = link.parent() {
                self.check_path(parent).await?;
            }
        }
        let skills = folder.join(SKILLS_FOLDER);
        let entries = read_within_ceiling(&skills, |skills| {
            let mut links = Vec::new();
            for (_, path) in read_skill_entries(skills)? {
                if path.symlink_metadata()?.is_symlink() {
                    links.push(path);
                }
            }
            Ok(links)
        })
        .await
        .map_err(failure_at(folder))?;
        for path in entries {
            self.check_path(&path).await?;
        }
        Ok(paths)
    }

    async fn check_path(&self, path: &Path) -> Result<(), ClaudeOwnSetupError> {
        if !path.is_absolute()
            || UpdateSource::is_managed_native_profile(&self.data, path)
                .await
                .map_err(failure_at(path))?
        {
            return Err(failure_at(path)(io::ErrorKind::PermissionDenied.into()));
        }
        Ok(())
    }

    // Arm the watch before reading. Keep the previous watch if a replacement fails.
    async fn keep_watch(
        self: &Arc<Self>,
        source: &Path,
        paths: &SourcePaths,
        folders: &mut HandedOverFolders,
    ) {
        if folders
            .watches
            .get(source)
            .is_some_and(|watch| watch.paths == *paths && !watch.task.is_finished())
        {
            return;
        }
        match FileWatch::start(paths.watched_roots()).await {
            Ok((watch, _feed)) => {
                let task = tokio::spawn(refresh_on_changes(
                    Arc::downgrade(self),
                    source.to_owned(),
                    watch,
                ));
                folders.watches.insert(
                    source.to_owned(),
                    SetupWatch {
                        paths: paths.clone(),
                        task: AbortOnDropHandle::new(task),
                    },
                );
            }
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "Claude Code setup changes will be checked at the next launch"
            ),
        }
    }

    async fn refresh(self: &Arc<Self>, root: &Path, lost: bool) {
        let mut folders = self.handed_over.lock().await;
        let targets: Vec<PathBuf> = folders
            .homes
            .iter()
            .filter(|(_, home)| home.source == root)
            .map(|(path, _)| path.clone())
            .collect();
        if targets.is_empty() {
            return;
        }
        if lost {
            folders.watches.remove(root);
        }
        let settings = match self.settings_copy(root, true, &mut folders).await {
            Ok(settings) => settings,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "Claude Code's settings source could not be verified"
                );
                return;
            }
        };
        for folder in targets {
            match self.copy(root, &folder, root, settings.clone()).await {
                Ok(true) => {}
                Ok(false) => {
                    folders.homes.remove(&folder);
                }
                Err(error) => tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "Claude Code's settings copy could not be refreshed after a change"
                ),
            }
        }
        folders.retire_unused();
    }
}

// Keep both the link and its target covered. On deletion a dangling link still identifies
// the file whose next save matters. Start above a missing folder until it appears.
#[derive(Clone, PartialEq, Eq)]
struct SourcePaths {
    source: PathBuf,
    settings: PathBuf,
    skills: PathBuf,
    links: BTreeSet<PathBuf>,
    roots: BTreeSet<PathBuf>,
}

impl SourcePaths {
    fn read(folder: &Path) -> io::Result<Self> {
        let mut links = BTreeSet::new();
        let mut resolve = |path: PathBuf| {
            UpdateSource::require_native_path(&path)?;
            follow_links(path, &mut links)
        };
        let source = resolve(folder.to_owned())?;
        let settings = resolve(source.join(CLAUDE_USER_SETTINGS_FILE))?;
        let skills = resolve(source.join(SKILLS_FOLDER))?;
        let mut roots = BTreeSet::new();
        let external_skills = (!skills.starts_with(&source)).then_some(skills.as_path());
        let parents = links
            .iter()
            .chain([&settings])
            .filter_map(|path| path.parent());
        for path in std::iter::once(source.as_path())
            .chain(external_skills)
            .chain(parents)
        {
            for parent in path.ancestors() {
                match fs::metadata(parent) {
                    Ok(metadata) if metadata.is_dir() => {
                        roots.insert(parent.to_owned());
                        break;
                    }
                    Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(Self {
            source,
            settings,
            skills,
            links,
            roots,
        })
    }

    fn watched_roots(&self) -> Vec<WatchedRoot> {
        let mut roots: Vec<_> = self.roots.iter().cloned().collect();
        roots.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        let paths = Arc::new(self.clone());
        roots
            .into_iter()
            .map(|path| {
                let root = path.clone();
                let paths = Arc::clone(&paths);
                WatchedRoot {
                    path,
                    filter: WalkFilter::new(move |relative| paths.includes(&root.join(relative))),
                }
            })
            .collect()
    }

    fn includes(&self, path: &Path) -> bool {
        if self.source.starts_with(path)
            || self.settings.starts_with(path)
            || self.skills.starts_with(path)
            || path.parent() == Some(self.skills.as_path())
            || self.links.iter().any(|link| link.starts_with(path))
        {
            return true;
        }
        let Ok(relative) = path.strip_prefix(&self.source) else {
            return false;
        };
        let mut components = relative.components().map(Component::as_os_str);
        let Some(name) = components.next() else {
            return false;
        };
        components.next().is_none()
            && [INSTRUCTIONS_FILE, CLAUDE_USER_SETTINGS_FILE, SKILLS_FOLDER]
                .iter()
                .chain(&LINKED_FOLDERS)
                .any(|entry| name == *entry)
    }
}

/// Resolve each final link separately, including a relative link to an absent target.
/// Fails on a cycle or an unreadable component.
pub(crate) fn follow_links(
    mut path: PathBuf,
    links: &mut BTreeSet<PathBuf>,
) -> io::Result<PathBuf> {
    loop {
        let Some(name) = path.file_name() else {
            return real_location(&path);
        };
        let parent = real_location(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let entry = parent.join(name);
        match fs::symlink_metadata(&entry) {
            Ok(metadata) if metadata.is_symlink() => {
                path = parent.join(fs::read_link(&entry)?);
                if !links.insert(entry) {
                    return Err(io::Error::other("Claude Code's setup links form a loop"));
                }
            }
            Ok(_) => return Ok(entry),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(entry),
            Err(error) => return Err(error),
        }
    }
}

fn refresh_on_changes(
    copies: Weak<SetupCopies>,
    source: PathBuf,
    mut watch: FileWatch,
) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        while let Some(notice) = watch.next_notice().await {
            match notice {
                // The shared watcher schedules a retry for an incomplete feed. Refresh
                // immediately as well so a missed deletion cannot leave a stale setup.
                FileWatchNotice::Changed(_)
                | FileWatchNotice::Incomplete
                | FileWatchNotice::Failed(FileWatchError::RootRemoved { .. }) => {
                    let lost = matches!(notice, FileWatchNotice::Failed(_));
                    let Some(copies) = copies.upgrade() else {
                        return;
                    };
                    // Replacing a redirected watch must not cancel its own in-flight copy.
                    let root = source.clone();
                    let refresh = tokio::spawn(async move {
                        copies.refresh(&root, lost).await;
                    });
                    if let Err(error) = refresh.await {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "Claude Code's settings refresh ended early"
                        );
                        return;
                    }
                }
                FileWatchNotice::Failed(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "Claude Code's settings watch failed, the next start retries it"
                    );
                    return;
                }
            }
        }
    })
}
