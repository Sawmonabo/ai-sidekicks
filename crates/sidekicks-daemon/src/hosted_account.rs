//! The daemon owns the one hosted sign-in, its credentials and the work due on its behalf.

use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use sidekicks_contracts::account::sign_in::{AccountSignInLastAttempt, AccountSignInState};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_mcp::sign_in::registration::{RELAY_ADDRESS, RelayAddress};
use sidekicks_platforms::WallClock;
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::armed_instant::ArmedInstant;
use sidekicks_store::credential_store::SecretKeychain;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::machine::hosted_account::HostedAccount;
use sidekicks_store::machine::identity_key::MachineIdentity;
use sidekicks_store::machine::registry::MachineRegistry;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use url::Url;

mod attempt;
mod callback_owner;
mod credential_provider;
mod devices;
mod oauth_client;
mod owed_revoke;
mod passkeys;
mod profile;
mod relay_tls;
mod remote;
mod renewal;
mod retry_waits;
mod sign_out;
mod statements;
mod token_trade;

use self::attempt::Attempt;
use self::oauth_client::RelayOAuthClient;
use self::owed_revoke::Revocations;
use self::relay_tls::RelayTls;
use self::token_trade::Credentials;

pub(crate) use self::owed_revoke::revoke_before_erase;
pub(crate) use self::relay_tls::connect_relay;
pub(crate) use self::remote::{DeviceFollower, PortCertificate, RemoteGrant};

/// Services used to verify a sign-in and keep it across restarts.
pub(crate) struct HostedSignInStart {
    /// The writer for the last verified name and signed-out state.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// Records a refused relay key on the service session.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// Clears this issuer's exact machine receipts after account deletion or removal.
    pub(crate) remote_cleanup: crate::remote::lifecycle::RemoteCleanup,
    /// The registrations and owner used for local policy.
    pub(crate) machines: Arc<MachineRegistry>,
    /// The keys this installation presents and signs with.
    pub(crate) identity: Arc<MachineIdentity>,
    /// The hosted sign-in's own credential store items.
    pub(crate) keychain: Arc<dyn SecretKeychain>,
    /// The same clock that fires renewal and expiration.
    pub(crate) clock: Arc<dyn WallClock>,
    /// The service version included in the authorization request.
    pub(crate) version: ReleaseVersion,
    /// The service scheduler for one-shot jobs.
    pub(crate) scheduler: Arc<Scheduler>,
    /// Canceled at erase or when the service stops.
    pub(crate) stop: CancellationToken,
}

/// One lock serializes changes of account and trades of the current refresh token.
/// A code grant runs outside it so the person can still cancel during redemption.
pub(crate) struct HostedSignIn {
    services: HostedSignInStart,
    session: Mutex<Session>,
    // Serializes a partial write's cleanup with the next attempt's save, never with Cancel.
    saving: Arc<Mutex<()>>,
    state: watch::Sender<PublishedAccount>,
    timer: ArmedInstant,
    revocations: Arc<Revocations>,
    finishing: TaskTracker,
}

/// One coherent reading, including the transport handles for the same account. Only the
/// sign-in state crosses the subscription boundary.
#[derive(Clone)]
pub(crate) struct PublishedAccount {
    /// The subscription value visible to the local client.
    pub(crate) account: AccountSignInState,
    relay: Option<Arc<RelayTls>>,
    remote: Option<RemoteGrant>,
}

// A successful first link fixes this client for the installation, even across sign-out.
type LinkedRelay = Arc<OnceLock<Arc<RelayOAuthClient>>>;

struct Session {
    remote: Option<RemoteGrant>,
    record: Option<HostedAccount>,
    attempt: Option<Attempt>,
    client: LinkedRelay,
    credentials: Option<Credentials>,
    due: Option<SystemTime>,
    retry: usize,
    pending_sign_out: Option<sign_out::PendingSignOut>,
    name_unsaved: bool,
}

impl Session {
    fn origin(&self) -> Option<SiteOrigin> {
        self.record
            .as_ref()
            .map(|record| record.relay_origin.clone())
    }

    fn signed_in(&self) -> bool {
        self.record
            .as_ref()
            .is_some_and(|record| record.user.is_some())
    }

