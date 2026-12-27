//! One wall-clock job expires a waiting attempt or renews the current sign-in.

use std::error::Error;
use std::sync::Arc;
use std::time::SystemTime;

use futures::future::BoxFuture;
use sidekicks_contracts::account::sign_in::{AccountSignInLastAttempt, AccountSignInState};
use sidekicks_std::scheduler::armed_instant::{ArmedInstant, InstantJob};

use super::HostedSignIn;

impl InstantJob for HostedSignIn {
    fn armed_instant(&self) -> &ArmedInstant {
        &self.timer
    }

    fn fire(
        self: Arc<Self>,
        instant: SystemTime,
    ) -> BoxFuture<'static, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let mut session = self.session.lock().await;
            if self.services.stop.is_cancelled() || session.due != Some(instant) {
                return Ok(());
            }
            if session.attempt.is_some() {
                let expired = if matches!(
                    &self.state.borrow().account,
                    AccountSignInState::Linking { .. }
                ) {
                    AccountSignInLastAttempt::LinkExpired {}
                } else {
                    AccountSignInLastAttempt::Expired {}
                };
                self.end_attempt(&mut session, Some(expired));
            } else if session.sign_out_due() {
                if let Err(error) = self.flush_sign_out(&mut session).await {
                    tracing::error!(
                        error = error.as_ref() as &dyn std::error::Error,
                        "the sign-out could not be completed"
                    );
                }
            } else if session.signed_in() {
                // A rotation already saved for this renewal is not repeated just
                // because the issuer's statement read failed.
                let retry = session.retry;
                let continuing = retry != 0
                    && session.credentials.as_ref().is_some_and(|pair| {
                        pair.trust_due
                            && !pair.needs_write
                            && pair.expires_at > self.services.clock.now()
                    });
                if !continuing && let Err(error) = self.trade(&mut session).await {
                    tracing::warn!(
                        error = error.as_ref() as &dyn std::error::Error,
                        "the hosted sign-in could not be renewed"
                    );
                } else if let Ok((origin, user_id)) = self.selected_account()
                    && let Err(error) = self
                        .refresh_account(&mut session, &origin, user_id, &self.services.stop)
                        .await
                    && !self.services.stop.is_cancelled()
                {
                    if session.signed_in()
                        && session
                            .credentials
                            .as_ref()
                            .is_some_and(|pair| pair.trust_due && !pair.needs_write)
                    {
                        // Even a fresh access token may outlive several failed reads.
                        // Keep the original retry count if it expired in between.
                        session.retry = retry;
                        self.retry_renewal(&mut session);
                    }
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "could not refresh the hosted account and its trust statements"
                    );
                }
            }
            Ok(())
        })
    }

    fn rearm(self: Arc<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let session = self.session.lock().await;
            ArmedInstant::arm(&self, session.due);
        })
    }
}
