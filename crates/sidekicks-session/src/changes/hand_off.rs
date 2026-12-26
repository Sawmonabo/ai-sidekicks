//! Once archived or closed, a fresh session cannot receive a seed it had not admitted.
//! The durable request also survives a shutdown before the withdrawal task starts.

use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use super::{SessionChangeError, SessionChanges};
use crate::create::hand_off::HandOffEnding;
use crate::queue_store::{QueueItemReader, RecordedQueueItemState};

const END_REQUESTED: &str = "SELECT 1 FROM session_hand_offs
    WHERE session_id = ?1 AND end_requested = 1";

impl SessionChanges {
    /// Registers the daemon's plan withdrawal port once at startup.
    pub fn hand_offs(&self) -> &PortRegistration<Weak<dyn HandOffEnding>> {
        &self.hand_offs
    }

    /// A starting run reserves its seed before admission. Its failure can leave an
    /// earlier archive's withdrawal unfinished. Schedule that work off the queue lock.
    pub fn seed_settlement_listener(
        self: &Arc<Self>,
    ) -> impl Fn(SessionId, QueueItemId) + Send + Sync + 'static {
        let changes = Arc::downgrade(self);
        move |session_id, item_id| {
            if let Some(changes) = changes.upgrade() {
                changes.withdraw_seed(session_id, Some(item_id));
            }
        }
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
        if !withdrawal_pending(&self.pool, session_id, None).await? {
            return Ok(hold);
        }
        drop(hold);
        self.end_hand_off(session_id).await?;
        Ok(self.lock.acquire(session_id).await)
    }

    /// A close, archive or queue settlement returns immediately, even while the plan is held.
    pub(super) fn withdraw_seed(&self, session_id: SessionId, settled: Option<QueueItemId>) {
        if let Some(port) = self.hand_offs.port().and_then(Weak::upgrade) {
            let pool = Arc::clone(&self.pool);
            self.create_finishes.spawn(async move {
                let withdrawal = async {
                    if withdrawal_pending(&pool, session_id, settled).await? {
                        port.end_hand_off(session_id).await?;
                    }
                    Ok::<_, Box<dyn Error + Send + Sync>>(())
                };
                if let Err(error) = withdrawal.await {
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

async fn withdrawal_pending(
    pool: &DatabaseReadPool,
    session_id: SessionId,
    settled: Option<QueueItemId>,
) -> Result<bool, SessionChangeError> {
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        let pending = snapshot
            .prepare_cached(END_REQUESTED)?
            .exists([session_id.text().as_str()])?;
        // Only a failed opening needs another withdrawal. Admission wins, a retry
        // owns its new row and a cancellation must not start its own withdrawal.
        if pending && let Some(item_id) = settled {
            return Ok(QueueItemReader::new(&snapshot)
                .get(&item_id)?
                .is_some_and(|item| {
                    item.session_id == session_id
                        && matches!(
                            item.state,
                            RecordedQueueItemState::NotDelivered { .. }
                                | RecordedQueueItemState::HandedBack { .. }
                        )
                }));
        }
        Ok(pending)
    })
    .await
}
