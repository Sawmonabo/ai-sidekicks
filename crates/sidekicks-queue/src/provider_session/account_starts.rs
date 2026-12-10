//! The account switch as a session's start reaches it: a start waits while a sign-in or a home
//! reset holds the account it starts on, as a switch's move does, and a resume that failed on an
//! account since removed has the switch follow its provider's current account once more.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::sign_in::InFlightGuard;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_session::run::start_request::DaemonStopRefusal;
use sidekicks_session::run::stored_leg::read_session_leg;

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
    // Holds the account `session_id`'s start runs on free of a sign-in or a reset, waited for
    // before the caller takes the session's transition lock, so a close never waits behind it:
    // its stored leg's account, else the one `run_id` was admitted against. `None` where no
    // switch is registered or there is no account to name. Fails with
    // `ProviderSessionError::DaemonStopping` once the daemon's stop has begun, the wait cut short
    // by it, so a start the stop frees calls no driver, and as the reads fail.
    pub(super) async fn hold_start_account_free(
        &self,
        session_id: SessionId,
        run_id: Option<RunId>,
    ) -> Result<Option<Arc<InFlightGuard>>, ProviderSessionError> {
        let held = tokio::select! {
            held = self.wait_start_account_free(session_id, run_id) => Some(held?),
            () = self.deps.stop.cancelled() => None,
        };
        match held {
            Some(held) if !self.deps.stop.is_cancelled() => Ok(held),
            Some(_) | None => Err(ProviderSessionError::DaemonStopping {
                session_id,
                refusal: DaemonStopRefusal,
            }),
        }
    }

    // The wait of `hold_start_account_free`.
    async fn wait_start_account_free(
        &self,
        session_id: SessionId,
        run_id: Option<RunId>,
    ) -> Result<Option<Arc<InFlightGuard>>, ProviderSessionError> {
        let Some(starts) = self.account_starts.port() else {
            return Ok(None);
        };
        let provider_account_id = match read_session_leg(&self.deps.pool, session_id).await? {
            Some(leg) => leg.spawn_config.provider_account_id,
            None => match run_id {
                Some(run_id) => self.read_admitted_account(session_id, run_id).await?,
                None => return Ok(None),
            },
        };
        Ok(starts.hold_account_free(provider_account_id).await)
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
