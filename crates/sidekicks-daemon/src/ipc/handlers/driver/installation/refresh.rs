//! Release checks share the wall-clock scheduler and the stored build record. A marker never
//! supplies a command to run. It selects the version of the driver's own update.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use reqwest::header::{ETAG, IF_NONE_MATCH};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::settings::{ProviderInstallation, ProviderVersion};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::wsl::{self, is_live, running_distributions};
use sidekicks_provider::build_record::{
    RecordedProviderBuild, record_statements, recorded_arrival,
};
use sidekicks_provider::installation::{
    MarkerAnswer, MarkerEtag, StoredPlaceReading, is_newer, record_check, record_marker,
};
use sidekicks_provider::wsl::CommandCheck;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::outbound_http::{outbound_client_builder, read_capped_body};
use sidekicks_std::scheduler::{JobCondition, ScheduleError};
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::check::Installed;
use super::jobs::{Attempt, UpdateRequest};
use super::{DriverMethodReadError, Installations, Key};

const INTERVAL: Duration = Duration::from_mins(10);
const MARKER_BOUND: usize = 1024 * 1024;

/// The opening page and the release scheduler can request the same reading.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckRequest {
    Page,
    Timer,
    Connected,
}

#[derive(Default)]
struct Pending {
    page: bool,
    release: bool,
    restarted: bool,
}

/// One check per command, plus the channel already seen by the release scheduler.
/// A stop and a new connection may be delivered as one change for the same name.
#[derive(Default)]
pub(super) struct PlaceCheck {
    pending: Option<Pending>,
    server: Option<CancellationToken>,
}

impl PlaceCheck {
    pub(super) fn requested_by_page(&self) -> bool {
        self.pending.as_ref().is_some_and(|pending| pending.page)
    }

    fn observe(&mut self, serving: Option<CancellationToken>) -> bool {
        if serving.is_none()
            || self
                .server
                .as_ref()
                .is_some_and(|token| !token.is_cancelled())
        {
            return false;
        }
        if let Some(pending) = &mut self.pending {
            pending.restarted |= self.server.is_some();
            pending.release = true;
        }
        self.server = serving;
        true
    }
}

/// A comparison applies only to the same installed command that requested it.
pub(super) enum MarkerReading {
    Available {
        version: ProviderVersion,
        automatic: bool,
    },
    Current(ProviderVersion),
    /// A manual installer can still use its pinned release without a local comparison.
    Uncompared(ProviderVersion),
    Replaced,
}

fn guest_places(running: &[WslPlace]) -> Vec<Option<Place>> {
    running
        .iter()
        .cloned()
        .map(|guest| Some(Place::Wsl(guest)))
        .collect()
}

