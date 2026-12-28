//! One job owns the command in a place. A reconnect joins its current progress.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::install::{
    ProviderInstallProgress, ProviderInstallStart, ProviderInstallStop, ProviderInstallSubscribe,
    ProviderInstallUpdateProgress, ProviderInstallUpdateRequest, ProviderInstallUpdateStart,
    ProviderInstallUpdateSubscribe,
};
use sidekicks_contracts::provider::settings::{
    ProviderInstallation, ProviderPlaceRequest, ProviderVersion,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::watch_changes;
use sidekicks_platforms::wsl;
use sidekicks_provider::build_record::write_observation;
use sidekicks_provider::installation::{
    native_installation, read_update, record_update, same_place,
};
use sidekicks_session::attention::provider_build_moment_id;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::jobs::{UpdateRequest, UpdateTarget};
use super::{DriverMethodReadError, Installations, Key};

fn progress<T: Clone + Send + Sync + 'static>(
    sender: &watch::Sender<Option<T>>,
) -> Box<dyn Feed<Emission = T>> {
    let mut values = sender.subscribe();
    values.mark_changed();
    watch_changes(values, |value| std::future::ready(Ok(value)))
}

/// The latest outcomes and a cancellation handle while an install runs.
pub(super) struct Job {
    install: watch::Sender<Option<ProviderInstallProgress>>,
    update: watch::Sender<Option<ProviderInstallUpdateProgress>>,
    running: Option<Running>,
}

struct Running {
    cancel: Option<CancellationToken>,
    finished: watch::Receiver<()>,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            install: watch::channel(None).0,
            update: watch::channel(None).0,
            running: None,
        }
    }
}

impl Installations {
    // An explicit destination can still stop or rejoin an admitted job after
    // discovery fails or the guest disappears. Omitted places need validation.
    fn job_key(
        &self,
        jobs: &HashMap<Key, Job>,
        request: ProviderPlaceRequest,
    ) -> Result<Key, HandlerError> {
        self.providers.descriptor(&request.provider)?;
        if wsl::CAN_HOST
            && request.place.is_some()
            && let Some((key, _)) = jobs.iter().find(|((provider, place), job)| {
                *provider == request.provider
                    && same_place(place.as_ref(), request.place.as_ref())
                    && job.running.is_some()
            })
        {
            return Ok(key.clone());
        }
        self.known_key(request)
    }

    /// A replacement command has its own update history. Keep any active job visible.
    pub(super) fn clear_settled_update(&self, key: &Key) {
        if let Some(job) = lock(&self.jobs).get(key) {
            job.update.send_if_modified(|value| {
                if matches!(value, Some(ProviderInstallUpdateProgress::Running { .. })) {
                    return false;
                }
                *value = Some(ProviderInstallUpdateProgress::Cleared {
                    provider: key.0.clone(),
                });
                true
            });
        }
    }

