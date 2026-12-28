//! One TLS decision follows the selected HTTPS issuer through sign-in, renewal, socket
//! upgrades and deferred revocation. Only a first sign-in may learn a private relay's key.

use std::error::Error;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};

use rustls::ClientConfig;
use sidekicks_contracts::account::sign_in::{ACCOUNT_RELAY_UNREACHABLE, AccountSignInState};
use sidekicks_contracts::daemon::status::{DaemonHostedAccount, DaemonRelayStatus};
use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::relay::{
    RelayConnectionFailedDetails, RelayConnectionFailureReason, RelayHost, RelayPinRefusedPayload,
    SpkiPrefix,
};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::machine::hosted_account::replace_relay_pin;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use url::Url;

use super::oauth_client::CALL_TIMEOUT;
use super::{HostedSignIn, HostedSignInStart, RemoteGrant};

mod verify;

pub(super) struct RelayTls {
    policy: Mutex<Policy>,
    refused: watch::Sender<bool>,
    service: OnceLock<Recorder>,
}

enum Policy {
    FirstLink,
    Platform,
    Private(Sha256Hex),
}

struct Recorder {
    appender: Arc<SessionEventAppender>,
    finishing: TaskTracker,
}

impl RelayTls {
    fn new(policy: Policy) -> Arc<Self> {
        Arc::new(Self {
            policy: Mutex::new(policy),
            refused: watch::Sender::new(false),
            service: OnceLock::new(),
        })
    }

    pub(super) fn first_link() -> Arc<Self> {
        Self::new(Policy::FirstLink)
    }

    pub(super) fn known(pin: Option<Sha256Hex>) -> Arc<Self> {
        Self::new(pin.map_or(Policy::Platform, Policy::Private))
    }

    pub(super) fn link(&self, services: &HostedSignInStart, finishing: &TaskTracker) {
        self.service.get_or_init(|| Recorder {
            appender: Arc::clone(&services.appender),
            finishing: finishing.clone(),
        });
    }

    pub(super) fn pin(&self) -> Option<Sha256Hex> {
        match &*lock(&self.policy) {
            Policy::Private(key) => Some(key.clone()),
            Policy::Platform | Policy::FirstLink => None,
        }
    }

    pub(super) fn refused(&self) -> bool {
        *self.refused.borrow()
    }

    // The synchronous verifier reports the transition once. Only a linked client has a
    // recorder. A failed first attempt or a mistyped replacement never alters its state.
    fn record_refusal(&self, host: RelayHost, pin: &Sha256Hex, presented: &Sha256Hex) {
        let Some(service) = self.service.get() else {
            return;
        };
        let prefix = |key: &Sha256Hex| {
            SpkiPrefix::new(key.as_str()[..16].to_owned()).expect("the first eight digest bytes")
        };
        let event = SessionEvent::RelayPinRefused(RelayPinRefusedPayload {
            relay_host: host,
            pinned_spki_prefix: prefix(pin),
            presented_spki_prefix: prefix(presented),
        });
        let appender = Arc::clone(&service.appender);
        service.finishing.spawn(async move {
            let record = async {
                let draft =
                    SessionEventDraft::of_session(*DAEMON_SCOPE_SENTINEL_SESSION_ID, &event)?;
                appender
                    .append(draft, SessionEventLinkage::default())
                    .await?;
                Ok::<_, Box<dyn Error + Send + Sync>>(())
            };
            if let Err(error) = record.await {
                tracing::error!(
                    error = error.as_ref() as &dyn Error,
                    "the relay refusal could not be recorded"
                );
            }
        });
    }
}

impl HostedSignIn {
    /// Keep an active connection and its retry wait on the current issuer's decision.
    /// Every explicit replacement also retires a connection to the previous key.
    pub(crate) fn relay_refusal(&self, grant: &RemoteGrant) -> Option<watch::Receiver<bool>> {
        let reading = self.state.borrow();
        if grant.stop.is_cancelled() || !reading.remote.as_ref()?.same_scope(grant) {
            return None;
        }
        Some(reading.relay.as_ref()?.refused.subscribe())
    }

    /// Authenticate a socket only under the same current issuer as the registration.
    /// Refuse a replaced grant or a verifier that could not be prepared.
    pub(crate) async fn relay_tls(
        &self,
        grant: &RemoteGrant,
    ) -> Result<Arc<ClientConfig>, HandlerError> {
        let session = self.session.lock().await;
        grant.check(&session)?;
        let selected = &grant.identity.account;
        let client =
            session.selected_client(&selected.expected_relay_origin, selected.expected_user_id)?;
        client
            .tls
            .config(&client.relay)
            .map(Arc::new)
            .map_err(|error| HandlerError::Internal(Box::new(error)))
    }

