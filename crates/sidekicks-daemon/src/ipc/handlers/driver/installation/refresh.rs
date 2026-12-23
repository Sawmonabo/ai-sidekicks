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
use sidekicks_platforms::wsl::{is_live, running_distributions};
use sidekicks_provider::build_record::{
    RecordedProviderBuild, record_statements, recorded_arrival,
};
use sidekicks_provider::driver::install_table::{LatestVersionAddress, ProviderUpdateCommand};
use sidekicks_provider::installation::{
    MarkerAnswer, MarkerEtag, is_newer, record_check, record_marker,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::outbound_http::{outbound_client_builder, read_capped_body};
use sidekicks_std::scheduler::{JobCondition, ScheduleError};
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio_util::sync::CancellationToken;

use super::check::Installed;
use super::jobs::UpdateRequest;
use super::{DriverMethodReadError, Installations, Key};

const INTERVAL: Duration = Duration::from_mins(10);
const MARKER_BOUND: usize = 1024 * 1024;

/// A comparison applies only to the same installed command that requested it.
pub(super) enum MarkerReading {
    Available(ProviderVersion),
    Current,
    Replaced,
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
            Duration::ZERO,
            move |stop| {
                let owner = owner.clone();
                async move {
                    if let Some(service) = owner.upgrade() {
                        stop.run_until_cancelled(service.refresh()).await;
                    }
                    Ok(())
                }
                .boxed()
            },
        )?;
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let follow = async {
                while running.changed().await.is_ok() {
                    let current = running.borrow_and_update().clone();
                    let added = current
                        .iter()
                        .filter(|place| !previous.contains(place))
                        .cloned()
                        .collect::<Vec<_>>();
                    previous = current;
                    service.changes.send_replace(());
                    service.refresh_places(added, false).await;
                }
            };
            shutdown.run_until_cancelled(follow).await;
            timer.cancel();
            service.stop.cancel();
        });
        Ok(())
    }

    async fn refresh(self: &Arc<Self>) {
        let running = running_distributions(&self.spawner).borrow().clone();
        self.refresh_places(running, true).await;
    }

    async fn refresh_places(self: &Arc<Self>, guests: Vec<WslPlace>, include_native: bool) {
        let mut places = guests
            .into_iter()
            .map(|guest| Some(Place::Wsl(guest)))
            .collect::<Vec<_>>();
        if include_native {
            places.push(None);
        }
        for (provider, _) in self.providers.drivers() {
            for place in &places {
                let key = (provider.clone(), place.clone());
                if let Err(error) = self.refresh_one(&key).await {
                    tracing::warn!(%error,%provider,"the provider version could not be refreshed");
                }
            }
        }
    }

    async fn refresh_one(self: &Arc<Self>, key: &Key) -> Result<(), HandlerError> {
        let Some(current) = self.check_if_running(key).await? else {
            return Ok(());
        };
        let latest = match self
            .marker(key, &current)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
        {
            MarkerReading::Available(latest) => latest,
            MarkerReading::Current => {
                lock(&self.attempted).remove(key);
                return Ok(());
            }
            MarkerReading::Replaced => return Ok(()),
        };
        let Some(lookup) = self.lookup(key)? else {
            return Ok(());
        };
        if current.build.update.automatic
            && !matches!(
                current.build.update.entry(lookup).command,
                ProviderUpdateCommand::Shown(_)
            )
            && lock(&self.attempted).get(key) != Some(&latest)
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

    /// Checks the marker for the currently installed command and publishes any newer version.
    pub(super) async fn marker(&self, key: &Key, current: &Installed) -> io::Result<MarkerReading> {
        let lookup = self
            .lookup(key)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("The command has no release marker."))?;
        let update = current.build.update.entry(lookup);
        let marker = &update.marker;
        let address = match marker.address {
            LatestVersionAddress::Fixed(address) => address.to_owned(),
            LatestVersionAddress::PerChannel(base) => {
                format!("{base}{}", current.build.update.channel)
            }
        };
        let Some(stored) = self.stored(key).await.map_err(io::Error::other)? else {
            return Ok(MarkerReading::Replaced);
        };
        let client = outbound_client_builder(0)
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(io::Error::other)?;
        let mut request = client.get(address);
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
        let available = is_newer(&current.version, &build)
            .map_err(io::Error::other)?
            .then(|| build.clone());
        let reading = available
            .clone()
            .map_or(MarkerReading::Current, MarkerReading::Available);
        // The file might have changed while the network request was out.
        let _guard = self.check_lock(key).lock_owned().await;
        let Some(mut stored) = self.stored(key).await.map_err(io::Error::other)? else {
            return Ok(MarkerReading::Replaced);
        };
        if stored.target.as_ref() != Some(&current.build.target) {
            return Ok(MarkerReading::Replaced);
        }
        let ProviderInstallation::Installed { latest_version, .. } = &mut stored.installation
        else {
            return Ok(MarkerReading::Replaced);
        };
        if etag.is_none() && *latest_version == available {
            return Ok(reading);
        }
        latest_version.clone_from(&available);
        let mut statements = vec![record_check(
            &key.0,
            key.1.as_ref(),
            &stored.installation,
            stored.target.as_ref(),
            &stored.checked_at,
        )];
        if let Some(etag) = etag {
            statements.push(record_marker(
                &key.0,
                key.1.as_ref(),
                &MarkerAnswer { etag, build },
            ));
        }
        let mut recorded = false;
        if let Some(version) = &available
            && (!current.build.update.automatic
                || matches!(update.command, ProviderUpdateCommand::Shown(_)))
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
