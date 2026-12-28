//! Read, export or rename the hosted identity selected at admission. Each signed
//! call keeps the verified user and issuer under the same session lock.

use std::sync::Arc;

use futures::future::BoxFuture;
use reqwest::StatusCode;
use sidekicks_contracts::account::methods::{
    AccountExport, AccountExportResponse, AccountNameUpdate, AccountNameUpdateRequest,
    AccountNameUpdateResponse, AccountRead, AccountReadResponse,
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
use super::oauth_client::{CALL_TIMEOUT, RelayOAuthClient, RelayOAuthError};
use super::passkeys::VerifiedPasskeys;
use super::sign_out::SignOut;
use super::statements::{TrustError, TrustSource, VerifiedTrust, verify_trust};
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

    /// Capture the account when the local export starts. Signed out means no
    /// hosted part. A later change of account or missing reply omits that part
    /// with a note, while leaving the rest of the export available.
    pub(crate) fn export_account(
        self: &Arc<Self>,
    ) -> Option<BoxFuture<'static, Option<AccountExportResponse>>> {
        let (origin, user_id) = self.selected_account().ok()?;
        let account = Arc::clone(self);
        Some(Box::pin(async move {
            let cancellation = account.services.stop.child_token();
            let _cancel_on_drop = cancellation.clone().drop_guard();
            // Stop waiting at the export deadline. As for a profile read, a
            // rotation already in progress must still finish saving its token.
            let finishing = account.finishing.clone();
            let read = finishing.spawn(async move {
                let mut session = cancellation
                    .run_until_cancelled(account.session.lock())
                    .await?;
                let (calls, _) = account
                    .verified_account(&mut session, &origin, user_id, &cancellation)
                    .await
                    .ok()?;
                let reply = cancellation
                    .run_until_cancelled(calls.call::<AccountExport>(&EmptyPayload {}))
                    .await?
                    .ok()?;
                (reply.account.user_id == user_id).then_some(reply)
            });
            match tokio::time::timeout(CALL_TIMEOUT, read).await {
                Ok(Ok(reply)) => reply,
                _ => None,
            }
        }))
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
        } = &state.account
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
        session.selected_client(origin, user_id)?;
        self.ensure_credentials(session).await.map_err(|error| {
            if matches!(
                &self.state.borrow().account,
                AccountSignInState::SignedOut { .. }
            ) {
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
        let retrying = pair.trust_due && session.retry != 0;
        pair.trust_due = true;
        let check = verify_trust(
            &self.services,
            origin,
            user_id,
            TrustSource::Account {
                calls: &pair.calls,
                opening: None,
                added: None,
            },
            VerifiedPasskeys::from_chain,
        );
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(HandlerError::Canceled),
            () = self.services.stop.cancelled() => return Err(HandlerError::Canceled),
            result = check => result,
        };
        let trust = match result {
            Ok(trust) => trust,
            Err(TrustError::Relay(error)) => return Err(call_failure(error)),
            Err(TrustError::Identity(IdentityKeyError::Lost | IdentityKeyError::Changed)) => {
                self.clear_sign_in(
                    session,
                    SignOut::Untrusted(AccountSignOutCause::MachineKeyChanged, None),
                )
                .await
                .map_err(HandlerError::Internal)?;
                return Err(not_signed_in());
            }
            Err(error) => return Err(HandlerError::Internal(Box::new(error))),
        };
        let Some(keys) = self.keep_trust(session, trust).await? else {
            return Err(not_signed_in());
        };
        session
            .credentials
            .as_mut()
            .expect("the verified grant is current")
            .trust_due = false;
        if retrying {
            self.renewed(session);
        }
        Ok(keys)
    }

    /// Commit the verified continuation under the same account lock. A machine removal
    /// and its local sign-out are one change and grant no access to the new view.
    pub(super) async fn keep_trust<T>(
        self: &Arc<Self>,
        session: &mut Session,
        trust: VerifiedTrust<T>,
    ) -> Result<Option<T>, HandlerError> {
        if let Some(cause) = trust.ended {
            self.clear_sign_in(session, SignOut::Untrusted(cause, Some(trust.suffix)))
                .await
                .map_err(HandlerError::Internal)?;
            return Ok(None);
        }
        let (origin, user_id) = self.selected_account()?;
        self.services
            .machines
            .extend_trust(&origin, user_id, trust.suffix)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        if let Some(grant) = &mut session.remote {
            grant.publish(trust.head, trust.peers, trust.links, trust.key_replacements);
        }
        Ok(Some(trust.view))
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

impl Session {
    /// Require the account captured before waiting for the lock, even for offline reads.
    pub(super) fn selected_client(
        &self,
        origin: &SiteOrigin,
        user_id: UserId,
    ) -> Result<&RelayOAuthClient, HandlerError> {
        let record = self.record.as_ref().ok_or_else(not_signed_in)?;
        let signed_in = record.user.as_ref().ok_or_else(not_signed_in)?;
        if &record.relay_origin != origin || signed_in.user_id != user_id {
            return Err(account_changed());
        }
        self.client.get().map(Arc::as_ref).ok_or_else(not_signed_in)
    }
}

/// Refuse an account operation after the selected sign-in has ended.
pub(super) fn not_signed_in() -> HandlerError {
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
