//! One machine wildcard for the lifetime of a negotiated public port route.
//! The key and the renewal decision survive a restart in the local credential
//! store. No account or order is opened until a port is shared.

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use instant_acme::{CertificateIdentifier, RenewalInfo};
use rustls::pki_types::pem::{Error as PemError, PemObject as _};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize, Serializer};
use sidekicks_contracts::machine::zone::MachineZone;
use sidekicks_contracts::trust_statement::MachineIdentityKey;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_platforms::WallClock;
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::retry::jitter::draw_jitter_sample;
use sidekicks_std::scheduler::armed_instant::ARM_RETRY_DELAY;
use sidekicks_std::scheduler::{JobCondition, ScheduleError, ScheduledJobHandle, Scheduler};
use sidekicks_store::credential_store::{KeychainRefusal, SecretKeychain};
use sidekicks_store::database::stored_column::StoredJsonFault;
use tokio::sync::{oneshot, watch};
use x509_parser::extensions::GeneralName;
use x509_parser::parse_x509_certificate;

use super::{HostedSignIn, RemoteGrant};

mod issuance;

// Bound each order and start backing off before contacting the issuer. An
// interrupted request must not be repeated on every relay reconnect.
const ATTEMPT: Duration = Duration::from_mins(3);
const FIRST_RETRY: Duration = Duration::from_mins(15);
const LAST_RETRY: Duration = Duration::from_hours(6);

/// A key checked against this machine's wildcard. Only a current share can use it.
#[derive(Clone)]
pub(crate) struct PortCertificate {
    /// The exact DNS namespace verified at negotiation.
    pub(crate) zone: Arc<MachineZone>,
    /// The certificate chain and signing key used by the machine's TLS endpoint.
    pub(crate) key: Arc<CertifiedKey>,
    starts: SystemTime,
    ends: SystemTime,
    clock: Arc<dyn WallClock>,
}

impl PortCertificate {
    /// Check at use time as a renewal can be pending or the clock can move.
    pub(crate) fn is_valid(&self) -> bool {
        let now = self.clock.now();
        self.starts <= now && now < self.ends
    }

    fn identifier(&self) -> Result<CertificateIdentifier<'static>, Failure> {
        CertificateIdentifier::try_from(&self.key.cert[0])
            .map(CertificateIdentifier::into_owned)
            .map_err(|error| Stage::Certificate.caused_by(error))
    }
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Storage,
    Account,
    Order,
    Authorization,
    Certificate,
    Renewal,
    Timeout,
}

// The log follows sources. Keep only causes that cannot quote a credential,
// a challenge or an issuer's raw response.
#[derive(Debug, thiserror::Error)]
#[error("shared port certificate failure at {stage:?}")]
struct Failure {
    stage: Stage,
    #[source]
    cause: Option<Box<dyn Error + Send + Sync>>,
}

impl Stage {
    fn caused_by(self, cause: impl Into<Box<dyn Error + Send + Sync>>) -> Failure {
        Failure {
            stage: self,
            cause: Some(cause.into()),
        }
    }
}

impl From<Stage> for Failure {
    fn from(stage: Stage) -> Self {
        Self { stage, cause: None }
    }
}

impl From<KeychainRefusal> for Failure {
    fn from(error: KeychainRefusal) -> Self {
        Stage::Storage.caused_by(RedactedError::new(&error))
    }
}

impl From<serde_json::Error> for Failure {
    fn from(error: serde_json::Error) -> Self {
        Stage::Storage.caused_by(StoredJsonFault::from(error))
    }
}

