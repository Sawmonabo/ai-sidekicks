//! Local sign-out removes the key first and saves a revoke. An issuer decision goes to disk
//! before removing its dead grant so an interruption cannot lose account deletion.

use std::sync::Arc;

use sidekicks_contracts::account::sign_in::{AccountSelection, AccountSignOutCause};
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::webauthn::ceremony::RefreshToken;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::machine::hosted_account::record_hosted_sign_out;
use sidekicks_store::machine::registry::trust::TrustedSuffix;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::owed_revoke::OriginalToken;
use super::profile::call_failure;
use super::retry_waits::retry_wait;
use super::token_trade::{AccountError, KEY_ITEM, stored_refresh_token};
use super::{HostedSignIn, Session};

/// Whether the issuer still needs to receive a revoke after local credentials are removed.
pub(super) enum SignOut {
    /// Sign out here and revoke the family when the issuer is reachable.
    Local(Option<AccountSignOutCause>),
    /// The current machine cannot use its retained identity.
    Untrusted(AccountSignOutCause, Option<TrustedSuffix>),
    /// The issuer confirmed deletion here or reported it on renewal.
    Deleted(Option<AccountSignOutCause>),
    /// The issuer has already ended this grant.
    Revoked(Option<AccountSignOutCause>),
}

/// A failed writer retry retains the selected account and any verified removal.
pub(super) struct PendingSignOut {
    user: UserId,
    reason: SignOut,
    token: Option<RefreshToken>,
    retiring: Option<TaskTracker>,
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
            self.clear_sign_in(&mut session, SignOut::Local(None)).await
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
        selected: &AccountSelection,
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
        let local = if matches!(reason, SignOut::Local(_)) {
            let origin = session
                .origin()
                .ok_or("the signed-in account has no issuer")?;
            let keychain = self.services.keychain.as_ref();
            let token = match &session.credentials {
                Some(credentials) => Some(credentials.refresh_token.clone()),
                None => stored_refresh_token(keychain).await?,
            };
            keychain.remove(KEY_ITEM).await?;
            Some(
                token.map_or(OriginalToken::Remove, |token| OriginalToken::Transfer {
                    origin,
                    token: Some(token),
                }),
            )
        } else {
            None
        };
        let deleted = matches!(
            reason,
            SignOut::Deleted(_)
                | SignOut::Untrusted(AccountSignOutCause::MachineRemoved, _)
                | SignOut::Revoked(Some(AccountSignOutCause::MachineRemoved))
        );
        let grant = session.remote.take();
        let removed = grant
            .as_ref()
            .filter(|_| deleted)
            .map(|remote| remote.identity.clone());
        let mut retiring = grant.map(super::RemoteGrant::end);
        if let Some(owner) = removed
            && let Err(error) = (self.services.remote_cleanup)(owner).await
        {
            tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "the remote approval of a removed machine could not be cleared"
            );
            failure = Some(Box::new(error) as AccountError);
        }
        if let Some(original) = local {
            failure = self
                .revocations
                .retire(original, retiring.take())
                .await
                .err();
        }
        let token = session
            .credentials
            .take()
            .filter(|_| matches!(reason, SignOut::Untrusted(..)))
            .map(|pair| pair.refresh_token);
        self.schedule(session, None);
        let record = session
            .record
            .as_mut()
            .expect("a signed-in account has a record");
        let user = record
            .user
            .take()
            .expect("the selected account was signed in")
            .user_id;
        record.signed_out_cause = match reason {
            SignOut::Untrusted(cause, _) => Some(cause),
            SignOut::Local(cause) | SignOut::Deleted(cause) | SignOut::Revoked(cause) => cause,
        };
        session.retry = 0;
        session.name_unsaved = false;
        session.pending_sign_out = Some(PendingSignOut {
            user,
            reason,
            token,
            retiring,
        });
        self.state.send_replace(session.state(None));
        self.flush_sign_out(session).await?;
        failure.map_or(Ok(()), Err)
    }

    pub(super) async fn flush_sign_out(
        self: &Arc<Self>,
        session: &mut Session,
    ) -> Result<(), AccountError> {
        let Some(pending) = &session.pending_sign_out else {
            return Ok(());
        };
        let record = session
            .record
            .as_ref()
            .expect("a sign-out retains its issuer");
        let origin = record.relay_origin.clone();
        let trust = match &pending.reason {
            SignOut::Untrusted(_, trust) => trust.as_ref(),
            SignOut::Local(_) | SignOut::Deleted(_) | SignOut::Revoked(_) => None,
        };
        if let Err(error) = record_hosted_sign_out(
            &self.services.writer,
            &origin,
            pending.user,
            record.signed_out_cause,
            matches!(pending.reason, SignOut::Deleted(_)),
            trust,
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
        let pending = session
            .pending_sign_out
            .take()
            .expect("the pending sign-out committed");
        session.retry = 0;
        self.schedule(session, None);
        let original = match pending.reason {
            SignOut::Local(_) => return Ok(()),
            SignOut::Untrusted(..) => OriginalToken::Transfer {
                origin,
                token: pending.token,
            },
            SignOut::Deleted(_) | SignOut::Revoked(_) => OriginalToken::Remove,
        };
        let revoke = matches!(original, OriginalToken::Transfer { .. });
        let removed = self.services.keychain.remove(KEY_ITEM).await;
        let retired = self.revocations.retire(original, pending.retiring).await;
        if revoke {
            let owed = Arc::clone(&self.revocations);
            self.finishing
                .spawn(async move { owed.send_pending().await });
        }
        removed?;
        retired?;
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
            .map(|credentials| credentials.refresh_token)
            .or_else(|| session.pending_sign_out.as_mut()?.token.take());
        drop(session);
        self.revocations.erase(origin, token).await;
    }
}
