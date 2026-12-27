//! The local machine owner is permanent. A signed relay call only changes the
//! name of the current hosted identity and its local display copy.

use std::sync::Arc;

use reqwest::StatusCode;
use sidekicks_contracts::account::methods::{
    AccountNameUpdate, AccountNameUpdateRequest, AccountNameUpdateResponse, AccountRead,
    AccountReadResponse,
};
use sidekicks_contracts::account::sign_in::{AccountSignInState, AccountSignOutCause};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::id::UserId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::machine::hosted_account::record_hosted_name;
use sidekicks_store::machine::identity_key::IdentityKeyError;
use tokio_util::sync::CancellationToken;

use super::credential_provider::SignedCalls;
use super::oauth_client::RelayOAuthError;
use super::passkeys::VerifiedPasskeys;
use super::sign_out::SignOut;
use super::statements::{TrustError, verify_trust};
use super::token_trade::AccountError;
use super::{HostedSignIn, Session};

impl HostedSignIn {
    /// Read the account that was signed in before waiting for the lock. Refuse an
    /// interrupted call, a changed account or a relay that cannot confirm the user.
    pub(crate) async fn read_account(
        self: &Arc<Self>,
        cancellation: CancellationToken,
    ) -> Result<AccountReadResponse, HandlerError> {
        let (origin, user_id) = self.selected_account()?;
        let account = Arc::clone(self);
        // Query cancellation drops its handler. A token rotation that has already
        // started must still save the replacement before the session is released.
        self.finishing
            .spawn(async move {
                let mut session = cancellation
                    .run_until_cancelled(account.session.lock())
                    .await
                    .ok_or(HandlerError::Canceled)?;
                account
                    .refresh_account(&mut session, &origin, user_id, &cancellation)
                    .await
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }

    /// Rename the caller's own account. Refuse a changed identity, cancellation
    /// before dispatch or an unconfirmed change. Never repeat a submitted update.
    pub(crate) async fn rename(
        self: &Arc<Self>,
        request: AccountNameUpdateRequest,
        cancellation: &CancellationToken,
    ) -> Result<AccountNameUpdateResponse, HandlerError> {
        let (origin, user_id) = self.selected_account()?;
        let mut session = self.session.lock().await;
        let (calls, mut user) = self
            .verified_account(&mut session, &origin, user_id, cancellation)
            .await?;
        let receipt = calls
            .call::<AccountNameUpdate>(&request)
            .await
            .map_err(call_failure)?;
        user.display_name = request.display_name;
        self.publish_name(&mut session, &user).await;
        Ok(receipt)
    }

    /// Refresh the existing sign-in stream without a second subscription. Propagate
    /// cancellation, a changed identity or an unavailable relay.
    pub(super) async fn refresh_account(
        self: &Arc<Self>,
        session: &mut Session,
        origin: &SiteOrigin,
        user_id: UserId,
        cancellation: &CancellationToken,
    ) -> Result<AccountReadResponse, HandlerError> {
        let (_, user) = self
            .verified_account(session, origin, user_id, cancellation)
            .await?;
        self.publish_name(session, &user).await;
        Ok(user)
    }

    /// The user and issuer visible at admission. A request body never selects a rename target.
    pub(super) fn selected_account(&self) -> Result<(SiteOrigin, UserId), HandlerError> {
        let state = self.state.borrow();
        let AccountSignInState::SignedIn {
            relay_origin: Some(origin),
            user_id,
            ..
        } = &*state
        else {
            return Err(not_signed_in());
        };
        Ok((origin.clone(), *user_id))
    }

    /// Keep the session locked while checking the original selection against the
    /// actual grant and issuing the operation with the same credentials.
    pub(super) async fn verified_account<'session>(
        self: &Arc<Self>,
        session: &'session mut Session,
        origin: &SiteOrigin,
        user_id: UserId,
        cancellation: &CancellationToken,
    ) -> Result<(&'session SignedCalls, AccountReadResponse), HandlerError> {
        let user = self
            .verify_grant(session, origin, user_id, cancellation)
            .await?;
        let pair = session.credentials.as_ref().expect("the grant is current");
        if pair.trust_due {
            self.refresh_trust(session, origin, user_id, cancellation)
                .await?;
        }
        if cancellation.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let calls = &session
            .credentials
            .as_ref()
            .expect("the verified grant is current")
            .calls;
        Ok((calls, user))
    }

    /// Bind this operation to a signed user read under the same account lock.
    /// Refuse cancellation or a changed user before checking the statement chain.
    pub(super) async fn verify_grant(
        self: &Arc<Self>,
        session: &mut Session,
        origin: &SiteOrigin,
        user_id: UserId,
        cancellation: &CancellationToken,
    ) -> Result<AccountReadResponse, HandlerError> {
        if cancellation.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let record = session.record.as_ref().ok_or_else(not_signed_in)?;
        let signed_in = record.user.as_ref().ok_or_else(not_signed_in)?;
        if &record.relay_origin != origin || signed_in.user_id != user_id {
            return Err(account_changed());
        }
        self.ensure_credentials(session).await.map_err(|error| {
            if matches!(&*self.state.borrow(), AccountSignInState::SignedOut { .. }) {
                not_signed_in()
            } else {
                call_failure(error)
            }
        })?;
        let pair = session.credentials.as_ref().expect("the grant is current");
        if pair.calls.client.relay.origin().ascii_serialization() != origin.as_str() {
            return Err(account_changed());
        }
        let answer = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(HandlerError::Canceled),
            () = self.services.stop.cancelled() => return Err(HandlerError::Canceled),
            reply = pair.calls.call::<AccountRead>(&EmptyPayload {}) => reply,
        };
        let user = match answer {
            Ok(user) => user,
            Err(error) => {
                // A cached access token alone cannot establish family revocation.
                // Ask the renewal job once. Never retry the caller's mutation.
                if !pair.trust_due
                    && matches!(
                        error,
                        RelayOAuthError::UnexpectedStatus(StatusCode::UNAUTHORIZED)
                    )
                {
                    self.schedule(session, Some(self.services.clock.now()));
                }
                return Err(call_failure(error));
            }
        };
        if user.user_id != user_id {
            return Err(account_changed());
        }
        Ok(user)
    }

