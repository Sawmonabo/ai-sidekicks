//! The refresh token rotates under the account lock. An access token never goes to disk.

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::account::oauth::{
    OAuthClientId, OAuthErrorCode, OAuthErrorDescription, OAuthRefreshTokenGrant,
    OAuthRefreshTokenRequest, OAuthRefreshTokenResponse,
};
use sidekicks_contracts::account::sign_in::AccountSignOutCause;
use sidekicks_contracts::webauthn::ceremony::RefreshToken;
use sidekicks_mcp::oauth::dpop_proof::DpopKey;
use sidekicks_store::credential_store::SecretKeychain;
use sidekicks_store::credential_store::seed_item::{Seed, encode_seed, item_seed};

use super::credential_provider::SignedCalls;
use super::oauth_client::RelayOAuthError;
use super::retry_waits::retry_wait;
use super::sign_out::SignOut;
use super::{HostedSignIn, Session};

pub(super) const KEY_ITEM: &str = "dpop-key";
pub(super) const TOKEN_ITEM: &str = "refresh-token";
const RENEW_AFTER: Duration = Duration::from_hours(7 * 24);

pub(super) type AccountError = Box<dyn Error + Send + Sync>;

/// The current family, including a rotated token that a failed store write could not keep.
pub(super) struct Credentials {
    pub(super) key: Arc<DpopKey>,
    pub(super) refresh_token: RefreshToken,
    pub(super) needs_write: bool,
    /// Recheck the retained history after rotation before using this grant for account changes.
    pub(super) trust_due: bool,
    pub(super) calls: SignedCalls,
    pub(super) expires_at: SystemTime,
}

impl Credentials {
    pub(super) async fn store(&self, keychain: &dyn SecretKeychain) -> Result<(), AccountError> {
        let key = Seed::new(self.key.to_scalar());
        keychain
            .write_verified(KEY_ITEM, &encode_seed(&key))
            .await?;
        write_refresh_token(keychain, &self.refresh_token).await?;
        Ok(())
    }
}

pub(super) async fn stored_refresh_token(
    keychain: &dyn SecretKeychain,
) -> Result<Option<RefreshToken>, AccountError> {
    let Some(item) = keychain.read(TOKEN_ITEM).await? else {
        return Ok(None);
    };
    let token = RefreshToken::new(item.expose_secret().to_owned());
    if token.is_none() {
        tracing::error!("the saved refresh token is invalid");
    }
    Ok(token)
}

async fn write_refresh_token(
    keychain: &dyn SecretKeychain,
    token: &RefreshToken,
) -> Result<(), AccountError> {
    keychain
        .write_verified(TOKEN_ITEM, &SecretString::from(token.as_str().to_owned()))
        .await?;
    Ok(())
}

impl HostedSignIn {
    pub(super) fn renewed(self: &Arc<Self>, session: &mut Session) {
        session.retry = 0;
        self.schedule(session, Some(self.services.clock.now() + RENEW_AFTER));
    }

    pub(super) async fn trade(self: &Arc<Self>, session: &mut Session) -> Result<(), AccountError> {
        // After a failed write the issuer has already rotated. Retry just the local write.
        let result = if session
            .credentials
            .as_ref()
            .is_some_and(|pair| pair.needs_write)
        {
            self.save_rotation(session).await
        } else {
            self.refresh(session).await
        };
        if let Err(error) = &result {
            if let Some(decision) = error
                .downcast_ref::<RelayOAuthError>()
                .and_then(issuer_sign_out)
            {
                self.clear_sign_in(session, decision).await?;
            } else if session.signed_in() {
                self.retry_renewal(session);
            }
        }
        result
    }

    /// Retry the outstanding part of renewal on the same bounded schedule.
    pub(super) fn retry_renewal(self: &Arc<Self>, session: &mut Session) {
        let delay = if let Some(delay) = retry_wait(session.retry) {
            session.retry += 1;
            delay
        } else {
            session.retry = 0;
            RENEW_AFTER
        };
        self.schedule(session, Some(self.services.clock.now() + delay));
    }

