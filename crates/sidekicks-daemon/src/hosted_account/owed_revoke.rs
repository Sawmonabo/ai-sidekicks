//! A revoke can outlive a sign-in. Its own issuer travels with the one token it can invalidate.

use std::error::Error;
use std::sync::Arc;
use std::time::SystemTime;

use futures::future::{BoxFuture, join_all};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::webauthn::ceremony::RefreshToken;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::WallClock;
use sidekicks_std::scheduler::armed_instant::{ArmedInstant, InstantJob};
use sidekicks_store::credential_store::SecretKeychain;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::oauth_client::{CALL_TIMEOUT, RelayOAuthClient};
use super::retry_waits::retry_wait;
use super::token_trade::{AccountError, TOKEN_ITEM, stored_refresh_token};
use super::{HostedSignInStart, client_for};

const PREFIX: &str = "owed-revoke-";
const CAPACITY: usize = 16;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OwedRevoke {
    relay_origin: SiteOrigin,
    refresh_token: RefreshToken,
}

#[derive(Default)]
struct Pending {
    due: Option<SystemTime>,
    retry: usize,
    original: Option<OriginalToken>,
}

/// What must happen to the original credential slot before accepting a new grant.
pub(super) enum OriginalToken {
    // After a restart the original item must be read from the keychain.
    Transfer {
        origin: SiteOrigin,
        token: Option<RefreshToken>,
    },
    // The issuer ended the family or the revoke has its own item. Retry only the removal.
    Remove,
}

pub(super) struct Revocations {
    keychain: Arc<dyn SecretKeychain>,
    clock: Arc<dyn WallClock>,
    pending: Mutex<Pending>,
    timer: ArmedInstant,
    stop: CancellationToken,
}

impl Revocations {
    pub(super) fn new(
        services: &HostedSignInStart,
        signed_out_origin: Option<SiteOrigin>,
    ) -> Arc<Self> {
        Arc::new(Self {
            keychain: Arc::clone(&services.keychain),
            clock: Arc::clone(&services.clock),
            pending: Mutex::new(Pending {
                original: signed_out_origin.map(|origin| OriginalToken::Transfer {
                    origin,
                    token: None,
                }),
                ..Pending::default()
            }),
            timer: ArmedInstant::new(
                Arc::clone(&services.scheduler),
                "account revoke",
                "account revoke retry",
            ),
            stop: services.stop.clone(),
        })
    }

    /// Moves a live token to its own revoke item before freeing the credential slot.
    /// An issuer-confirmed sign-out only needs to remove the old item.
    pub(super) async fn retire(
        self: &Arc<Self>,
        original: OriginalToken,
    ) -> Result<(), AccountError> {
        let mut pending = self.pending.lock().await;
        pending.retry = 0;
        if let OriginalToken::Transfer { origin, token } = &original {
            // A removal can arrive before the first token read. Keep the same
            // obligation as a restart so a failed read cannot lose its issuer.
            let kept = if let Some(token) = token {
                match self.keep(origin, token).await {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(
                            error = error.as_ref() as &dyn Error,
                            "the revoke still needs the original token"
                        );
                        false
                    }
                }
            } else {
                false
            };
            if !kept {
                pending.original = Some(original);
                self.schedule(&mut pending, true);
                return Ok(());
            }
        }
        pending.original = Some(OriginalToken::Remove);
        let result = self.recover_original(&mut pending).await;
        if result.is_err() {
            self.schedule(&mut pending, true);
        }
        result
    }

    async fn keep(&self, origin: &SiteOrigin, token: &RefreshToken) -> Result<(), AccountError> {
        let keychain = self.keychain.as_ref();
        let accounts = names(keychain).await?;
        for account in accounts
            .iter()
            .take(accounts.len().saturating_sub(CAPACITY - 1))
        {
            keychain.remove(account).await?;
            tracing::error!(
                "the oldest unfulfilled account revoke was dropped at the storage limit"
            );
        }
        let item = OwedRevoke {
            relay_origin: origin.clone(),
            refresh_token: token.clone(),
        };
        let value = SecretString::from(serde_json::to_string(&item)?);
        keychain
            .write_verified(&format!("{PREFIX}{}", mint_uuid_v7()), &value)
            .await?;
        Ok(())
    }

    // Recover an interrupted sign-out before a new grant can overwrite its token.
    async fn recover_original(&self, pending: &mut Pending) -> Result<(), AccountError> {
        let keychain = self.keychain.as_ref();
        if let Some(OriginalToken::Transfer { origin, token }) = &pending.original {
            let token = match token {
                Some(token) => Some(token.clone()),
                None => stored_refresh_token(keychain).await?,
            };
            let Some(token) = token else {
                pending.original = None;
                return Ok(());
            };
            // The original slot is itself durable. A retry must not create a second item
            // or depend on listing unrelated credentials. Repeating a revoke is harmless.
            client_for(origin, &self.clock).revoke(&token).await?;
            pending.original = Some(OriginalToken::Remove);
        }
        if matches!(pending.original, Some(OriginalToken::Remove)) {
            keychain.remove(TOKEN_ITEM).await?;
            pending.original = None;
        }
        Ok(())
    }

    pub(super) async fn revoke_failed_grant(
        self: &Arc<Self>,
        origin: &SiteOrigin,
        client: &RelayOAuthClient,
        token: &RefreshToken,
    ) {
        if let Err(error) = client.revoke(token).await {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "a canceled or failed sign-in still needs revocation"
            );
            let mut pending = self.pending.lock().await;
            if let Err(error) = self.keep(origin, token).await {
                tracing::error!(
                    error = error.as_ref() as &dyn std::error::Error,
                    "the revoke could not be kept for a retry"
                );
                return;
            }
            pending.retry = 0;
            self.schedule(&mut pending, true);
        }
    }

    /// Whether the live token slot is safe for the next grant.
    pub(super) async fn send_pending(self: &Arc<Self>) -> bool {
        let mut pending = self.pending.lock().await;
        pending.retry = 0;
        self.send(&mut pending).await;
        pending.original.is_none()
    }

    async fn send(self: &Arc<Self>, pending: &mut Pending) {
        if self.stop.is_cancelled() {
            return;
        }
        if let Err(error) = self.recover_original(pending).await {
            tracing::warn!(
                error = error.as_ref() as &dyn Error,
                "the original token is still owed a revoke"
            );
        }
        let keychain = self.keychain.as_ref();
        let retry = match names(keychain).await {
            Err(error) => {
                tracing::error!(
                    error = error.as_ref() as &dyn std::error::Error,
                    "outstanding account revokes could not be read"
                );
                true
            }
            Ok(accounts) => {
                let sent = join_all(accounts.iter().take(CAPACITY).map(|account| async move {
                    send_owed(keychain, &self.clock, account).await?;
                    keychain.remove(account).await?;
                    Ok::<_, AccountError>(())
                }))
                .await;
                let mut failed = false;
                for result in sent {
                    if let Err(error) = result {
                        tracing::warn!(
                            error = error.as_ref() as &dyn std::error::Error,
                            "a sign-in revoke remains outstanding"
                        );
                        failed = true;
                    }
                }
                failed
            }
        };
        let retry = retry || pending.original.is_some();
        self.schedule(pending, retry);
    }

    fn schedule(self: &Arc<Self>, pending: &mut Pending, retry: bool) {
        pending.due = if retry {
            let wait = retry_wait(pending.retry);
            pending.retry += 1;
            wait.map(|wait| self.clock.now() + wait)
        } else {
            None
        };
        ArmedInstant::arm(self, pending.due);
    }

    pub(super) async fn erase(
        self: &Arc<Self>,
        origin: Option<SiteOrigin>,
        live: Option<RefreshToken>,
    ) {
        let mut pending = self.pending.lock().await;
        self.schedule(&mut pending, false);
        let live = live.or_else(|| match pending.original.take() {
            Some(OriginalToken::Transfer { token, .. }) => token,
            Some(OriginalToken::Remove) | None => None,
        });
        revoke_before_erase(self.keychain.as_ref(), &self.clock, origin, live).await;
    }
}

