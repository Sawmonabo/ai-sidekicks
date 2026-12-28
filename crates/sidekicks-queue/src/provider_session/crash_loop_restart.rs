//! The start a send makes of a session whose provider process its driver stopped restarting after
//! a crash loop: the same restart the person's own takes, which clears the crash count and tells
//! the conversation the process is back. A failed start the driver still reads stopped after a
//! crash loop, its process having ended again, is refused naming the provider; any other failed
//! start answers as that failure.

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::contract::{ProviderDriver, ServiceWake};
use sidekicks_provider::driver::error_causes::provider_process_ended;
use sidekicks_provider::driver::session_messages::WriterRead;
use tokio_util::sync::CancellationToken;

use super::ProviderSessions;
use super::errors::ProviderSessionError;
use super::resume::Relaunch;
use crate::admission::{QueueAdmission, start::WorkTarget};
use crate::error::QueueError;
use crate::send::run_changed;

impl ProviderSessions {
    /// Under both start holds, resume just the admitted conversation if it
    /// still needs a restart. Only a refused resume can report another exit.
    pub(super) async fn restart_after_crash_loop(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
        account: &ProviderAccountId,
        driver: &dyn ProviderDriver,
    ) -> Result<(), ProviderSessionError> {
        if driver.session_process_state(&session_id) != SessionProcessState::StoppedAfterCrashLoop {
            return Ok(());
        }
        let (lead, leg) = self.read_start_source(session_id).await?;
        if &leg.provider_name != provider || &leg.spawn_config.provider_account_id != account {
            return Err(run_changed(session_id).into());
        }
        let Err(failed) = self
            .relaunch(
                session_id,
                leg,
                Relaunch::Restart(WriterRead::Current),
                lead,
                None,
            )
            .await
        else {
            return Ok(());
        };
        if matches!(failed, ProviderSessionError::ResumeRefused { .. })
            && driver.session_process_state(&session_id)
                == SessionProcessState::StoppedAfterCrashLoop
        {
            return Err(provider_process_ended(provider, failed).into());
        }
        Err(failed)
    }

    /// Recover the admitted conversation or its failed shared service. Return a new
    /// payer for a fresh launch check only before dispatching any recovery.
    pub(crate) async fn wake_service(
        &self,
        admission: &QueueAdmission,
        expected: &WorkTarget,
        canceled: CancellationToken,
        driver: &dyn ProviderDriver,
        wake: Option<ServiceWake>,
    ) -> Result<Option<WorkTarget>, QueueError> {
        let session_id = expected.launch.session_id;
        let provider = &expected.provider;
        let (account, _start, pending, current) = canceled
            .run_until_cancelled(async {
                let account = self
                    .hold_start_account_free(
                        session_id,
                        provider.clone(),
                        expected.launch.provider_account_id.clone(),
                    )
                    .await?;
                let start = self.hold_start(session_id).await?;
                let pending = expected.awaiting_payer(self);
                let current = admission.work_target(session_id).await?;
                expected.require_destination(&current)?;
                Ok::<_, QueueError>((account, start, pending, current))
            })
            .await
            .ok_or(QueueError::Stopped)??;
        if canceled.is_cancelled() {
            return Err(QueueError::Stopped);
        }
        if pending || !account.covers(provider, &current.launch.provider_account_id) {
            return Ok(Some(current));
        }
        if &current != expected {
            return Err(run_changed(session_id).into());
        }
        let Some(wake) = wake else {
            self.restart_after_crash_loop(
                session_id,
                provider,
                &expected.launch.provider_account_id,
                driver,
            )
            .await?;
            return Ok(None);
        };
        if let Err(error) = wake(canceled).await {
            return Err(self
                .answer_failed_start(session_id, provider, error.into())
                .await
                .into());
        }
        Ok(None)
    }

    /// Read the session's process while an opening cannot cross the read.
    pub(crate) async fn session_process_state(
        &self,
        session_id: SessionId,
        driver: &dyn ProviderDriver,
    ) -> SessionProcessState {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        driver.session_process_state(&session_id)
    }
}
