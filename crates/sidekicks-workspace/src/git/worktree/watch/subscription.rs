//! A session follows its current project watch or its managed mount's shared write watch.
//! Subscribing and following the same session take turns through lookup and attachment.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use notify::Watcher;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::{WorkingTreeChange, WorkingTreeChangeMode};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{
    FolderKey, WatchSubscription, WatchTarget, WatcherShared, WatcherState, WorkingFolderError,
    WorkingFolderWatcher, WorkingTreeChangeListener, wait_for_start,
};
use crate::folder::canonical_path::folder_key;
use crate::working_folder::{WorkingFolderRepository, read_working_folder};

/// A listener outlives its folder and waits without a source while its session has no folder.
pub(super) struct Subscription {
    session_id: SessionId,
    source: Option<Source>,
    on_change: WorkingTreeChangeListener,
}

#[derive(Clone, PartialEq, Eq)]
struct ManagedFolder {
    owner: SessionId,
    place: Option<Place>,
    repository: Arc<WorkingFolderRepository>,
}

enum Target {
    Managed(ManagedFolder),
    Project {
        key: PathBuf,
        target: WatchTarget,
        repository: Arc<WorkingFolderRepository>,
    },
}

enum Source {
    Managed(ManagedFolder),
    Project(FolderKey, Arc<WorkingFolderRepository>),
}

enum Attachment {
    Subscribe,
    Follow,
}

impl WatchSubscription {
    /// The active project watch after attachment, before the first change arrives.
    pub fn mode(&self) -> Option<WorkingTreeChangeMode> {
        let shared = self.shared.upgrade()?;
        let state = shared.lock_state();
        state.subscriptions.get(&self.subscription_id)?.mode(&state)
    }
}

impl Subscription {
    fn mode(&self, state: &WatcherState) -> Option<WorkingTreeChangeMode> {
        match &self.source {
            Some(Source::Project(folder, _)) => state.entry(folder).and_then(|entry| entry.mode),
            Some(Source::Managed(_)) | None => None,
        }
    }

    fn follows(&self, target: Option<&Target>, state: &WatcherState) -> bool {
        match (&self.source, target) {
            (Some(Source::Managed(current)), Some(Target::Managed(next))) => current == next,
            (
                Some(Source::Project(current, previous)),
                Some(Target::Project {
                    key, repository, ..
                }),
            ) => &current.key == key && previous == repository && state.entry(current).is_some(),
            (None, None) => true,
            _ => false,
        }
    }
}

