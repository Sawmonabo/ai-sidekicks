//! The daemon owns the one hosted sign-in, its credentials and the work due on its behalf.

use std::sync::Arc;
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
mod renewal;
mod retry_waits;
mod sign_out;
mod statements;
mod token_trade;

use self::attempt::Attempt;
use self::oauth_client::RelayOAuthClient;
use self::owed_revoke::Revocations;
use self::token_trade::Credentials;

pub(crate) use self::owed_revoke::revoke_before_erase;

/// Services used to verify a sign-in and keep it across restarts.
pub(crate) struct HostedSignInStart {
    /// The writer for the last verified name and signed-out state.
    pub(crate) writer: Arc<DatabaseWriter>,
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
    state: watch::Sender<AccountSignInState>,
    timer: ArmedInstant,
    revocations: Arc<Revocations>,
    finishing: TaskTracker,
}

struct Session {
    record: Option<HostedAccount>,
    attempt: Option<Attempt>,
    client: Option<Arc<RelayOAuthClient>>,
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

    fn state(&self, last_attempt: Option<AccountSignInLastAttempt>) -> AccountSignInState {
        let relay_origin = self.origin();
        match self.record.as_ref().and_then(|record| record.user.as_ref()) {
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
        }
    }
}

impl HostedSignIn {
    /// Restores the issuer and schedules the first renewal without holding up local startup.
    pub(crate) fn start(
        services: HostedSignInStart,
        record: Option<HostedAccount>,
    ) -> Result<Arc<Self>, PortRegistrationError> {
        let client = record
            .as_ref()
            .map(|record| client_for(&record.relay_origin, &services.clock));
        if let Some(client) = &client {
            RELAY_ADDRESS.register(RelayAddress::new(client.relay.clone()))?;
        }
        let mut session = Session {
            record,
            client,
            credentials: None,
            attempt: None,
            due: None,
            retry: 0,
            pending_sign_out: None,
            name_unsaved: false,
        };
        if session.signed_in() {
            session.due = Some(services.clock.now());
        }
        let due = session.due;
        let signed_out_origin = session.origin().filter(|_| !session.signed_in());
        let revocations = Revocations::new(&services, signed_out_origin);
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
            finishing: TaskTracker::new(),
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
        self.finishing.close();
        drop(session);
        self.finishing.wait().await;
    }

    /// Follows the public state of the current sign-in.
    pub(crate) fn subscribe(&self) -> watch::Receiver<AccountSignInState> {
        self.state.subscribe()
    }

    fn schedule(self: &Arc<Self>, session: &mut Session, next: Option<SystemTime>) {
        session.due = next;
        ArmedInstant::arm(self, next);
    }
}

fn client_for(origin: &SiteOrigin, clock: &Arc<dyn WallClock>) -> Arc<RelayOAuthClient> {
    let url = Url::parse(origin.as_str()).expect("a site origin is an absolute URL");
    Arc::new(RelayOAuthClient::new(url, Arc::clone(clock)))
}
