//! Once archived or closed, a fresh session cannot receive a seed it had not admitted.
//! The durable request also survives a shutdown before the withdrawal task starts.

use std::error::Error;
use std::sync::Weak;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{SessionChangeError, SessionChanges};
use crate::create::hand_off::HandOffEnding;

const END_REQUESTED: &str = "SELECT 1 FROM session_hand_offs
    WHERE session_id = ?1 AND end_requested = 1";

impl SessionChanges {
    /// Registers the daemon's plan withdrawal port once at startup.
    pub fn hand_offs(&self) -> &PortRegistration<Weak<dyn HandOffEnding>> {
        &self.hand_offs
    }

    /// Ends a fresh session's hand-off after a purge mark, before its rows can go.
    pub async fn end_hand_off(&self, session_id: SessionId) -> Result<(), SessionChangeError> {
        if let Some(port) = self.hand_offs.port().and_then(Weak::upgrade) {
            port.end_hand_off(session_id)
                .await
                .map_err(SessionChangeError::HandOff)?;
        }
        Ok(())
    }

    /// Takes the transition lock for an unarchive after any required withdrawal. A second
    /// archive cannot race between checking for the withdrawal and taking this lock.
    pub(super) async fn hold_after_withdrawal(
        &self,
        session_id: SessionId,
    ) -> Result<KeyHold<'_, SessionId>, SessionChangeError> {
        let hold = self.lock.acquire(session_id).await;
        let pending = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionChangeError>(
                    reader
                        .prepare_cached(END_REQUESTED)?
                        .exists([session_id.text().as_str()])?,
                )
            })
            .await?;
        if !pending {
            return Ok(hold);
        }
        drop(hold);
        self.end_hand_off(session_id).await?;
        Ok(self.lock.acquire(session_id).await)
    }

    /// A close or archive answers immediately, even while a hand-off holds the plan lock.
    pub(super) fn withdraw_seed(&self, session_id: SessionId) {
        if let Some(port) = self.hand_offs.port().and_then(Weak::upgrade) {
            self.create_finishes.spawn(async move {
                if let Err(error) = port.end_hand_off(session_id).await {
                    tracing::error!(
                        %session_id,
                        error = error.as_ref() as &(dyn Error + 'static),
                        "withdrawing a plan from a session failed"
                    );
                }
            });
        }
    }
}
