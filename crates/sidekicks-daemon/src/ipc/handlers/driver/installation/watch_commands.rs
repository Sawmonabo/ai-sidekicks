//! Background observations live only while the daemon and the place are up.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::installation::{CommandTarget, CommandWatch, read_build};
use sidekicks_provider::wsl::{CommandCheck, CommandReading, inspect, wait_for_change};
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
}

impl Installations {
    /// Updates a running watch or starts one for a newly checked place.
    pub(super) fn arm_watch(
        self: &Arc<Self>,
        key: &Key,
        path: Option<String>,
        target: Option<CommandTarget>,
        login: LoginChanges,
    ) {
        let next = Resolution { path, target };
        let mut watchers = lock(&self.watchers);
        if let Some(watcher) = watchers.get(key)
            && !watcher.sender.is_closed()
            && !watcher
                .disconnected
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            let sender = &watcher.sender;
            if *sender.borrow() != next {
                sender.send_replace(next);
            }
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
            let mut login_changed = false;
            let result = tokio::select! {
                changed = input.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    retried = false;
                    continue;
                }
                changed = login.changed(), if key.1.is_none() && current.path.is_none() => {
                    if changed.is_err() {
                        return;
                    }
                    login_changed = true;
                    Ok(())
                }
                changed = self.wait_for_command(&key, &current) => changed,
            };
            if let Err(error) = result {
                if error.kind() == io::ErrorKind::NotConnected {
                    return;
                }
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    provider = %key.0, "the provider command watch failed"
                );
                if retried {
                    return;
                }
                retried = true;
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            retried = false;
            for attempt in 0..2 {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                let _guard = self.check_lock(&key).lock_owned().await;
                if input.has_changed().unwrap_or(true) {
                    // The winning check may have read the old login path before it
                    // acquired this watch. Reconcile against its new setting.
                    if login_changed {
                        login.mark_changed();
                    }
                    break;
                }
                match self
                    .recheck_target(&key, &current, attempt > 0, &login)
                    .await
                {
                    Ok(_) => break,
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        provider = %key.0, "a provider command change could not be checked"
                    ),
                }
            }
        }
    }

    async fn wait_for_command(&self, key: &Key, current: &Resolution) -> io::Result<()> {
        let target = current
            .target
            .as_ref()
            .map(|target| target.resolved_path.clone());
        if let Some(Place::Wsl(place)) = &key.1 {
            return wait_for_change(
                &self.spawner,
                place,
                key.0.clone(),
                current.path.clone(),
                target,
            )
            .await;
        }
        let descriptor = self
            .providers
            .descriptor(&key.0)
            .map_err(io::Error::other)?;
        let mut environment = self.environment(descriptor).await?;
        if current.path.is_none() {
            self.search.include_service_path(&mut environment);
        }
        let mut watcher = CommandWatch::start(
            descriptor,
            &self.home,
            &environment,
            current.path.clone(),
            target,
        )
        .await?;
        watcher.changed().await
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
        let automatic_path = key.1.is_none() && path.is_none();
        let current = Resolution {
            path,
            target: stored.target,
        };
        Ok(self.recheck_target(key, &current, false, &login).await?
            && !(automatic_path && login.has_changed().unwrap_or(true)))
    }

    // Only an unchanged lookup can still authorize an update for this target.
    async fn recheck_target(
        self: &Arc<Self>,
        key: &Key,
        current: &Resolution,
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
                current.path.as_deref(),
                current
                    .target
                    .as_ref()
                    .map_or(CommandCheck::RunningServer, CommandCheck::Watch),
            )
            .await
            {
                Ok(CommandReading::Unchanged) => return Ok(true),
                Ok(CommandReading::Checked(None)) if current.target.is_none() => return Ok(true),
                Ok(reading) => reading.into_build(),
                Err(error) if error.kind() == io::ErrorKind::NotConnected => return Ok(false),
                Err(error) => return Err(internal(error)),
            }
        } else if let Some(build) = self
            .resolve_native(key, descriptor, current.path.clone())
            .await
            .map_err(internal)?
        {
            let target = CommandTarget::read(&self.spawner, &build, descriptor)
                .await
                .map_err(internal)?;
            if Some(&target) == current.target.as_ref() {
                return Ok(true);
            }
            read_build(&self.spawner, build, descriptor, &self.home, &self.data)
                .await
                .map(Some)
        } else if current.target.is_some() {
            Ok(None)
        } else {
            return Ok(true);
        };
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