impl InstantJob for Revocations {
    fn armed_instant(&self) -> &ArmedInstant {
        &self.timer
    }

    fn fire(
        self: Arc<Self>,
        instant: SystemTime,
    ) -> BoxFuture<'static, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let mut pending = self.pending.lock().await;
            if pending.due == Some(instant) {
                self.send(&mut pending).await;
            }
            Ok(())
        })
    }

    fn rearm(self: Arc<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let pending = self.pending.lock().await;
            ArmedInstant::arm(&self, pending.due);
        })
    }
}

async fn names(keychain: &dyn SecretKeychain) -> Result<Vec<String>, AccountError> {
    let mut accounts = keychain.accounts().await?;
    accounts.retain(|account| account.starts_with(PREFIX));
    // The names end in time-ordered UUIDs.
    accounts.sort_unstable();
    Ok(accounts)
}

async fn send_owed(
    keychain: &dyn SecretKeychain,
    clock: &Arc<dyn WallClock>,
    name: &str,
) -> Result<(), AccountError> {
    let item = keychain
        .read(name)
        .await?
        .ok_or("the outstanding revoke is missing")?;
    let revoke: OwedRevoke = serde_json::from_str(item.expose_secret())
        .map_err(|_error| "the outstanding revoke is invalid")?;
    if !revoke.relay_origin.as_str().starts_with("https://") {
        return Err("the outstanding revoke has no secure issuer".into());
    }
    client_for(&revoke.relay_origin, clock)
        .revoke(&revoke.refresh_token)
        .await?;
    Ok(())
}

/// Attempts the live and all outstanding revokes together inside the erase's single deadline.
/// The erase still removes the signing key if an issuer cannot be reached.
pub(crate) async fn revoke_before_erase(
    keychain: &dyn SecretKeychain,
    clock: &Arc<dyn WallClock>,
    origin: Option<SiteOrigin>,
    live: Option<RefreshToken>,
) {
    let send_live = async {
        let Some(origin) = origin else { return };
        let token = match live {
            Some(token) => token,
            None => match stored_refresh_token(keychain).await {
                Ok(Some(token)) => token,
                Ok(None) => return,
                Err(error) => {
                    tracing::error!(
                        error = error.as_ref() as &dyn Error,
                        "the live sign-in could not be read at erase"
                    );
                    return;
                }
            },
        };
        if let Err(error) = client_for(&origin, clock).revoke(&token).await {
            tracing::warn!(
                error = &error as &dyn Error,
                "the relay could not revoke the live sign-in at erase"
            );
        }
    };
    let send_outstanding = async {
        let accounts = match names(keychain).await {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::error!(
                    error = error.as_ref() as &dyn Error,
                    "the outstanding revokes could not be listed at erase"
                );
                return;
            }
        };
        join_all(
            accounts
                .into_iter()
                .take(CAPACITY)
                .map(|account| async move {
                    if let Err(error) = send_owed(keychain, clock, &account).await {
                        tracing::warn!(
                            error = error.as_ref() as &dyn Error,
                            "an outstanding revoke could not be sent at erase"
                        );
                    }
                }),
        )
        .await;
    };
    let send = async { tokio::join!(send_live, send_outstanding) };
    if tokio::time::timeout(CALL_TIMEOUT, send).await.is_err() {
        tracing::warn!("account revocation timed out at erase");
    }
}
