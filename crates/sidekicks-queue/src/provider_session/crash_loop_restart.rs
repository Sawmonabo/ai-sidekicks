//! The start a send makes of a session whose provider process its driver stopped restarting after
//! a crash loop: the same restart the person's own takes, which clears the crash count and tells
//! the conversation the process is back. A failed start the driver still reads stopped after a
//! crash loop, its process having ended again, is refused naming the provider; any other failed
//! start answers as that failure.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::refusals::ProviderProcessEndedDetails;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

impl ProviderSessions {
    /// Starts `session_id`'s provider process again through [`Self::restart`] where `driver`, the
    /// driver of its `provider`, reads it stopped after a crash loop, a read taken under the
    /// session's transition lock; any other session answers at once, nothing started. Fails with
    /// a `provider.process.ended` refusal naming `provider` when the driver still reads the session
    /// stopped after a crash loop once the start failed, and as the restart fails otherwise.
    pub(crate) async fn restart_after_crash_loop(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
        driver: &dyn ProviderDriver,
    ) -> Result<(), ProviderSessionError> {
        if !self.is_stopped_after_crash_loop(session_id, driver).await {
            return Ok(());
        }
        let Err(failed) = self.restart(session_id).await else {
            return Ok(());
        };
        if !self.is_stopped_after_crash_loop(session_id, driver).await {
            return Err(failed);
        }
        Err(ProviderSessionError::Provider(
            DomainError::new(
                "The provider's process ended again as it started, so the message was not sent.",
                RefusalCode::ProviderProcessEnded,
            )
            .with_detail(ProviderProcessEndedDetails {
                provider: provider.clone(),
            })
            .with_source(failed),
        ))
    }

    // Whether `driver` reads the session stopped after a crash loop, read under its transition
    // lock.
    async fn is_stopped_after_crash_loop(
        &self,
        session_id: SessionId,
        driver: &dyn ProviderDriver,
    ) -> bool {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        driver.session_process_state(&session_id) == SessionProcessState::StoppedAfterCrashLoop
    }
}
