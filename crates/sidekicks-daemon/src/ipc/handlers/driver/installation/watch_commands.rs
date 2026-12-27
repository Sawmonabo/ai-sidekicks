//! Background observations live only while the daemon and the place are up.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::installation::{CheckedBuild, CommandTarget, CommandWatch, read_build};
use sidekicks_provider::wsl::{CommandCheck, CommandReading, inspect, watch_command};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::check::{Inspection, LoginChanges};
use super::jobs::UpdateTarget;
use super::{Installations, Key};

/// Reuse a watcher only while its original server still owns that place.
pub(super) struct CommandWatcher {
    sender: watch::Sender<Resolution>,
    disconnected: Option<CancellationToken>,
}

#[derive(Clone, PartialEq, Eq)]
struct Resolution {
    path: Option<String>,
    target: Option<CommandTarget>,
    watch_paths: Vec<PathBuf>,
}

impl Installations {
    /// Updates a running watch or starts one for a newly checked place.
    pub(super) fn arm_watch(
        self: &Arc<Self>,
        key: &Key,
        path: Option<String>,
        checked: Option<&CheckedBuild>,
        login: LoginChanges,
    ) {
        let mut next = Resolution {
            path,
            target: checked.map(|build| build.target.clone()),
            watch_paths: checked
                .map(|build| build.watch_paths.clone())
                .unwrap_or_default(),
        };
        let mut watchers = lock(&self.watchers);
        if let Some(watcher) = watchers.get(key)
            && !watcher.sender.is_closed()
            && !watcher
                .disconnected
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            let sender = &watcher.sender;
            let previous = sender.borrow();
            if next.target.is_none() && previous.path == next.path {
                // A broken interpreter or missing vendor binary may be repaired in
                // place. Retain the old watch locations, never its authorization.
                next.watch_paths.clone_from(&previous.watch_paths);
            }
            if *previous == next {
                return;
            }
            drop(previous);
            sender.send_replace(next);
            return;
        }
        let (sender, receiver) = watch::channel(next);
        let disconnected = self.server_disconnect(key);
        if key.1.is_some() && disconnected.is_none() {
            return;
        }
        watchers.insert(
            key.clone(),
            CommandWatcher {
                sender,
                disconnected: disconnected.clone(),
            },
        );
        let service = Arc::clone(self);
        let key = key.clone();
        tokio::spawn(async move {
            let follow = service
                .stop
                .run_until_cancelled(service.follow(key, receiver, login));
            if let Some(ended) = disconnected {
                ended.run_until_cancelled(follow).await;
            } else {
                follow.await;
            }
        });
    }

    async fn follow(
        self: &Arc<Self>,
        key: Key,
        mut input: watch::Receiver<Resolution>,
        mut login: LoginChanges,
    ) {
        let mut retried = false;
        loop {
            let current = input.borrow_and_update().clone();
            let result = match self.arm_command(&key, &current, &mut login).await {
                Ok(changed) => {
                    // Bridge the previous lookup and registration, including the gap
                    // while a version read or a competing edit held the check lock.
                    self.reconcile(&key, &current, &input, &login).await;
                    tokio::select! {
                        edit = input.changed() => {
                            if edit.is_err() {
                                return;
                            }
                            Ok(())
                        }
                        capture = login.changed(), if key.1.is_none() => {
                            if capture.is_err() {
                                return;
                            }
                            Ok(())
                        }
                        event = changed => event,
                    }
                }
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                if error.kind() == io::ErrorKind::NotConnected {
                    return;
                }
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    provider = %key.0, "the provider command watch failed"
                );
                if input.has_changed().unwrap_or(false) {
                    retried = false;
                    continue;
                }
                if retried {
                    return;
                }
                retried = true;
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            retried = false;
        }
    }

    async fn reconcile(
        self: &Arc<Self>,
        key: &Key,
        current: &Resolution,
        input: &watch::Receiver<Resolution>,
        login: &LoginChanges,
    ) {
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let _guard = self.check_lock(key).lock_owned().await;
            if input.has_changed().unwrap_or(true) {
                // A new registration will compare the winning edit.
                return;
            }
            match self
                .recheck_target(
                    key,
                    current.path.clone(),
                    current.target.as_ref(),
                    attempt > 0,
                    login,
                )
                .await
            {
                Ok(_) => return,
                Err(error) => tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    provider = %key.0, "a provider command change could not be checked"
                ),
            }
        }
    }

    async fn arm_command(
        &self,
        key: &Key,
        current: &Resolution,
        login: &mut LoginChanges,
    ) -> io::Result<BoxFuture<'static, io::Result<()>>> {
        if let Some(Place::Wsl(place)) = &key.1 {
            return watch_command(
                &self.spawner,
                place,
                key.0.clone(),
                current.path.clone(),
                current.watch_paths.clone(),
            )
            .await;
        }
        let descriptor = self
            .providers
            .descriptor(&key.0)
            .map_err(io::Error::other)?;
        let mut environment = login.borrow_and_update().to_vec();
        // An explicit launcher may take its interpreter from the service PATH.
        self.search.include_service_path(&mut environment);
        let mut watcher = CommandWatch::start(
            descriptor,
            &self.home,
            &environment,
            current.path.clone(),
            current.watch_paths.clone(),
        )
        .await?;
        Ok(Box::pin(async move { watcher.changed().await }))
    }

    /// Confirms the exact command under the place's check lock before dispatch or
    /// publication. Use a live guest only, and run a version check only for a new file.
    pub(super) async fn confirm_update_target(
        self: &Arc<Self>,
        key: &Key,
        expected: &UpdateTarget,
    ) -> Result<bool, HandlerError> {
        let Some(stored) = self.stored(key).await? else {
            return Ok(false);
        };
        if stored.target != expected.command {
            return Ok(false);
        }
        if let Some((version, source)) = &expected.offline
            && let Some(Place::Wsl(place)) = &key.1
            && !sidekicks_platforms::wsl::is_live(&self.spawner, place)
        {
            // A later page check may have advanced the date without changing
            // the verified command, version or channel.
            let ProviderInstallation::Installed { parsed_version, .. } = &stored.installation
            else {
                return Ok(false);
            };
            return Ok(stored.marker_source.as_ref() == Some(source) && parsed_version == version);
        }
        if expected.command.is_none() {
            // A failed check may itself be the update outcome. Never retry it here.
            return Ok(true);
        }
        let login = self.environment.subscribe();
        let path = self.search.override_for(&key.0, key.1.as_ref()).await?;
        Ok(self
            .recheck_target(key, path, stored.target.as_ref(), false, &login)
            .await?
            && !(key.1.is_none() && login.has_changed().unwrap_or(true)))
    }

    // Only an unchanged lookup can still authorize an update for this target.
    async fn recheck_target(
        self: &Arc<Self>,
        key: &Key,
        path: Option<String>,
        target: Option<&CommandTarget>,
        retry: bool,
        login: &LoginChanges,
    ) -> Result<bool, HandlerError> {
        let internal = |error: io::Error| HandlerError::Internal(Box::new(error));
        let descriptor = self.providers.descriptor(&key.0)?;
        let checked = if let Some(Place::Wsl(place)) = &key.1 {
            match inspect(
                &self.spawner,
                place,
                descriptor,
                path.as_deref(),
                target.map_or(CommandCheck::RunningServer, CommandCheck::Watch),
                None,
            )
            .await
            {
                Ok(CommandReading::Unchanged) => return Ok(true),
                Ok(reading) => reading.into_build(),
                Err(error) if error.kind() == io::ErrorKind::NotConnected => return Ok(false),
                Err(error) => return Err(internal(error)),
            }
        } else {
            let resolved = async {
                let Some(build) = self.resolve_native(key, descriptor, path).await? else {
                    return Ok(None);
                };
                let identity = CommandTarget::read(&self.spawner, &build, descriptor).await?;
                Ok(Some((build, identity)))
            }
            .await;
            match resolved {
                Ok(Some((_, identity))) if target == Some(&identity) => return Ok(true),
                Ok(Some((build, _))) => read_build(
                    &self.spawner,
                    build,
                    descriptor,
                    &self.home,
                    &self.data,
                    None,
                )
                .await
                .map(Some),
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            }
        };
        // Both a missing and an unreadable command lack an identity. Leave an
        // unchanged absence alone, but publish a transition between the two.
        if target.is_none()
            && !matches!(checked, Ok(Some(_)))
            && let Some(previous) = self.stored(key).await?
        {
            let damaged = matches!(
                previous.installation,
                ProviderInstallation::Indeterminate {}
            );
            if damaged == checked.is_err() {
                return Ok(false);
            }
        }
        let checked = match checked {
            Err(error) if !retry => return Err(internal(error)),
            reading => reading,
        };
        let inspection = Inspection {
            result: checked,
            login: login.clone(),
        };
        self.commit_check(key, inspection, false).await?;
        Ok(false)
    }
}