    async fn settled_update(
        &self,
        key: &Key,
    ) -> Result<Option<ProviderInstallUpdateProgress>, HandlerError> {
        let (provider, place) = key.clone();
        Ok(self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DriverMethodReadError>(read_update(reader, &provider, place.as_ref())?)
            })
            .await?)
    }

    /// Registers the install and update streams and their controls.
    pub(in crate::ipc::handlers::driver) fn register(
        self: &Arc<Self>,
        registry: &mut MethodRegistryBuilder,
    ) -> Result<(), RegistrationError> {
        let installs = Arc::clone(self);
        registry.register::<ProviderInstallStart, _>(
            move |request: ProviderPlaceRequest, _context: HandlerContext| {
                let installs = Arc::clone(&installs);
                async move {
                    let key = installs.key(request).await?;
                    installs.launch(key, None)?;
                    Ok(EmptyPayload {})
                }
                .boxed()
            },
        )?;
        let updates = Arc::clone(self);
        registry.register::<ProviderInstallUpdateStart, _>(
            move |request: ProviderInstallUpdateRequest, _context: HandlerContext| {
                let updates = Arc::clone(&updates);
                async move {
                    let key = updates
                        .key(ProviderPlaceRequest {
                            provider: request.provider,
                            place: request.place,
                        })
                        .await?;
                    if updates.lookup(&key)?.is_none() {
                        return Err(DomainError::new(
                            "No build is offered for this system.",
                            RefusalCode::ProviderNoBuildForSystem,
                        )
                        .into());
                    }
                    let (installation, target) = match updates.stored(&key).await? {
                        Some(row) => (Some(row.installation), row.target),
                        None if key.1.is_none() => (
                            native_installation(&updates.pool, key.0.clone())
                                .await
                                .map_err(|error| HandlerError::Internal(Box::new(error)))?,
                            None,
                        ),
                        None => (None, None),
                    };
                    let Some(ProviderInstallation::Installed {
                        raw_version,
                        parsed_version,
                        latest_version,
                        can_update,
                    }) = installation
                    else {
                        return Err(DomainError::new(
                            "Install the provider first.",
                            RefusalCode::ProviderNotInstalled,
                        )
                        .into());
                    };
                    let offered = if let Some(id) = request.offer_id {
                        let Some((_, version)) =
                            target
                                .as_ref()
                                .zip(latest_version)
                                .filter(|(target, version)| {
                                    can_update
                                        && provider_build_moment_id(
                                            &key.0,
                                            key.1.as_ref(),
                                            &target.command_path.to_string_lossy(),
                                            version.as_str(),
                                        ) == id
                                })
                        else {
                            return Err(DomainError::new(
                                "This update changed. Check the command in Settings.",
                                RefusalCode::ProviderUpdateOfferChanged,
                            )
                            .into());
                        };
                        Some(version)
                    } else {
                        None
                    };
                    updates.launch(
                        key,
                        Some(UpdateRequest::Manual {
                            version: parsed_version.or(raw_version),
                            target,
                            offered,
                        }),
                    )?;
                    Ok(EmptyPayload {})
                }
                .boxed()
            },
        )?;
        let stopping = Arc::clone(self);
        registry.register::<ProviderInstallStop, _>(
            move |request: ProviderPlaceRequest, _context: HandlerContext| {
                let stopping = Arc::clone(&stopping);
                async move {
                    let finished = {
                        let jobs = lock(&stopping.jobs);
                        let key = stopping.job_key(&jobs, request)?;
                        jobs.get(&key)
                            .and_then(|job| job.running.as_ref())
                            .and_then(|running| {
                                running.cancel.as_ref()?.cancel();
                                Some(running.finished.clone())
                            })
                    };
                    if let Some(mut finished) = finished {
                        while finished.changed().await.is_ok() {}
                    }
                    Ok(EmptyPayload {})
                }
                .boxed()
            },
        )?;
        let installs = Arc::clone(self);
        registry.register_subscription::<ProviderInstallSubscribe, _>(
            move |request: ProviderPlaceRequest,
                  _context: HandlerContext,
                  subscription_id: SubscriptionId| {
                let installs = Arc::clone(&installs);
                async move {
                    let mut jobs = lock(&installs.jobs);
                    let key = installs.job_key(&jobs, request)?;
                    let feed = progress(&jobs.entry(key).or_default().install);
                    Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
                }
                .boxed()
            },
        )?;
        let updates = Arc::clone(self);
        registry.register_subscription::<ProviderInstallUpdateSubscribe, _>(
            move |request: ProviderPlaceRequest,
                  _context: HandlerContext,
                  subscription_id: SubscriptionId| {
                let updates = Arc::clone(&updates);
                async move {
                    // A retarget can clear the old outcome while this read is in flight.
                    let (key, observed) = {
                        let mut jobs = lock(&updates.jobs);
                        let key = updates.job_key(&jobs, request)?;
                        let job = jobs.entry(key.clone()).or_default();
                        (key, job.update.subscribe())
                    };
                    let outcome = updates.settled_update(&key).await?;
                    let provider = key.0.clone();
                    let mut jobs = lock(&updates.jobs);
                    let job = jobs.entry(key).or_default();
                    if matches!(observed.has_changed(), Ok(false)) && job.update.borrow().is_none()
                    {
                        // An explicit empty replay distinguishes a new command from
                        // a subscription whose first delivery has yet to arrive.
                        job.update.send_replace(Some(
                            outcome.unwrap_or(ProviderInstallUpdateProgress::Cleared { provider }),
                        ));
                    }
                    let feed = progress(&job.update);
                    Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
                }
                .boxed()
            },
        )
    }

    // A policy change or disconnect can win the check lock after a
    // post-update check. Keep the result but drop any unsafe instructions.
    fn retain_verified_advice(
        &self,
        key: &Key,
        target: &UpdateTarget,
        outcome: &mut ProviderInstallUpdateProgress,
    ) {
        let current = target
            .advice
            .as_ref()
            .is_some_and(|policy| self.policy_matches(key, policy));
        if current
            && !matches!(&key.1, Some(Place::Wsl(place)) if !wsl::is_live(&self.spawner, place))
        {
            return;
        }
        match outcome {
            ProviderInstallUpdateProgress::NotUpdated { command, .. } => *command = None,
            ProviderInstallUpdateProgress::NeedsAdministrator { .. } => {
                *outcome = ProviderInstallUpdateProgress::Cleared {
                    provider: key.0.clone(),
                };
            }
            ProviderInstallUpdateProgress::Cleared { .. }
            | ProviderInstallUpdateProgress::Running { .. }
            | ProviderInstallUpdateProgress::Updated { .. }
            | ProviderInstallUpdateProgress::Current { .. } => {}
        }
    }

    // An automatic failure can leave the same release available for a manual retry.
    // Publish that offer and its outcome together, only while the command still names it.
    async fn save_update(
        &self,
        key: &Key,
        requested_release: Option<&ProviderVersion>,
        outcome: &mut ProviderInstallUpdateProgress,
    ) -> io::Result<()> {
        let mut change = None;
        if let Some(release) = requested_release
            && matches!(
                outcome,
                ProviderInstallUpdateProgress::NotUpdated { .. }
                    | ProviderInstallUpdateProgress::NeedsAdministrator { .. }
            )
            && let Some(row) = self.stored(key).await.map_err(io::Error::other)?
            && let Some(command) = row.target
            && let ProviderInstallation::Installed {
                can_update: true,
                latest_version: Some(current),
                ..
            } = row.installation
        {
            if &current != release {
                *outcome = ProviderInstallUpdateProgress::Cleared {
                    provider: key.0.clone(),
                };
                return Ok(());
            }
            change = self.build_change(key, &command, release, None).await?;
        }
        let settled = (!matches!(outcome, ProviderInstallUpdateProgress::Cleared { .. }))
            .then_some(&*outcome);
        let statement = record_update(&key.0, key.1.as_ref(), settled);
        write_observation(&self.writer, &self.readers, vec![statement], change)
            .await
            .map_err(io::Error::other)
    }

    /// Starts a job once. A second caller joins the existing progress.
    pub(super) fn launch(
        self: &Arc<Self>,
        key: Key,
        update: Option<UpdateRequest>,
    ) -> Result<(), HandlerError> {
        let lookup = self.lookup(&key)?.ok_or_else(|| {
            DomainError::new(
                "No build is offered for this system.",
                RefusalCode::ProviderNoBuildForSystem,
            )
        })?;
        let mut jobs = lock(&self.jobs);
        let job = jobs.entry(key.clone()).or_default();
        if job.running.is_some() {
            return Ok(());
        }
        let stop = self.stop.child_token();
        let (finish, finished) = watch::channel(());
        job.running = Some(Running {
            cancel: update.is_none().then(|| stop.clone()),
            finished,
        });
        let provider = key.0.clone();
        if update.is_some() {
            job.update
                .send_replace(Some(ProviderInstallUpdateProgress::Running { provider }));
        } else {
            job.install
                .send_replace(Some(ProviderInstallProgress::Running { provider }));
        }
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let (outcome, _guard) = if let Some(request) = update {
                let requested_release = match &request {
                    UpdateRequest::Automatic { latest, .. } => Some(latest.clone()),
                    UpdateRequest::Manual { offered, .. } => offered.clone(),
                };
                let mut target = request.target();
                let Some(mut outcome) = stop
                    .run_until_cancelled(service.update(&key, lookup, request, &mut target))
                    .await
                else {
                    return;
                };
                // The same lock protects the database and the watch publication. A
                // replacement that won earlier must never inherit this job's answer.
                let guard = service.check_lock(&key).lock_owned().await;
                if matches!(outcome, ProviderInstallUpdateProgress::Cleared { .. }) {
                    // No dispatch or a changed selection. A check that replaced
                    // the command also cleared its old outcome under this lock.
                    match service.settled_update(&key).await {
                        Ok(Some(last)) => outcome = last,
                        Ok(None) => {}
                        Err(error) => tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "could not restore the previous update result"
                        ),
                    }
                } else {
                    match service.confirm_update_target(&key, &target).await {
                        Ok(true) => {
                            service.retain_verified_advice(&key, &target, &mut outcome);
                            if let Err(error) = service
                                .save_update(&key, requested_release.as_ref(), &mut outcome)
                                .await
                            {
                                tracing::error!(
                                    error = &error as &dyn std::error::Error,
                                    "the provider update result could not be stored"
                                );
                            }
                        }
                        other => {
                            if let Err(error) = other {
                                tracing::warn!(
                                    error = &error as &dyn std::error::Error,
                                    "the update target could not be verified"
                                );
                            }
                            outcome = ProviderInstallUpdateProgress::Cleared {
                                provider: key.0.clone(),
                            };
                        }
                    }
                }
                (Ok(outcome), Some(guard))
            } else {
                (Err(service.install(&key, lookup, &stop).await), None)
            };
            let mut jobs = lock(&service.jobs);
            let job = jobs.get_mut(&key).expect("a running job retains its place");
            match outcome {
                Ok(progress) => {
                    job.update.send_replace(Some(progress));
                }
                Err(progress) => {
                    job.install.send_replace(Some(progress));
                }
            }
            job.running = None;
            drop(finish);
            service.changes.send_replace(());
        });
        Ok(())
    }
}
