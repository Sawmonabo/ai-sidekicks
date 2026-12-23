//! Once archived or closed, a fresh session cannot receive a seed it had not admitted.
//! The durable request also survives a shutdown before the withdrawal task starts.

use std::borrow::Cow;
use std::error::Error;
use std::sync::{LazyLock, Weak};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::{SessionChangeError, SessionChanges};
use crate::create::hand_off::{HandOffEnding, seed_not_admitted_sql};

static REQUEST_END: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE session_hand_offs SET end_requested = 1 WHERE session_id = @sessionId AND {}",
        seed_not_admitted_sql("session_hand_offs"),
    )
});

/// Makes withdrawal durable alongside the archive or close.
pub(super) fn request_end(session_id: SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(&REQUEST_END),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: None,
    }
}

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

    /// Waits for the withdrawal before reactivating a session, outside the transition lock.
    pub(super) async fn end_archived_hand_off(
        &self,
        session_id: SessionId,
    ) -> Result<(), SessionChangeError> {
        let pending = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionChangeError>(reader.prepare_cached(
                "SELECT 1 FROM session_hand_offs WHERE session_id = ?1 AND end_requested = 1"
            )?.exists([session_id.text().as_str()])?)
            })
            .await?;
        if pending {
            self.end_hand_off(session_id).await?;
        }
        Ok(())
    }

    /// A close or archive answers immediately, even while a hand-off holds the plan lock.
    pub(super) fn withdraw_seed(&self, session_id: SessionId) {
        if let Some(port) = self.hand_offs.port().and_then(Weak::upgrade) {
            self.create_finishes.spawn(async move {
                if let Err(error) = port.end_hand_off(session_id).await {
                    tracing::error!(%session_id, error = error.as_ref() as &(dyn Error + 'static), "withdrawing a plan from a session failed");
                }
            });
        }
    }
}
