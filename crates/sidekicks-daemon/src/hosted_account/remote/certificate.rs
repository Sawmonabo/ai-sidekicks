//! One machine wildcard for the lifetime of a negotiated public port route.
//! The key and the renewal decision survive a restart in the local credential
//! store. No account or order is opened until a port is shared.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use instant_acme::{CertificateIdentifier, RenewalInfo};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize, Serializer};
use sidekicks_contracts::machine::zone::MachineZone;
use sidekicks_contracts::trust_statement::MachineIdentityKey;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_platforms::WallClock;
use sidekicks_std::retry::jitter::draw_jitter_sample;
use sidekicks_std::scheduler::armed_instant::ARM_RETRY_DELAY;
use sidekicks_std::scheduler::{JobCondition, ScheduledJobHandle, Scheduler};
use sidekicks_store::credential_store::SecretKeychain;
use tokio::sync::{oneshot, watch};
use x509_parser::extensions::GeneralName;
use x509_parser::parse_x509_certificate;

use super::{HostedSignIn, RemoteGrant};

mod issuance;

// Bound each order and start backing off before contacting the issuer. An
// interrupted request must not be repeated on every relay reconnect.
const ATTEMPT: Duration = Duration::from_secs(180);
const FIRST_RETRY: Duration = Duration::from_secs(15 * 60);
const LAST_RETRY: Duration = Duration::from_secs(6 * 3600);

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
            .map(|id| id.into_owned())
            .map_err(|_| Failure::Certificate)
    }
}

// Never expose a raw CA response, a credential or the challenge in an error.
#[derive(Clone, Copy, Debug)]
enum Failure {
    Storage,
    Account,
    Order,
    Authorization,
    Certificate,
    Renewal,
    Timeout,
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
        let chain = CertificateDer::pem_slice_iter(self.chain.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Failure::Certificate)?;
        let private = PrivateKeyDer::from_pem_slice(self.private.expose_secret().as_bytes())
            .map_err(|_| Failure::Certificate)?;
        let key = CertifiedKey::from_der(
            chain,
            private,
            &rustls::crypto::aws_lc_rs::default_provider(),
        )
        .map_err(|_| Failure::Certificate)?;
        key.keys_match().map_err(|_| Failure::Certificate)?;
        let leaf = key.cert.first().ok_or(Failure::Certificate)?;
        let (_, cert) = parse_x509_certificate(leaf.as_ref()).map_err(|_| Failure::Certificate)?;
        let names = cert
            .subject_alternative_name()
            .map_err(|_| Failure::Certificate)?
            .ok_or(Failure::Certificate)?;
        let expected = format!("*.{}", zone.name());
        if !matches!(names.value.general_names.as_slice(), [GeneralName::DNSName(name)] if *name == expected)
        {
            return Err(Failure::Certificate);
        }
        let starts = instant(cert.validity().not_before.timestamp())?;
        let ends = instant(cert.validity().not_after.timestamp())?;
        if starts >= ends {
            return Err(Failure::Certificate);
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
        let Some(raw) = store.read(name).await.map_err(|_| Failure::Storage)? else {
            return Ok(Self::default());
        };
        serde_json::from_str(raw.expose_secret()).map_err(|_| Failure::Storage)
    }

    async fn save(&self, store: &dyn SecretKeychain, name: &str) -> Result<(), Failure> {
        let value = SecretString::from(serde_json::to_string(self).map_err(|_| Failure::Storage)?);
        store
            .write_verified(name, &value)
            .await
            .map_err(|_| Failure::Storage)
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
            .map_err(|_| Failure::Renewal)?
            .as_secs();
        if span == 0 || end <= cert.starts {
            return Err(Failure::Renewal);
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
        self.check = Some(now + delay.clamp(Duration::from_secs(3600), Duration::from_secs(86400)));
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
                    result = ports.wait_for(|list| list.is_empty()) => if result.is_err() { return },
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
        loop {
            let result = async {
                let identity = self
                    .registration_key(grant)
                    .await
                    .map_err(|_| Failure::Storage)?;
                let scope = serde_json::to_vec(&(&grant.identity, &identity))
                    .map_err(|_| Failure::Storage)?;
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
                    tracing::warn!(stage = ?reason, "Couldn't refresh the shared port certificate");
                    self.services.clock.now() + FIRST_RETRY
                }
            };
            if next > self.services.clock.now() {
                wait(&self.services.scheduler, next).await;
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
            .unwrap_or(Err(Failure::Timeout));
        if let Err(reason) = result {
            tracing::warn!(stage = ?reason, "Couldn't renew the shared port certificate");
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
    let seconds = u64::try_from(seconds).map_err(|_| Failure::Certificate)?;
    UNIX_EPOCH
        .checked_add(Duration::from_secs(seconds))
        .ok_or(Failure::Certificate)
}

struct Timer(ScheduledJobHandle);
impl Drop for Timer {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn wait(scheduler: &Scheduler, next: SystemTime) {
    let (sender, receiver) = oneshot::channel();
    let mut sender = Some(sender);
    if let Ok(handle) = scheduler.schedule_at(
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
        let _timer = Timer(handle);
        if receiver.await.is_ok() {
            return;
        }
    }
    // A refused wall-clock timer must not loop or discard the recorded deadline.
    tokio::time::sleep(ARM_RETRY_DELAY).await;
}
