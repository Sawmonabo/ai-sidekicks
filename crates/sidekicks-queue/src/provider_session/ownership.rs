//! Resolve the lead's actual provider leg before competing desktop operations.
//! A read may observe an independent writer without touching the running turn.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

impl ProviderSessions {
    /// Check the current writer. A new session with no resumable leg has no
    /// provider conversation another process can have taken over.
    /// Fails when the original binding or provider cannot be read.
    pub async fn conversation_writer(
        &self,
        session_id: SessionId,
        read: WriterRead,
    ) -> Result<ConversationWriter, ProviderSessionError> {
        let Some((_, leg)) = self
            .read_resume_source(session_id, self.opened_provider(session_id))
            .await?
        else {
            return Ok(ConversationWriter::Available);
        };
        let driver = self.deps.providers.lookup(&leg.provider_name)?;
        Ok(driver.conversation_writer(session_id, &leg, read).await)
    }

    /// Take back an idle conversation only at a desktop continuation boundary.
    /// Observation and addressed sends keep using the pure writer read above.
    pub async fn prepare_writer(
        &self,
        session_id: SessionId,
        read: WriterRead,
    ) -> Result<ConversationWriter, ProviderSessionError> {
        let Some((_, leg)) = self
            .read_resume_source(session_id, self.opened_provider(session_id))
            .await?
        else {
            return Ok(ConversationWriter::Available);
        };
        self.prepare_leg(session_id, &leg, read).await
    }

    /// Compare the exact selected leg, including a queued provider destination.
    pub async fn prepare_leg(
        &self,
        session_id: SessionId,
        leg: &RuntimeBinding,
        read: WriterRead,
    ) -> Result<ConversationWriter, ProviderSessionError> {
        if self.hand_over_pending(session_id).await? {
            return Ok(ConversationWriter::Diverged);
        }
        let driver = self.deps.providers.lookup(&leg.provider_name)?;
        let writer = driver.conversation_writer(session_id, leg, read).await;
        if writer != ConversationWriter::Available
            || leg.resume_handle.is_none()
            || !matches!(
                driver.session_process_state(&session_id),
                SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop
            )
            || driver
                .conversation_reader()
                .and_then(|reader| reader.returned_history())
                .is_none()
        {
            return Ok(writer);
        }
        Ok(self
            .deps
            .resumed_runs
            .require_port()?
            .return_history(session_id, leg, driver)
            .await)
    }

    /// Refuse a new competing effect. A caller that waited before committing
    /// rechecks under its existing transition or queue hold.
    pub async fn require_writer(
        &self,
        session_id: SessionId,
        read: WriterRead,
    ) -> Result<(), ProviderSessionError> {
        let writer = self.prepare_writer(session_id, read).await?;
        Ok(require_desktop_writer(session_id, writer)?)
    }
}