    fn sign_out_due(&self) -> bool {
        self.pending_sign_out.is_some()
            || self
                .record
                .as_ref()
                .is_some_and(|record| record.remote_cleanup_user.is_some())
    }

    fn state(&self, last_attempt: Option<AccountSignInLastAttempt>) -> PublishedAccount {
        let relay_origin = self.origin();
        let account = match self.record.as_ref().and_then(|record| record.user.as_ref()) {
            Some(user) => AccountSignInState::SignedIn {
                relay_origin,
                user_id: user.user_id,
                display_name: user.display_name.clone(),
            },
            None => AccountSignInState::SignedOut {
                relay_origin,
                cause: self
                    .record
                    .as_ref()
                    .and_then(|record| record.signed_out_cause),
                last_attempt,
            },
        };
        self.published(account)
    }

    fn published(&self, account: AccountSignInState) -> PublishedAccount {
        PublishedAccount {
            account,
            relay: self.client.get().map(|client| Arc::clone(&client.tls)),
            remote: self.remote.clone(),
        }
    }
}

impl HostedSignIn {
    /// Restores the issuer and schedules the first renewal without holding up local startup.
    pub(crate) fn start(
        services: HostedSignInStart,
        record: Option<HostedAccount>,
    ) -> Result<Arc<Self>, PortRegistrationError> {
        let finishing = TaskTracker::new();
        let client = LinkedRelay::default();
        if let Some(record) = &record {
            let tls = RelayTls::known(record.relay_spki.clone());
            tls.link(&services, &finishing);
            let issuer =
                client.get_or_init(|| client_for(&record.relay_origin, &services.clock, tls));
            RELAY_ADDRESS.register(RelayAddress::new(issuer.relay.clone()))?;
        }
        let mut session = Session {
            remote: record
                .as_ref()
                .and_then(|record| RemoteGrant::new(&services, record)),
            record,
            client,
            credentials: None,
            attempt: None,
            due: None,
            retry: 0,
            pending_sign_out: None,
            name_unsaved: false,
        };
        if session.signed_in() || session.sign_out_due() {
            session.due = Some(services.clock.now());
        }
        let due = session.due;
        let signed_out_origin = session.origin().filter(|_| !session.signed_in());
        let revocations =
            Revocations::new(&services, Arc::clone(&session.client), signed_out_origin);
        let service = Arc::new(Self {
            state: watch::Sender::new(session.state(None)),
            session: Mutex::new(session),
            saving: Arc::default(),
            timer: ArmedInstant::new(
                Arc::clone(&services.scheduler),
                "account sign-in",
                "account sign-in retry",
            ),
            revocations,
            finishing,
            services,
        });
        ArmedInstant::arm(&service, due);
        let owed = Arc::clone(&service.revocations);
        service
            .finishing
            .spawn(async move { owed.send_pending().await });
        Ok(service)
    }

    /// Ends the attempt and waits for grants, credential cleanup and revocations before shutdown.
    pub(crate) async fn stop(self: &Arc<Self>) {
        self.services.stop.cancel();
        let mut session = self.session.lock().await;
        if session.attempt.is_some() {
            self.end_attempt(&mut session, None);
        } else {
            self.schedule(&mut session, None);
        }
        if let Err(error) = self.flush_sign_out(&mut session).await {
            tracing::error!(
                error = error.as_ref() as &dyn std::error::Error,
                "the sign-out could not be saved at shutdown"
            );
        }
        let remote = session.remote.take().map(RemoteGrant::end);
        self.finishing.close();
        drop(session);
        if let Some(resources) = remote {
            resources.wait().await;
        }
        self.finishing.wait().await;
    }

    /// Follows the public state of the current sign-in.
    pub(crate) fn subscribe(&self) -> watch::Receiver<PublishedAccount> {
        self.state.subscribe()
    }

    fn schedule(self: &Arc<Self>, session: &mut Session, next: Option<SystemTime>) {
        session.due = next;
        ArmedInstant::arm(self, next);
    }
}

fn client_for(
    origin: &SiteOrigin,
    clock: &Arc<dyn WallClock>,
    tls: Arc<RelayTls>,
) -> Arc<RelayOAuthClient> {
    let url = Url::parse(origin.as_str()).expect("a site origin is an absolute URL");
    Arc::new(RelayOAuthClient::new(url, Arc::clone(clock), tls))
}