impl From<PemError> for Failure {
    fn from(error: PemError) -> Self {
        // A malformed PEM header can include the offending bytes.
        Stage::Certificate.caused_by(match error {
            PemError::MissingSectionEnd { .. } => "missing PEM end marker",
            PemError::IllegalSectionStart { .. } => "invalid PEM start marker",
            PemError::Base64Decode(_) => "invalid PEM encoding",
            PemError::NoItemsFound => "missing PEM section",
            PemError::SectionTooLarge => "oversized PEM section",
            PemError::Io(error) => return Stage::Certificate.caused_by(error.kind().to_string()),
            _ => "invalid PEM data",
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Issued {
    chain: String,
    #[serde(serialize_with = "write_key")]
    private: SecretString,
}

fn write_key<S: Serializer>(key: &SecretString, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(key.expose_secret())
}

impl Issued {
    fn checked(
        &self,
        zone: &Arc<MachineZone>,
        clock: &Arc<dyn WallClock>,
    ) -> Result<PortCertificate, Failure> {
        let chain =
            CertificateDer::pem_slice_iter(self.chain.as_bytes()).collect::<Result<Vec<_>, _>>()?;
        let private = PrivateKeyDer::from_pem_slice(self.private.expose_secret().as_bytes())?;
        let key = CertifiedKey::from_der(
            chain,
            private,
            &rustls::crypto::aws_lc_rs::default_provider(),
        )
        .map_err(|error| Stage::Certificate.caused_by(error))?;
        key.keys_match()
            .map_err(|error| Stage::Certificate.caused_by(error))?;
        let leaf = key.cert.first().ok_or(Stage::Certificate)?;
        let (_, cert) = parse_x509_certificate(leaf.as_ref())
            .map_err(|error| Stage::Certificate.caused_by(error))?;
        let names = cert
            .subject_alternative_name()
            .map_err(|error| Stage::Certificate.caused_by(error))?
            .ok_or(Stage::Certificate)?;
        let expected = format!("*.{}", zone.name());
        if !matches!(
            names.value.general_names.as_slice(),
            [GeneralName::DNSName(name)] if *name == expected
        ) {
            return Err(Stage::Certificate.into());
        }
        let starts = instant(cert.validity().not_before.timestamp())?;
        let ends = instant(cert.validity().not_after.timestamp())?;
        if starts >= ends {
            return Err(Stage::Certificate.into());
        }
        Ok(PortCertificate {
            zone: Arc::clone(zone),
            key: Arc::new(key),
            starts,
            ends,
            clock: Arc::clone(clock),
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    issued: Option<Issued>,
    // The next ARI query and the selected instant from the last successful answer.
    check: Option<SystemTime>,
    renew: Option<SystemTime>,
    retry: Option<SystemTime>,
    failures: u8,
}

impl State {
    async fn load(store: &dyn SecretKeychain, name: &str) -> Result<Self, Failure> {
        let Some(raw) = store.read(name).await? else {
            return Ok(Self::default());
        };
        serde_json::from_str(raw.expose_secret()).map_err(Failure::from)
    }

    async fn save(&self, store: &dyn SecretKeychain, name: &str) -> Result<(), Failure> {
        let value = SecretString::from(serde_json::to_string(self)?);
        store
            .write_verified(name, &value)
            .await
            .map_err(Failure::from)
    }

    fn next(&self, now: SystemTime, current: Option<&PortCertificate>) -> SystemTime {
        let due = match current {
            Some(cert) if now < cert.starts => cert.starts,
            Some(cert) if now < cert.ends => self
                .check
                .unwrap_or(now)
                .min(self.renew.unwrap_or(cert.ends))
                .min(cert.ends),
            _ => now,
        };
        self.retry.map_or(due, |retry| retry.max(due))
    }

    fn back_off(&mut self, now: SystemTime) {
        let wait = FIRST_RETRY
            .saturating_mul(1u32 << self.failures.min(5))
            .min(LAST_RETRY);
        self.failures = self.failures.saturating_add(1);
        // A failed ARI recheck must not postpone an already scheduled renewal.
        self.retry = Some(
            self.renew
                .filter(|at| *at > now)
                .map_or(now + wait, |at| at.min(now + wait)),
        );
    }

    fn schedule(
        &mut self,
        now: SystemTime,
        cert: &PortCertificate,
        info: &RenewalInfo,
        delay: Duration,
    ) -> Result<(), Failure> {
        let start = instant(info.suggested_window.start.unix_timestamp())?;
        let end = instant(info.suggested_window.end.unix_timestamp())?.min(cert.ends);
        let span = end
            .duration_since(start)
            .map_err(|error| Stage::Renewal.caused_by(error))?
            .as_secs();
        if span == 0 || end <= cert.starts {
            return Err(Stage::Renewal.into());
        }
        let renew = if let Some(selected) = self.renew.filter(|time| *time >= start && *time < end)
        {
            selected
        } else if start <= now {
            now
        } else {
            // Map a uniform 64-bit sample into the half-open window in seconds.
            let seconds = (u128::from(draw_jitter_sample()) * u128::from(span)) >> 64;
            start + Duration::from_secs(u64::try_from(seconds).expect("a window fits in u64"))
        };
        self.renew = Some(renew);
        self.check = Some(now + delay.clamp(Duration::from_hours(1), Duration::from_hours(24)));
        Ok(())
    }
}

struct Registration<'a> {
    service: &'a Arc<HostedSignIn>,
    grant: &'a RemoteGrant,
    zone: &'a Arc<MachineZone>,
    identity: MachineIdentityKey,
    name: String,
}

impl HostedSignIn {
    /// Serve a checked wildcard while this grant has a live public relay and
    /// a shared port. Dropping the grant cancels any ACME work and its timer.
    pub(crate) async fn serve_certificates(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        mut ports: watch::Receiver<Arc<[Port]>>,
        mut zone: watch::Receiver<Option<Arc<MachineZone>>>,
        publish: watch::Sender<Option<PortCertificate>>,
    ) {
        loop {
            let selected = zone.borrow_and_update().clone();
            let shared = !ports.borrow_and_update().is_empty();
            if let Some(selected) = selected
                && shared
            {
                tokio::select! {
                    biased;
                    result = zone.changed() => if result.is_err() { return },
                    result = ports.wait_for(|list| list.is_empty()) => {
                        if result.is_err() { return }
                    },
                    () = self.maintain_certificate(grant, &selected, &publish) => return,
                }
                publish.send_replace(None);
            } else {
                tokio::select! {
                    result = zone.changed() => if result.is_err() { return },
                    result = ports.changed() => if result.is_err() { return },
                }
            }
        }
    }

    async fn maintain_certificate(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        zone: &Arc<MachineZone>,
        publish: &watch::Sender<Option<PortCertificate>>,
    ) {
        let timer_failures = FailureEpisode::default();
        loop {
            let result = async {
                let identity = self
                    .registration_key(grant)
                    .await
                    .map_err(|error| Stage::Storage.caused_by(RedactedError::new(&error)))?;
                let scope = serde_json::to_vec(&(&grant.identity, &identity))?;
                let name = format!("acme-{}", blake3::hash(&scope).to_hex());
                Registration {
                    service: self,
                    grant,
                    zone,
                    identity,
                    name,
                }
                .advance(publish)
                .await
            }
            .await;
            let next = match result {
                Ok(next) => next,
                Err(reason) => {
                    tracing::warn!(
                        stage = ?reason.stage,
                        error = &reason as &(dyn Error + 'static),
                        "Couldn't refresh the shared port certificate"
                    );
                    self.services.clock.now() + FIRST_RETRY
                }
            };
            if next > self.services.clock.now() {
                wait(&self.services.scheduler, next, &timer_failures).await;
            }
        }
    }
}

impl Registration<'_> {
    async fn advance(
        &self,
        publish: &watch::Sender<Option<PortCertificate>>,
    ) -> Result<SystemTime, Failure> {
        let services = &self.service.services;
        let store = &*services.keychain;
        let mut state = State::load(store, &self.name).await?;
        let current = state
            .issued
            .as_ref()
            .map(|issued| issued.checked(self.zone, &services.clock))
            .transpose()?;
        let now = services.clock.now();
        let due = state.next(now, current.as_ref());
        publish.send_replace(current.clone().filter(PortCertificate::is_valid));
        if due > now {
            return Ok(due);
        }

        state.back_off(now);
        state.save(store, &self.name).await?;
        let result = tokio::time::timeout(ATTEMPT, self.refresh(&mut state, current.as_ref()))
            .await
            .unwrap_or_else(|error| Err(Stage::Timeout.caused_by(error)));
        if let Err(reason) = result {
            tracing::warn!(
                stage = ?reason.stage,
                error = &reason as &(dyn Error + 'static),
                "Couldn't renew the shared port certificate"
            );
            return state.retry.ok_or(reason);
        }
        state.retry = None;
        state.failures = 0;
        state.save(store, &self.name).await?;
        // A new chain has no ARI check yet. Publish it immediately, before
        // contacting the issuer again. A window update can sleep in place.
        let now = services.clock.now();
        Ok(if state.check.is_none() {
            now
        } else {
            state.next(now, current.as_ref())
        })
    }
}

fn instant(seconds: i64) -> Result<SystemTime, Failure> {
    let seconds = u64::try_from(seconds).map_err(|error| Stage::Certificate.caused_by(error))?;
    UNIX_EPOCH
        .checked_add(Duration::from_secs(seconds))
        .ok_or(Stage::Certificate.into())
}

struct Timer(ScheduledJobHandle);
impl Drop for Timer {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn wait(scheduler: &Scheduler, next: SystemTime, timer_failures: &FailureEpisode) {
    let (sender, receiver) = oneshot::channel();
    let mut sender = Some(sender);
    match scheduler.schedule_at(
        "shared port certificate",
        JobCondition::Always,
        next,
        move |_| {
            if let Some(sender) = sender.take() {
                let _sent = sender.send(());
            }
            Box::pin(async { Ok(()) })
        },
    ) {
        Ok(handle) => {
            timer_failures.mark_succeeded();
            let _timer = Timer(handle);
            if receiver.await.is_ok() {
                return;
            }
        }
        Err(error @ ScheduleError::TimerNotArmed { .. }) => {
            if timer_failures.is_first_failure() {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not arm the shared port certificate timer, retrying in a minute"
                );
            }
        }
        Err(ScheduleError::Stopped { .. }) => {}
    }
    // A refused wall-clock timer must not loop or discard the recorded deadline.
    tokio::time::sleep(ARM_RETRY_DELAY).await;
}
