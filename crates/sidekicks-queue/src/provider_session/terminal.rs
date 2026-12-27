//! Hold the same account and transition as a desktop resume until the terminal takes ownership.

use std::path::PathBuf;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::cloud::terminal::{OpenConversation, handoff_refused};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_session::idle_sleep::SessionIdleSleep;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

impl ProviderSessions {
    /// Continue the displayed lead in its provider's interactive client. Refuse if the
    /// account, leg, session or ownership changed while waiting for a competing action.
    pub async fn continue_in_terminal(
        &self,
        idle: &SessionIdleSleep,
        session_id: SessionId,
        expected: RuntimeBindingId,
        folder: PathBuf,
        open: OpenConversation,
    ) -> Result<(), HandlerError> {
        let (_, leg) = self.read_start_source(session_id).await?;
        if leg.id != expected || leg.resume_handle.is_none() {
            return Err(handoff_refused());
        }
        let _account = self
            .hold_start_account_free(
                session_id,
                leg.provider_name.clone(),
                leg.spawn_config.provider_account_id.clone(),
            )
            .await?;
        // A folder move may already own the transition and be waiting for this reserved tab.
        let hold = self.try_hold_existing(session_id).await?;
        let (_, current) = self.read_start_source(session_id).await?;
        let active = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let state = read_session_state(reader, &session_id)?;
                let ordinary = reader
                    .prepare_cached(
                        "SELECT 1 FROM sessions WHERE id=?1 AND workflow_definition_id IS NULL",
                    )?
                    .exists([session_id.text().as_str()])?;
                Ok::<_, ProviderSessionError>(state == Some(SessionState::Active) && ordinary)
            })
            .await?;
        if !active
            || current != leg
            || (self.deps.read_damaged_from_sequence)(&session_id).is_some()
        {
            return Err(handoff_refused());
        }
        self.require_writer(session_id, WriterRead::Current).await?;
        let (permission, mode) = self.read_controls(session_id).await?;
        let posture = self.level_posture(session_id, permission.effective).await?;
        self.refuse_stopping(session_id)?;
        idle.continue_in_terminal(&hold, leg, folder, posture, mode, open)
            .await
    }
}
