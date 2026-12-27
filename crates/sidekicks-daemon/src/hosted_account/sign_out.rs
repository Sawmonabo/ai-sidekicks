//! Local sign-out removes the key first and saves a revoke. An issuer decision goes to disk
//! before removing its dead grant so an interruption cannot lose account deletion.

use std::sync::Arc;

use sidekicks_contracts::account::sign_in::{AccountSelection, AccountSignOutCause};
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::webauthn::ceremony::RefreshToken;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::machine::hosted_account::{finish_remote_cleanup, hosted_sign_out_statements};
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
        let removed = matches!(
            reason,
            SignOut::Deleted(_)
                | SignOut::Untrusted(AccountSignOutCause::MachineRemoved, _)
                | SignOut::Revoked(Some(AccountSignOutCause::MachineRemoved))
        );
        let mut retiring = session.remote.take().map(super::RemoteGrant::end);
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
        record.remote_cleanup_user = removed.then_some(user);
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
        if !session.sign_out_due() {
            return Ok(());
        }
        let result = self.save_sign_out(session).await;
        // Credential retirement has its own recovery. Even if it failed, finish clearing
        // the settings file once the sign-out and the empty port list are durable.
        let cleanup = if session.pending_sign_out.is_none() {
            self.clear_remote_approval(session).await
        } else {
            Ok(())
        };
        if session.sign_out_due() {
            if !self.services.stop.is_cancelled() {
                let next = retry_wait(session.retry).map(|delay| self.services.clock.now() + delay);
                session.retry = session.retry.saturating_add(1);
                self.schedule(session, next);
            }
        } else {
            session.retry = 0;
            self.schedule(session, None);
        }
        if let Err(error) = &cleanup {
            tracing::error!(
                error = error.as_ref() as &dyn std::error::Error,
                "the remote approval of a removed machine still needs clearing"
            );
        }
        result.and(cleanup)
    }

    async fn clear_remote_approval(&self, session: &mut Session) -> Result<(), AccountError> {
        let record = session
            .record
            .as_mut()
            .expect("a sign-out retains its issuer");
        if let Some(user) = record.remote_cleanup_user {
            let owner = self.services.remote_owner(&record.relay_origin, user);
            self.services.remote_cleanup.clear_approval(&owner).await?;
            finish_remote_cleanup(&self.services.writer, &record.relay_origin, user).await?;
            record.remote_cleanup_user = None;
        }
        Ok(())
    }

    async fn save_sign_out(self: &Arc<Self>, session: &mut Session) -> Result<(), AccountError> {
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
        let writes = hosted_sign_out_statements(
            record,
            pending.user,
            matches!(pending.reason, SignOut::Deleted(_)),
            trust,
        );
        if record.remote_cleanup_user.is_some() {
            self.services
                .remote_cleanup
                .shared_ports
                .clear_on_removal(writes)
                .await?;
        } else {
            self.services.writer.write(writes).await?;
        }
        let pending = session
            .pending_sign_out
            .take()
            .expect("the pending sign-out committed");
        // Only the verified deletion requested here has no issuer-supplied cause.
        // A refresh refusal alone cannot retire a pending enrollment.
        let deleted = matches!(pending.reason, SignOut::Deleted(None));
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
        if deleted {
            self.services
                .identity
                .forget_deleted_rejoin(&AccountSelection {
                    expected_relay_origin: record.relay_origin.clone(),
                    expected_user_id: pending.user,
                })
                .await?;
        }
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