    async fn refresh(self: &Arc<Self>, session: &mut Session) -> Result<(), AccountError> {
        let client = session.client.get().ok_or("no account is signed in")?;
        let keychain = self.services.keychain.as_ref();
        let (key, refresh_token) = if let Some(credentials) = &session.credentials {
            (
                Arc::clone(&credentials.key),
                credentials.refresh_token.clone(),
            )
        } else {
            let key = keychain
                .read(KEY_ITEM)
                .await?
                .as_ref()
                .and_then(item_seed)
                .and_then(|seed| DpopKey::from_scalar(&seed).ok());
            let token = stored_refresh_token(keychain).await?;
            let (Some(key), Some(token)) = (key, token) else {
                // An interrupted sign-out may have removed only the key.
                self.clear_sign_in(session, SignOut::Local(None)).await?;
                let owed = Arc::clone(&self.revocations);
                self.finishing
                    .spawn(async move { owed.send_pending().await });
                return Err("the saved sign-in is incomplete".into());
            };
            (Arc::new(key), token)
        };
        let request = OAuthRefreshTokenRequest {
            grant_type: OAuthRefreshTokenGrant::Value,
            refresh_token,
            client_id: OAuthClientId::Value,
        };
        let started = self.services.clock.now();
        // A missed reply may have rotated the family. The overlap admits one immediate repeat.
        let reply = match client.refresh(&key, &request).await {
            Err(RelayOAuthError::ConnectionFailed(_)) => client.refresh(&key, &request).await?,
            result => result?,
        };
        let OAuthRefreshTokenResponse {
            refresh_token,
            access_token,
            expires_in,
            ..
        } = reply;
        let calls = SignedCalls::new(client, &key, access_token);
        session.credentials = Some(Credentials {
            key,
            calls,
            refresh_token,
            needs_write: true,
            trust_due: true,
            expires_at: started + Duration::from_secs(u64::from(expires_in)),
        });
        session.retry = 0;
        self.save_rotation(session).await
    }

    async fn save_rotation(self: &Arc<Self>, session: &mut Session) -> Result<(), AccountError> {
        let pair = session
            .credentials
            .as_mut()
            .expect("a rotation has an in-memory token");
        let keychain = self.services.keychain.as_ref();
        if let Err(error) = write_refresh_token(keychain, &pair.refresh_token).await {
            // A failed verification can mean the write succeeded. Only discard a known stale item.
            match stored_refresh_token(keychain).await {
                Ok(Some(saved)) if saved == pair.refresh_token => {}
                Ok(saved) => {
                    if saved.is_some()
                        && let Err(remove_error) = keychain.remove(TOKEN_ITEM).await
                    {
                        tracing::error!(
                            error = &remove_error as &dyn Error,
                            "the spent refresh token could not be removed"
                        );
                    }
                    return Err(error);
                }
                Err(read_error) => {
                    tracing::error!(
                        error = read_error.as_ref() as &dyn Error,
                        "the rotated token could not be confirmed"
                    );
                    return Err(error);
                }
            }
        }
        pair.needs_write = false;
        self.renewed(session);
        Ok(())
    }

    /// Finish any unconfirmed rotation before selecting an access token. Only a
    /// successful trade can replace the current credentials.
    pub(super) async fn ensure_credentials(
        self: &Arc<Self>,
        session: &mut Session,
    ) -> Result<(), AccountError> {
        if !session.signed_in() {
            return Err("no account is signed in".into());
        }
        if session
            .credentials
            .as_ref()
            .is_some_and(|pair| pair.needs_write)
        {
            self.trade(session).await?;
        }
        if session
            .credentials
            .as_ref()
            .is_none_or(|credentials| credentials.expires_at <= self.services.clock.now())
        {
            self.trade(session).await?;
        }
        Ok(())
    }
}

// Called under the same session lock that issued the refresh. An invalid grant
// without a description includes a completed sign-out. Do not invent a cause.
fn issuer_sign_out(error: &RelayOAuthError) -> Option<SignOut> {
    let RelayOAuthError::Refused {
        error: OAuthErrorCode::InvalidGrant,
        description,
    } = error
    else {
        return None;
    };
    let cause = match description {
        Some(OAuthErrorDescription::ReusedSignIn) => Some(AccountSignOutCause::ReusedSignIn),
        Some(OAuthErrorDescription::UnusedSignIn) => Some(AccountSignOutCause::UnusedSignIn),
        Some(OAuthErrorDescription::MachineRemoved) => Some(AccountSignOutCause::MachineRemoved),
        Some(OAuthErrorDescription::AccountDeleted) => {
            return Some(SignOut::Deleted(Some(AccountSignOutCause::MachineRemoved)));
        }
        Some(OAuthErrorDescription::MachineKeyChanged) => {
            Some(AccountSignOutCause::MachineKeyChanged)
        }
        Some(OAuthErrorDescription::ClockSkewed | OAuthErrorDescription::Declined) => return None,
        // An enrolled device is distinct from this machine. End the invalid grant
        // without attributing a machine removal to it.
        Some(OAuthErrorDescription::DeviceRevoked) | None => None,
    };
    Some(SignOut::Revoked(cause))
}