impl Installations {
    /// Starts automatic checks only for the real daemon. A guest enters the schedule when up.
    pub(crate) fn start(
        self: &Arc<Self>,
        shutdown: CancellationToken,
    ) -> Result<(), ScheduleError> {
        let mut running = running_distributions(&self.spawner);
        let mut previous = running.borrow_and_update().clone();
        let owner = Arc::downgrade(self);
        let timer = self.scheduler.schedule_repeating(
            "provider versions",
            JobCondition::Always,
            INTERVAL,
            INTERVAL,
            move |stop| {
                let owner = owner.clone();
                async move {
                    if let Some(service) = owner.upgrade()
                        && !stop.is_cancelled()
                    {
                        let running = running_distributions(&service.spawner);
                        service.check_releases(&running.borrow());
                    }
                    Ok(())
                }
                .boxed()
            },
        )?;
        let service = Arc::clone(self);
        tokio::spawn(async move {
            // Subscribe before the first check. An unchanged release still needs
            // a new decision when automatic updates are switched on or off.
            let preferences = async {
                let settings = service.settings.watch().await;
                if shutdown.is_cancelled() {
                    return;
                }
                let running = running_distributions(&service.spawner);
                let mut settings = match settings {
                    Ok(settings) => settings,
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "could not follow the automatic update setting"
                        );
                        service.check_releases(&running.borrow());
                        return;
                    }
                };
                let mut enabled = settings.borrow_and_update().provider_updates_automatic;
                service.check_releases(&running.borrow());
                while settings.changed().await.is_ok() {
                    let next = settings.borrow_and_update().provider_updates_automatic;
                    if next != enabled {
                        enabled = next;
                        service.check_releases(&running.borrow());
                    }
                }
            };
            let (lost, mut refresh) = mpsc::channel(1);
            let follow = async {
                while running.changed().await.is_ok() {
                    let running_now = running.borrow_and_update().clone();
                    let ended = previous.iter().any(|place| !running_now.contains(place));
                    previous = running_now;
                    service.queue_checks(&guest_places(&previous), CheckRequest::Connected);
                    service.changes.send_replace(());
                    if ended {
                        // A pending inventory read already covers this disconnect.
                        let _pending = lost.try_send(());
                    }
                }
            };
            let discover = async {
                while refresh.recv().await.is_some() {
                    if let Err(error) = service.discover().await {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "could not refresh the distribution list"
                        );
                    }
                }
            };
            shutdown
                .run_until_cancelled(async {
                    tokio::join!(preferences, follow, discover);
                })
                .await;
            timer.cancel();
            service.stop.cancel();
        });
        Ok(())
    }

    fn check_releases(self: &Arc<Self>, running: &[WslPlace]) {
        let mut places = guest_places(running);
        places.push(None);
        self.queue_checks(&places, CheckRequest::Timer);
    }

    pub(super) fn server_disconnect(&self, key: &Key) -> Option<CancellationToken> {
        let Some(Place::Wsl(place)) = &key.1 else {
            return None;
        };
        wsl::server_disconnect(&self.spawner, place)
    }

    /// Register all intents before dispatching any work. In particular, a page
    /// check might open the server that triggers the first release check.
    pub(super) fn queue_checks(self: &Arc<Self>, places: &[Option<Place>], source: CheckRequest) {
        let mut work = Vec::new();
        {
            let mut checks = lock(&self.checking);
            checks.retain(|_, check| {
                check.pending.is_some()
                    || check
                        .server
                        .as_ref()
                        .is_some_and(|token| !token.is_cancelled())
            });
            for (provider, _) in self.providers.drivers() {
                for place in places {
                    let key = (provider.clone(), place.clone());
                    let state = checks.entry(key.clone()).or_default();
                    let connected = state.observe(self.server_disconnect(&key));
                    if source == CheckRequest::Connected && !connected {
                        continue;
                    }
                    if state.pending.is_none() {
                        work.push(key);
                    }
                    let pending = state.pending.get_or_insert_default();
                    pending.page |= source == CheckRequest::Page;
                    pending.release |= connected || source != CheckRequest::Page;
                }
            }
        }
        for key in work {
            let service = Arc::clone(self);
            tokio::spawn(async move {
                let check = service.check_for_refresh(&key);
                if let Some(Err(error)) = service.stop.run_until_cancelled(check).await {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        provider = %key.0, "the provider version could not be refreshed"
                    );
                }
            });
        }
    }

    async fn check_for_refresh(self: &Arc<Self>, key: &Key) -> Result<(), HandlerError> {
        let guard = self.check_lock(key).lock_owned().await;
        let (pending, reading, from_page, disconnected) = loop {
            let page = {
                let mut checks = lock(&self.checking);
                let state = checks.get_mut(key).expect("queued check");
                state.observe(self.server_disconnect(key));
                if state
                    .server
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    state.server = None;
                }
                if key.1.is_some() && state.server.is_none() && !state.requested_by_page() {
                    // No automatic read can begin here. Release this slot under
                    // the same lock that queues the next channel's own check.
                    checks.remove(key);
                    return Ok(());
                }
                let pending = state.pending.as_mut().expect("pending reading");
                pending.restarted = false;
                pending.page
            };
            let check = if page {
                CommandCheck::RunningDistribution
            } else {
                CommandCheck::RunningServer
            };
            let reading = self.check_running_locked(key, check).await;
            let mut checks = lock(&self.checking);
            let state = checks.get_mut(key).expect("active check");
            let serving = self.server_disconnect(key);
            let page_lost_server = !page && key.1.is_some() && serving.is_none();
            state.observe(serving);
            if state
                .pending
                .as_ref()
                .is_some_and(|request| request.restarted || (request.page && page_lost_server))
            {
                continue;
            }
            let request = state.pending.take().expect("pending reading");
            break (request, reading, page, state.server.clone());
        };
        self.changes.send_replace(());
        let Some(current) = reading? else {
            return Ok(());
        };
        if pending.page && !from_page && key.1.is_some() {
            self.refresh_settings(key, &self.settings.read().await?.settings)
                .await?;
            self.changes.send_replace(());
        }
        drop(guard);
        if !pending.release {
            return Ok(());
        }
        let release = self.refresh_one(key, current);
        match disconnected {
            Some(ended) => ended.run_until_cancelled(release).await.unwrap_or(Ok(())),
            None => release.await,
        }
    }

    async fn refresh_one(
        self: &Arc<Self>,
        key: &Key,
        current: Installed,
    ) -> Result<(), HandlerError> {
        if current.parsed_version.is_none() || !current.build.update.manual {
            return Ok(());
        }
        let latest = match self
            .marker(key, &current)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
        {
            MarkerReading::Available {
                version,
                automatic: true,
            } => version,
            MarkerReading::Available {
                automatic: false, ..
            } => return Ok(()),
            MarkerReading::Current(_) => {
                lock(&self.attempted).remove(key);
                return Ok(());
            }
            MarkerReading::Replaced | MarkerReading::Uncompared(_) => return Ok(()),
        };
        if lock(&self.attempted).get(key) != Some(&Attempt::new(&current, &latest))
            && !matches!(&key.1, Some(Place::Wsl(place)) if !is_live(&self.spawner, place))
        {
            let request = UpdateRequest::Automatic {
                current: Box::new(current),
                latest,
            };
            self.launch(key.clone(), Some(request))?;
        }
        Ok(())
    }

    // Page checks can advance the date without changing the request. Only
    // the selected executable, version, release source and policy matter.
    async fn marker_target(
        &self,
        key: &Key,
        current: &Installed,
    ) -> io::Result<Option<StoredPlaceReading>> {
        let stored = self.stored(key).await.map_err(io::Error::other)?;
        Ok(stored.filter(|row| {
            let ProviderInstallation::Installed { parsed_version, .. } = &row.installation else {
                return false;
            };
            row.target.as_ref() == Some(&current.build.target)
                && row.marker_source.as_ref() == Some(&current.marker_source)
                && *parsed_version == current.parsed_version
                && self.policy_matches(key, &current.build.update)
        }))
    }

    /// Checks the marker for the currently installed command and publishes any newer version.
    pub(super) async fn marker(&self, key: &Key, current: &Installed) -> io::Result<MarkerReading> {
        let lookup = self
            .lookup(key)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("The command has no release marker."))?;
        let update = current.build.update.entry(lookup);
        let marker = &update.marker;
        let address = &current.marker_source;
        let marker_lock = Arc::clone(&lock(&self.checks).entry(key.clone()).or_default().marker);
        let _request = marker_lock.lock_owned().await;
        let Some(stored) = self.marker_target(key, current).await? else {
            return Ok(MarkerReading::Replaced);
        };
        let client = outbound_client_builder(0)
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(io::Error::other)?;
        let mut request = client.get(address.as_str());
        if let Some(previous) = &stored.marker {
            request = request.header(IF_NONE_MATCH, previous.etag.as_str());
        }
        let response = request.send().await.map_err(io::Error::other)?;
        // Even an unchanged marker can be newer than a freshly reinstalled command.
        let (build, etag) = if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            let previous = stored.marker.ok_or_else(|| {
                io::Error::other("The release marker sent no version on its first check.")
            })?;
            (previous.build, None)
        } else {
            let response = response.error_for_status().map_err(io::Error::other)?;
            let etag = response
                .headers()
                .get(ETAG)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| MarkerEtag::new(value.to_owned()).ok());
            let body = read_capped_body(response, MARKER_BOUND)
                .await
                .map_err(io::Error::other)?;
            (
                (marker.read_version)(&body).map_err(io::Error::other)?,
                etag,
            )
        };
        // The file might have changed while the network request was out.
        let _guard = self.check_lock(key).lock_owned().await;
        let Some(mut stored) = self.marker_target(key, current).await? else {
            return Ok(MarkerReading::Replaced);
        };
        let ProviderInstallation::Installed { latest_version, .. } = &mut stored.installation
        else {
            return Ok(MarkerReading::Replaced);
        };
        let reading = match &current.parsed_version {
            Some(version) if is_newer(version, &build).map_err(io::Error::other)? => {
                let enabled = match self.settings.read_without_repair().await {
                    Ok(settings) => settings.provider_updates_automatic,
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "cannot confirm permission to update automatically"
                        );
                        false
                    }
                };
                MarkerReading::Available {
                    version: build.clone(),
                    automatic: current
                        .build
                        .update
                        .automatic_environment(lookup, enabled)
                        .is_some(),
                }
            }
            Some(version) => MarkerReading::Current(version.clone()),
            None => MarkerReading::Uncompared(build.clone()),
        };
        let available = match &reading {
            MarkerReading::Available { version, .. } => Some(version.clone()),
            _ => None,
        };
        let mut statements = Vec::new();
        if *latest_version != available {
            latest_version.clone_from(&available);
            statements.push(record_check(
                &key.0,
                key.1.as_ref(),
                &stored.installation,
                stored.target.as_ref(),
                Some(address),
                &stored.checked_at,
            ));
        }
        if let Some(etag) = etag {
            statements.push(record_marker(
                &key.0,
                key.1.as_ref(),
                &MarkerAnswer { etag, build },
            ));
        }
        let mut recorded = false;
        if let MarkerReading::Available {
            version,
            automatic: false,
        } = &reading
        {
            let provider = key.0.clone();
            let printed = version.as_str().to_owned();
            let arrival = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, DriverMethodReadError>(recorded_arrival(reader, &provider, &printed)?)
                })
                .await
                .map_err(io::Error::other)?;
            if arrival.is_none() {
                statements.extend(record_statements(
                    &RecordedProviderBuild {
                        provider: key.0.clone(),
                        version: version.as_str().to_owned(),
                        from_version: None,
                        recorded_at: WireInstant::now(),
                    },
                    self.readers.change_statements(),
                ));
                recorded = true;
            }
        }
        if statements.is_empty() {
            return Ok(reading);
        }
        self.writer
            .write(statements)
            .await
            .map_err(io::Error::other)?;
        if recorded {
            self.readers.build_recorded();
        }
        self.changes.send_replace(());
        Ok(reading)
    }
}