impl<W: Watcher + Send + 'static> WorkingFolderWatcher<W> {
    /// Sessions with open readers, including archived sessions and readers awaiting a folder.
    /// A change on one mount can skip readers already attached elsewhere.
    pub fn subscribed_sessions(&self, mount: Option<RepoMountId>) -> BTreeSet<SessionId> {
        self.shared
            .lock_state()
            .subscriptions
            .values()
            .filter(|sub| match (&sub.source, mount) {
                (Some(Source::Project(folder, _)), Some(id)) => folder.repo_mount_id == id,
                (Some(Source::Managed(_)), Some(_)) => false,
                (None, _) | (_, None) => true,
            })
            .map(|sub| sub.session_id)
            .collect()
    }

    /// Follow a session's folder until the returned subscription drops.
    /// Fails for an unknown session, a stopped watch or an unreadable project folder.
    pub async fn subscribe(
        &self,
        session_id: &SessionId,
        on_change: WorkingTreeChangeListener,
    ) -> Result<WatchSubscription, WorkingFolderError> {
        let _turn = self.shared.attachments.acquire(*session_id).await;
        let subscription_id = {
            let mut state = self.shared.lock_state();
            if state.is_stopped {
                return Err(WorkingFolderError::Stopped);
            }
            let id = state.take_id();
            state.subscriptions.insert(
                id,
                Subscription {
                    session_id: *session_id,
                    source: None,
                    on_change,
                },
            );
            id
        };
        let subscription = WatchSubscription {
            shared: Arc::downgrade(&self.shared),
            subscription_id,
        };
        let target = self.read_target(session_id, None).await?;
        self.attach(subscription_id, target.as_ref(), Attachment::Subscribe)
            .await?;
        Ok(subscription)
    }

    /// Move subscriptions to the session's new folder, parking them when there is none.
    /// Fails as [`subscribe`](Self::subscribe) does.
    pub async fn follow(&self, session_id: &SessionId) -> Result<(), WorkingFolderError> {
        let _turn = self.shared.attachments.acquire(*session_id).await;
        let listeners: Vec<u64> = self
            .shared
            .lock_state()
            .subscriptions
            .iter()
            .filter(|(_, sub)| sub.session_id == *session_id)
            .map(|(id, _)| *id)
            .collect();
        if listeners.is_empty() {
            // Resolving a project key can start its distribution.
            return Ok(());
        }
        let target = match self.read_target(session_id, Some(&listeners)).await {
            Ok(target) => target,
            Err(error) => {
                // An unreadable replacement must not keep the old folder or guest alive.
                // Keep the listeners parked and invalidate their previous answers.
                for id in listeners {
                    self.attach(id, None, Attachment::Follow).await?;
                }
                return Err(error);
            }
        };
        let mut outcome = Ok(());
        for id in listeners {
            let moving = {
                let state = self.shared.lock_state();
                state
                    .subscriptions
                    .get(&id)
                    .is_some_and(|sub| !sub.follows(target.as_ref(), &state))
            };
            if !moving {
                continue;
            }
            // A failure for one listener must not strand later listeners on the previous folder.
            outcome = outcome.and(self.attach(id, target.as_ref(), Attachment::Follow).await);
        }
        outcome
    }

    /// Mark the session's folder stale for all its readers after an allowed approval.
    /// Fails as [`subscribe`](Self::subscribe) does.
    pub async fn raise_staleness(&self, session_id: &SessionId) -> Result<(), WorkingFolderError> {
        match self.read_target(session_id, None).await? {
            Some(Target::Managed(folder)) => {
                self.managed_change(folder.owner, folder.place.as_ref());
            }
            Some(Target::Project { key, target, .. }) => {
                if let Some(entry) = self
                    .shared
                    .lock_state()
                    .folders
                    .get(&key)
                    .and_then(|root| root.mounts.get(&target.repo_mount_id))
                {
                    entry.signals.raise.notify_one();
                }
            }
            None => {}
        }
        Ok(())
    }

    /// Invalidate every holder after a disk change or a version committed on this managed mount.
    pub fn managed_change(&self, owner: SessionId, place: Option<&Place>) {
        let listeners = self.shared.lock_state().listeners(|source| {
            matches!(source, Source::Managed(current)
                if owner == current.owner && place == current.place.as_ref())
        });
        listeners.send(WorkingTreeChangeMode::Watch);
    }

    async fn read_target(
        &self,
        session_id: &SessionId,
        following: Option<&[u64]>,
    ) -> Result<Option<Target>, WorkingFolderError> {
        let session = *session_id;
        let working = self
            .shared
            .deps
            .reads
            .read(ReadLength::Short, move |connection| {
                read_working_folder(connection, &session).map_err(WorkingFolderError::Read)
            })
            .await?;
        let Some((folder, repository)) = working.working_folder.zip(working.repository) else {
            return Ok(None);
        };
        let place = working.place;
        if let Some(owner) = repository.managed_session_id {
            // Do not open a distribution to find a key. The managed watch already owns its disk.
            return Ok(Some(Target::Managed(ManagedFolder {
                owner,
                place,
                repository: Arc::new(repository),
            })));
        }
        // The last listener can disappear during the database read. Only a remaining
        // subscription needs a project key when moving the session's watches.
        if let Some(listeners) = following {
            let state = self.shared.lock_state();
            if !listeners
                .iter()
                .any(|id| state.subscriptions.contains_key(id))
            {
                return Ok(None);
            }
        }
        let folder = repository.watch_folder(folder);
        let key = folder_key(&self.shared.deps.git, place.as_ref(), &folder)
            .await
            .map_err(WorkingFolderError::Folder)?;
        Ok(Some(Target::Project {
            key,
            target: WatchTarget {
                folder,
                repo_mount_id: repository.repo_mount_id,
                vcs_type: repository.vcs_type,
                place,
            },
            repository: Arc::new(repository),
        }))
    }

    async fn attach(
        &self,
        id: u64,
        target: Option<&Target>,
        attachment: Attachment,
    ) -> Result<(), WorkingFolderError> {
        let (source, started) = match target {
            None => (None, None),
            Some(Target::Managed(folder)) => (Some(Source::Managed(folder.clone())), None),
            Some(Target::Project {
                key,
                target,
                repository,
            }) => {
                let (folder, started) = self.acquire(key.clone(), target)?;
                (
                    Some(Source::Project(folder.clone(), Arc::clone(repository))),
                    Some((folder, started)),
                )
            }
        };
        // An initial project subscription must not mark an unchanged Review stale. A saved
        // file, however, can finish reading before the managed watch attaches.
        let refresh =
            matches!(attachment, Attachment::Follow) || matches!(source, Some(Source::Managed(_)));
        let previous = {
            let mut state = self.shared.lock_state();
            let Some(sub) = state.subscriptions.get_mut(&id) else {
                let stopped = state.is_stopped;
                drop(state);
                self.shared.release_source(source);
                return if stopped {
                    Err(WorkingFolderError::Stopped)
                } else {
                    Ok(())
                };
            };
            std::mem::replace(&mut sub.source, source)
        };
        self.shared.release_source(previous);
        let mut outcome = Ok(());
        if let Some((folder, started)) = started
            && let Err(error) = wait_for_start(started).await
        {
            let failed = self
                .shared
                .lock_state()
                .subscriptions
                .get_mut(&id)
                .filter(
                    |sub| matches!(&sub.source, Some(Source::Project(key, _)) if key == &folder),
                )
                .and_then(|sub| sub.source.take());
            if failed.is_some() {
                self.shared.release_source(failed);
                outcome = Err(error);
            }
        }
        if refresh {
            self.shared.refresh_listener(id);
        }
        outcome
    }
}

