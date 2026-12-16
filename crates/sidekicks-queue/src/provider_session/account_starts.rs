//! The account switch as a session's start reaches it: a start waits while a sign-in or a home
//! reset holds the account it starts on, as a switch's move does, and a resume that failed on an
//! account since removed has the switch follow its provider's current account once more.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::sign_in::InFlightGuard;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

/// What a session's start asks of the account switch.
pub trait SessionAccountStarts: Send + Sync {
    /// Waits until no sign-in or home reset holds `provider_account_id`, a switch's hold on it
    /// shared, and answers a hold that keeps them off the account until it is dropped; `None`
    /// once the switch has stopped.
    fn hold_account_free(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Option<Arc<InFlightGuard>>>;

    /// Has `provider`'s current account followed once more, on a task of its own, where
    /// `provider_account_id`, the account a resume failed on, is no longer registered; a follow
    /// asked while one is under way for the provider is the same follow.
    fn follow_if_account_gone(&self, provider: ProviderId, provider_account_id: ProviderAccountId);
}

impl ProviderSessions {
    /// Keeps sign-ins and resets off the target account until the start finishes. The caller
    /// waits outside the transition lock so a close can proceed even during a long sign-in.
    pub(super) async fn hold_start_account_free(
        &self,
        session_id: SessionId,
        account: &ProviderAccountId,
    ) -> Result<Option<Arc<InFlightGuard>>, ProviderSessionError> {
        self.refuse_stopping(session_id)?;
        let Some(starts) = self.account_starts.port() else {
            return Ok(None);
        };
        let held = tokio::select! {
            guard = starts.hold_account_free(account.clone()) => guard,
            () = self.deps.stop.cancelled() => None,
        };
        match held {
            Some(guard) if !self.deps.stop.is_cancelled() => Ok(Some(guard)),
            _ => Err(ProviderSessionError::daemon_stopping(session_id)),
        }
    }

    // Has the switch follow the current account of `leg`'s provider where the account `leg`
    // stands on is gone, once a resume on it failed.
    pub(super) fn follow_if_leg_account_gone(&self, leg: &RuntimeBinding) {
        if let Some(starts) = self.account_starts.port() {
            starts.follow_if_account_gone(
                leg.provider_name.clone(),
                leg.spawn_config.provider_account_id.clone(),
            );
        }
    }
}
