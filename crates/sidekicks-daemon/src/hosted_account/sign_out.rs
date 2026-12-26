//! The key goes first, then the token moves to an outstanding revoke for its original issuer.

use std::sync::Arc;

use sidekicks_contracts::account::sign_in::{AccountDeleteRequest, AccountSignOutCause};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::machine::hosted_account::record_hosted_sign_out;
use tokio_util::sync::CancellationToken;

use super::oauth_client::RelayOAuthError;
use super::retry_waits::retry_wait;
use super::token_trade::{AccountError, KEY_ITEM, stored_refresh_token};
use super::{HostedSignIn, Session};

/// Whether the issuer still needs to receive a revoke after local credentials are removed.
pub(super) enum SignOut {
    Local,
    Deleted,
    Revoked(AccountSignOutCause),
}

impl HostedSignIn {
    /// Ends a waiting sign-in too. Sending a saved revoke does not hold the account lock.
    pub(crate) async fn sign_out(
        self: &Arc<Self>,
        cancellation: &CancellationToken,
    ) -> Result<(), HandlerError> {
        let mut session = self.session.lock().await;
        if cancellation.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let result = if session.signed_in() {
            self.clear_sign_in(&mut session, SignOut::Local).await
        } else {
            self.end_attempt(&mut session, None);
            self.flush_sign_out(&mut session).await
        };
        drop(session);
        self.revocations.send_pending().await;
        result.map_err(HandlerError::Internal)
    }

    /// Refuse a changed account or relay and keep the selected sign-in locked through deletion.
    pub(crate) async fn delete(
        self: &Arc<Self>,
        selected: &AccountDeleteRequest,
        cancellation: &CancellationToken,
    ) -> Result<(), HandlerError> {
        let mut session = self.session.lock().await;
        if cancellation.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let Some((issuer, user)) = session.record.as_ref().and_then(|record| {
            record
                .user
                .as_ref()
                .map(|user| (&record.relay_origin, user))
        }) else {
            return Err(DomainError::new(
                "This computer is signed out.",
                RefusalCode::AccountNotSignedIn,
            )
            .into());
        };
        if issuer != &selected.expected_relay_origin || user.user_id != selected.expected_user_id {
            return Err(DomainError::new(
                "The signed-in account changed · Check the account and try again",
                RefusalCode::AccountNotSignedIn,
            )
            .into());
        }
        let calls = self
            .signed_calls(&mut session)
            .await
            .map_err(call_failure)?;
        if cancellation.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        calls
            .delete_account()
            .await
            .map_err(|error| call_failure(Box::new(error)))?;
        // The issuer deleted every family. A local cleanup error cannot undo that decision.
        self.clear_sign_in(&mut session, SignOut::Deleted)
            .await
            .map_err(HandlerError::Internal)
    }

    /// Publish an issuer's final decision even when the local keychain is unavailable.
    pub(super) async fn clear_sign_in(
        self: &Arc<Self>,
        session: &mut Session,
        reason: SignOut,
    ) -> Result<(), AccountError> {
        let origin = session
            .origin()
            .ok_or("the signed-in account has no issuer")?;
        let keychain = self.services.keychain.as_ref();
        let revoke = if matches!(reason, SignOut::Local) {
            match &session.credentials {
                Some(credentials) => Some(credentials.refresh_token.clone()),
                None => stored_refresh_token(keychain).await?,
            }
        } else {
            // The issuer has already ended this family.
            None
        };
        let mut failure: Option<AccountError> = None;
        if let Err(error) = keychain.remove(KEY_ITEM).await {
            if matches!(reason, SignOut::Local) {
                return Err(Box::new(error));
            }
            // A refusal has ended the family even if its local items cannot be removed.
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "the revoked sign-in key could not be removed"
            );
            failure = Some(Box::new(error));
        }
        session.credentials = None;
        self.schedule(session, None);
        if let Err(error) = self.revocations.retire(origin, revoke).await {
            tracing::error!(
                error = error.as_ref() as &dyn std::error::Error,
                "the spent refresh token could not be removed"
            );
            failure = Some(error);
        }
        let record = session
            .record
            .as_mut()
            .expect("a signed-in account has a record");
        record.user = None;
        record.signed_out_cause = match reason {
            SignOut::Local | SignOut::Deleted => None,
            SignOut::Revoked(cause) => Some(cause),
        };
        session.retry = 0;
        session.has_unsaved_sign_out = true;
        self.state.send_replace(session.state(None));
        self.flush_sign_out(session).await?;
        failure.map_or(Ok(()), Err)
    }

    pub(super) async fn flush_sign_out(
        self: &Arc<Self>,
        session: &mut Session,
    ) -> Result<(), AccountError> {
        if !session.has_unsaved_sign_out {
            return Ok(());
        }
        let cause = session
            .record
            .as_ref()
            .and_then(|record| record.signed_out_cause);
        if let Err(error) = record_hosted_sign_out(&self.services.writer, cause).await {
            if !self.services.stop.is_cancelled() {
                let next = retry_wait(session.retry).map(|delay| self.services.clock.now() + delay);
                session.retry += 1;
                self.schedule(session, next);
            }
            return Err(Box::new(error));
        }
        session.has_unsaved_sign_out = false;
        session.retry = 0;
        self.schedule(session, None);
        Ok(())
    }

    /// Ends any pending attempt and includes an in-memory rotation that the store failed to save.
    pub(crate) async fn erase(self: Arc<Self>) {
        self.stop().await;
        let mut session = self.session.lock().await;
        let origin = session.origin();
        let token = session
            .credentials
            .take()
            .map(|credentials| credentials.refresh_token);
        drop(session);
        self.revocations.erase(origin, token).await;
    }
}

fn call_failure(error: AccountError) -> HandlerError {
    match error
        .downcast_ref::<RelayOAuthError>()
        .and_then(RelayOAuthError::refusal)
    {
        Some(refusal) => refusal.into(),
        None => HandlerError::Internal(error),
    }
}
