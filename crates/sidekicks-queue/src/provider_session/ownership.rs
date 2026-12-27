//! Resolve the lead's actual provider leg before competing desktop operations.
//! A read may observe an independent writer without touching the running turn.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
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

    /// Refuse a new competing effect. A caller that waited before committing
    /// rechecks under its existing transition or queue hold.
    pub async fn require_writer(
        &self,
        session_id: SessionId,
        read: WriterRead,
    ) -> Result<(), ProviderSessionError> {
        let writer = self.conversation_writer(session_id, read).await?;
        Ok(require_desktop_writer(session_id, writer)?)
    }

    /// Verify the selected destination too when a move or wake uses a saved
    /// conversation that may differ from the currently committed provider.
    pub(crate) async fn require_leg_writer(
        &self,
        session_id: SessionId,
        leg: &RuntimeBinding,
        read: WriterRead,
    ) -> Result<(), ProviderSessionError> {
        let driver = self.deps.providers.lookup(&leg.provider_name)?;
        let writer = driver.conversation_writer(session_id, leg, read).await;
        Ok(require_desktop_writer(session_id, writer)?)
    }
}