impl WatcherShared {
    /// Drop the listener and any project hold outside the lock.
    pub(super) fn detach(&self, id: u64) {
        let removed = self.lock_state().subscriptions.remove(&id);
        if let Some(subscription) = removed {
            self.release_source(subscription.source);
        }
    }

    fn release_source(&self, source: Option<Source>) {
        if let Some(Source::Project(folder, _)) = source {
            self.release(&folder);
        }
    }

    // Moving or losing a folder invalidates just the listener following it. Never echo the
    // change to a different session that already has the same destination folder.
    fn refresh_listener(&self, id: u64) {
        let (listener, mode) = {
            let state = self.lock_state();
            let Some(sub) = state.subscriptions.get(&id) else {
                return;
            };
            (
                Listeners(vec![(sub.session_id, Arc::clone(&sub.on_change))]),
                sub.mode(&state),
            )
        };
        listener.send(mode.unwrap_or(WorkingTreeChangeMode::Watch));
    }
}

/// A snapshot taken under the watch lock and delivered after the lock is released.
pub(super) struct Listeners(Vec<(SessionId, WorkingTreeChangeListener)>);

impl WatcherState {
    /// Match the specific folder incarnation that produced this change.
    pub(super) fn project_listeners(&self, folder: &FolderKey) -> Listeners {
        self.listeners(|source| matches!(source, Source::Project(current, _) if current == folder))
    }

    fn listeners(&self, matches: impl Fn(&Source) -> bool) -> Listeners {
        Listeners(
            self.subscriptions
                .values()
                .filter(|sub| sub.source.as_ref().is_some_and(&matches))
                .map(|sub| (sub.session_id, Arc::clone(&sub.on_change)))
                .collect(),
        )
    }
}

impl Listeners {
    /// Deliver one timestamp for this batch in each subscriber's own session.
    pub(super) fn send(self, mode: WorkingTreeChangeMode) {
        if self.0.is_empty() {
            return;
        }
        let changed_at = WireInstant::now();
        for (session_id, on_change) in self.0 {
            on_change(WorkingTreeChange {
                session_id,
                changed_at: Some(changed_at.clone()),
                mode,
            });
        }
    }
}
