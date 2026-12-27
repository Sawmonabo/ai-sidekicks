//! Local sign-out removes the key first and saves a revoke. An issuer decision goes to disk
//! before removing its dead grant so an interruption cannot lose account deletion.

use std::sync::Arc;

use sidekicks_contracts::account::sign_in::{AccountDeleteRequest, AccountSignOutCause};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::machine::hosted_account::record_hosted_sign_out;
use tokio_util::sync::CancellationToken;

use super::profile::call_failure;
use super::retry_waits::retry_wait;
use super::token_trade::{AccountError, KEY_ITEM, stored_refresh_token};
use super::{HostedSignIn, Session};

/// Whether the issuer still needs to receive a revoke after local credentials are removed.
#[derive(Clone, Copy)]
pub(super) enum SignOut {
    /// Sign out here and revoke the family when the issuer is reachable.
    Local,
    /// The current machine cannot use its retained identity.
    Untrusted(AccountSignOutCause),
    /// The issuer confirmed deletion here or reported it on renewal.
    Deleted(Option<AccountSignOutCause>),
    /// The issuer has already ended this grant.
    Revoked(Option<AccountSignOutCause>),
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
        let (calls, _) = self
            .verified_account(
                &mut session,
                &selected.expected_relay_origin,
                selected.expected_user_id,
                cancellation,
            )
            .await?;
        calls.delete_account().await.map_err(call_failure)?;
        // The issuer deleted every family. A local cleanup error cannot undo that decision.
        self.clear_sign_in(&mut session, SignOut::Deleted(None))
            .await
            .map_err(HandlerError::Internal)
    }

    /// Publish an issuer's final decision even when the local keychain is unavailable.
    pub(super) async fn clear_sign_in(
        self: &Arc<Self>,
        session: &mut Session,
        reason: SignOut,
    ) -> Result<(), AccountError> {
        let mut failure = None;
        if matches!(reason, SignOut::Local | SignOut::Untrusted(_)) {
            let origin = session
                .origin()
                .ok_or("the signed-in account has no issuer")?;
            let keychain = self.services.keychain.as_ref();
            let token = match &session.credentials {
                Some(credentials) => Some(credentials.refresh_token.clone()),
                None => stored_refresh_token(keychain).await?,
            };
            keychain.remove(KEY_ITEM).await?;
            failure = self.revocations.retire(origin, token).await.err();
        }
        session.credentials = None;
        self.schedule(session, None);
        let record = session
            .record
            .as_mut()
            .expect("a signed-in account has a record");
        record.user = None;
        record.signed_out_cause = match reason {
            SignOut::Local => None,
            SignOut::Untrusted(cause) => Some(cause),
            SignOut::Deleted(cause) | SignOut::Revoked(cause) => cause,
        };
        session.retry = 0;
        session.name_unsaved = false;
        session.pending_sign_out = Some(reason);
        self.state.send_replace(session.state(None));
        self.flush_sign_out(session).await?;
        failure.map_or(Ok(()), Err)
    }

    pub(super) async fn flush_sign_out(
        self: &Arc<Self>,
        session: &mut Session,
    ) -> Result<(), AccountError> {
        let Some(reason) = session.pending_sign_out else {
            return Ok(());
        };
        let cause = session
            .record
            .as_ref()
            .and_then(|record| record.signed_out_cause);
        if let Err(error) = record_hosted_sign_out(
            &self.services.writer,
            cause,
            matches!(reason, SignOut::Deleted(_)),
        )
        .await
        {
            if !self.services.stop.is_cancelled() {
                let next = retry_wait(session.retry).map(|delay| self.services.clock.now() + delay);
                session.retry += 1;
                self.schedule(session, next);
            }
            return Err(Box::new(error));
        }
        session.pending_sign_out = None;
        session.retry = 0;
        self.schedule(session, None);
        if matches!(reason, SignOut::Deleted(_) | SignOut::Revoked(_)) {
            let origin = session
                .origin()
                .expect("a signed-out record retains its issuer");
            let removed = self.services.keychain.remove(KEY_ITEM).await;
            let retired = self.revocations.retire(origin, None).await;
            removed?;
            retired?;
        }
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