    /// After a trade the relay must continue this machine's own verified history.
    /// A failed read leaves this check due. Finish a queued append before releasing the lock.
    pub(super) async fn refresh_trust(
        self: &Arc<Self>,
        session: &mut Session,
        origin: &SiteOrigin,
        user_id: UserId,
        cancellation: &CancellationToken,
    ) -> Result<VerifiedPasskeys, HandlerError> {
        let pair = session.credentials.as_mut().expect("the grant is current");
        pair.trust_due = true;
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(HandlerError::Canceled),
            () = self.services.stop.cancelled() => return Err(HandlerError::Canceled),
            result = verify_trust(&self.services, &pair.calls, origin, user_id, None, None) => result,
        };
        let ended = match result {
            Ok(trust) => {
                self.services
                    .machines
                    .extend_trust(origin, user_id, trust.suffix)
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                let Some(cause) = trust.ended else {
                    pair.trust_due = false;
                    return Ok(trust.passkeys);
                };
                cause
            }
            Err(TrustError::Relay(error)) => return Err(call_failure(error)),
            Err(TrustError::Identity(IdentityKeyError::Lost | IdentityKeyError::Changed)) => {
                AccountSignOutCause::MachineKeyChanged
            }
            Err(error) => return Err(HandlerError::Internal(Box::new(error))),
        };
        self.clear_sign_in(session, SignOut::Untrusted(ended))
            .await
            .map_err(HandlerError::Internal)?;
        self.revocations.send_pending().await;
        Err(not_signed_in())
    }

    async fn publish_name(&self, session: &mut Session, user: &AccountReadResponse) {
        let record = session
            .record
            .as_mut()
            .expect("a verified sign-in holds its record");
        if record.user.as_ref() != Some(user) {
            record.user = Some(user.clone());
            session.name_unsaved = true;
            self.state.send_replace(session.state(None));
        }
        if session.name_unsaved {
            // A local cache fault must not turn an acknowledged rename into a
            // retry. A later read or renewal will try to save the latest name.
            let origin = session.origin().expect("a verified sign-in has an issuer");
            match record_hosted_name(&self.services.writer, &origin, user).await {
                Ok(()) => session.name_unsaved = false,
                Err(error) => tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "could not save the last verified account name"
                ),
            }
        }
    }
}

fn not_signed_in() -> HandlerError {
    DomainError::new(
        "This computer is signed out.",
        RefusalCode::AccountNotSignedIn,
    )
    .into()
}

fn account_changed() -> HandlerError {
    DomainError::new(
        "The signed-in account changed · Check the account and try again",
        RefusalCode::AccountNotSignedIn,
    )
    .into()
}

/// Map a relay refusal without copying the response or any credentials.
pub(super) fn call_failure(error: impl Into<AccountError>) -> HandlerError {
    let error = error.into();
    let relay = error.downcast_ref::<RelayOAuthError>();
    if matches!(
        relay,
        Some(RelayOAuthError::UnexpectedStatus(StatusCode::UNAUTHORIZED))
    ) {
        return DomainError::new(
            "The relay could not verify this sign-in",
            RefusalCode::AccountNotSignedIn,
        )
        .into();
    }
    match relay.and_then(RelayOAuthError::refusal) {
        Some(refusal) => refusal.into(),
        None => HandlerError::Internal(error),
    }
}