    /// Project the account and relay from one selection without initiating any network work.
    pub(crate) fn status(&self) -> (DaemonHostedAccount, Option<DaemonRelayStatus>) {
        let reading = self.state.borrow();
        let account = match &reading.account {
            AccountSignInState::SignedIn { user_id, .. } => {
                DaemonHostedAccount::SignedIn { user_id: *user_id }
            }
            AccountSignInState::SignedOut { cause, .. } => {
                DaemonHostedAccount::SignedOut { cause: *cause }
            }
            AccountSignInState::SigningIn { .. } | AccountSignInState::Linking { .. } => {
                DaemonHostedAccount::SignedOut { cause: None }
            }
        };
        let relay = reading.relay.as_ref().map(|tls| DaemonRelayStatus {
            devices: reading
                .remote
                .as_ref()
                .map_or_else(Vec::new, RemoteGrant::relay_devices),
            pin_refused: tls.refused(),
            displaced: reading.remote.as_ref().is_some_and(RemoteGrant::displaced),
        });
        (account, relay)
    }

    /// Verify a pasted key with a fresh TLS handshake and no account credentials. A failed
    /// handshake, wrong key, changed selection or failed write leaves the linked pin intact.
    pub(crate) async fn repin(
        self: &Arc<Self>,
        replacement: Sha256Hex,
        cancellation: CancellationToken,
    ) -> Result<EmptyPayload, HandlerError> {
        let (relay, current) = {
            let session = self.session.lock().await;
            let client = session.client.get().ok_or_else(mismatch)?;
            (client.relay.clone(), client.tls.pin().ok_or_else(mismatch)?)
        };
        cancellation
            .run_until_cancelled(confirm_key(&relay, &replacement))
            .await
            .ok_or(HandlerError::Canceled)??;
        // Finish publishing a queued write even if its local requester disconnects.
        let account = Arc::clone(self);
        self.finishing
            .spawn(async move {
                let mut session = account.session.lock().await;
                if cancellation.is_cancelled() || account.services.stop.is_cancelled() {
                    return Err(HandlerError::Canceled);
                }
                let client = session.client.get().cloned().ok_or_else(mismatch)?;
                let record = session.record.as_mut().ok_or_else(mismatch)?;
                if client.relay != relay || record.relay_spki.as_ref() != Some(&current) {
                    return Err(mismatch().into());
                }
                replace_relay_pin(
                    &account.services.writer,
                    &record.relay_origin,
                    &current,
                    &replacement,
                )
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                record.relay_spki = Some(replacement.clone());
                let mut policy = lock(&client.tls.policy);
                client.pool.release();
                *policy = Policy::Private(replacement);
                client.tls.refused.send_replace(false);
                Ok(EmptyPayload {})
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }
}

fn mismatch() -> DomainError {
    DomainError::new(
        "The key does not match the relay.",
        RefusalCode::RelaySpkiMismatch,
    )
}

/// Establish the TLS session to this exact endpoint, with no application data. The caller
/// supplies the issuer's verifier and bounds the entire operation including DNS and TCP.
pub(crate) async fn connect_relay(
    tls: Arc<ClientConfig>,
    endpoint: &Url,
) -> io::Result<TlsStream<TcpStream>> {
    let name = verify::server_name(endpoint).map_err(io::Error::other)?;
    let port = endpoint.port_or_known_default().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "the relay address has no port")
    })?;
    let stream = TcpStream::connect((name.to_str().as_ref(), port)).await?;
    stream.set_nodelay(true)?;
    TlsConnector::from(tls).connect(name, stream).await
}

async fn confirm_key(url: &Url, replacement: &Sha256Hex) -> Result<(), HandlerError> {
    let tls = RelayTls::known(Some(replacement.clone()));
    let config = tls
        .config(url)
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    let connect = connect_relay(Arc::new(config), url);
    let connection_failed = |reason| {
        DomainError::new(
            ACCOUNT_RELAY_UNREACHABLE,
            RefusalCode::RelayConnectionFailed,
        )
        .with_detail(RelayConnectionFailedDetails { reason })
    };
    let refusal = match timeout(CALL_TIMEOUT, connect).await {
        Ok(Ok(_)) => return Ok(()),
        Ok(Err(error)) => {
            let refusal = if tls.refused() {
                mismatch()
            } else {
                connection_failed(RelayConnectionFailureReason::Unreachable)
            };
            // DNS and TLS errors can name the endpoint. Keep just the I/O kind.
            refusal.with_source(io::Error::from(error.kind()))
        }
        Err(error) => connection_failed(RelayConnectionFailureReason::TimedOut).with_source(error),
    };
    Err(refusal.into())
}
