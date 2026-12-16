//! One job owns the command in a place. A reconnect joins its current progress.

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::provider::install::{
    ProviderInstallProgress, ProviderInstallStart, ProviderInstallStop, ProviderInstallSubscribe,
    ProviderInstallUpdateProgress, ProviderInstallUpdateStart, ProviderInstallUpdateSubscribe,
};
use sidekicks_contracts::provider::settings::{ProviderPlaceRequest, ProviderVersion};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_provider::installation::{read_update, record_update};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use std::sync::Arc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{DriverMethodReadError, Installations, Key};

struct Progress<T>(watch::Receiver<Option<T>>);

impl<T: Clone + Send + Sync + 'static> Progress<T> {
    fn subscribe(sender: &watch::Sender<Option<T>>) -> Box<dyn Feed<Emission = T>> {
        let mut receiver = sender.subscribe();
        receiver.mark_changed();
        Box::new(Self(receiver))
    }
}

impl<T: Clone + Send + Sync + 'static> Feed for Progress<T> {
    type Emission = T;
    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<T>, HandlerError>> {
        async move {
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            while self.0.changed().await.is_ok() {
                if let Some(value) = self.0.borrow_and_update().clone() {
                    return Ok(Some(value));
                }
            }
            Ok(None)
        }
        .boxed()
    }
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
            move |request: ProviderPlaceRequest, _context: HandlerContext| {
                let updates = Arc::clone(&updates);
                async move {
                    let key = updates.key(request).await?;
                    if updates.lookup(&key)?.is_none() {
                        return Err(DomainError::new(
                            "No build is offered for this system.",
                            RefusalCode::ProviderNoBuildForSystem,
                        )
                        .into());
                    }
                    let installed = updates
                        .stored(&key)
                        .await?
                        .and_then(|row| super::check::version_of(&row.installation))
                        .ok_or_else(|| {
                            DomainError::new(
                                "Install the provider first.",
                                RefusalCode::ProviderNotInstalled,
                            )
                        })?;
                    updates.launch(key, Some(installed))?;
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
                    let key = stopping.key(request).await?;
                    let finished = lock(&stopping.jobs)
                        .get(&key)
                        .and_then(|job| job.running.as_ref())
                        .and_then(|running| {
                            running.cancel.as_ref()?.cancel();
                            Some(running.finished.clone())
                        });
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
                    let key = installs.subscription_key(request)?;
                    let feed =
                        Progress::subscribe(&lock(&installs.jobs).entry(key).or_default().install);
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
                    let key = updates.subscription_key(request)?;
                    let (provider, place) = key.clone();
                    let outcome = updates
                        .pool
                        .read(ReadLength::Short, move |reader| {
                            Ok::<_, DriverMethodReadError>(read_update(
                                reader,
                                &provider,
                                place.as_ref(),
                            )?)
                        })
                        .await?;
                    let mut jobs = lock(&updates.jobs);
                    let job = jobs.entry(key).or_default();
                    if job.update.borrow().is_none() && outcome.is_some() {
                        job.update.send_replace(outcome);
                    }
                    let feed = Progress::subscribe(&job.update);
                    Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
                }
                .boxed()
            },
        )
    }

    /// Starts a job once. A second caller joins the existing progress.
    pub(super) fn launch(
        self: &Arc<Self>,
        key: Key,
        update: Option<ProviderVersion>,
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
            let outcome = if let Some(original) = update {
                let Some(outcome) = stop
                    .run_until_cancelled(service.update(&key, lookup, original))
                    .await
                else {
                    return;
                };
                let statement = record_update(&key.0, key.1.as_ref(), &outcome);
                if let Err(error) = service.writer.write(vec![statement]).await {
                    tracing::error!(%error,"the provider update result could not be stored");
                }
                Ok(outcome)
            } else {
                Err(service.install(&key, lookup, &stop).await)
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
