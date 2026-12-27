//! A session waiting for its writer or spend limit keeps its messages.

use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_session::run::read::read_run_through;
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};
use tokio::sync::watch;

use super::QueueAdmission;
use crate::error::QueueError;
use crate::memory_gate::MemoryAdmissionState;

/// The accountant's admission check. A hold never consumes a queue item.
pub trait SpendHold: Send + Sync {
    /// The reached limit, absent if unlimited or below it. A failed read blocks admission.
    fn reached(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<UsdMicros>, QueueError>>;
}

static SELECT_END_TRIGGER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(e.payload, '$.trigger') FROM session_events AS e
         WHERE e.session_id = @session AND e.run_id = @run AND e.type = @event
         AND {} ORDER BY e.sequence DESC LIMIT 1",
        readable_event_sql("e")
    )
});

impl QueueAdmission {
    /// The latest interrupted end's trigger. A person's interrupt names none.
    pub(crate) async fn interrupt_trigger(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Option<String>, QueueError> {
        self.end_trigger(session_id, run_id, SessionEventType::AgentRunInterrupted)
            .await
    }

    /// The trigger on a terminal record of the given type, if the daemon stopped the run.
    pub(crate) async fn end_trigger(
        &self,
        session_id: SessionId,
        run_id: RunId,
        event: SessionEventType,
    ) -> Result<Option<String>, QueueError> {
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let trigger: Option<Option<String>> = reader
                    .prepare_cached(&SELECT_END_TRIGGER_SQL)?
                    .query_row(
                        named_params! {
                            "@session": session_id.text().as_str(),
                            "@run": run_id.text().as_str(),
                            "@event": event.as_str(),
                            "@read_bound": bound,
                        },
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok::<_, QueueError>(trigger.flatten())
            })
            .await
    }

    /// Installs the accountant before queue recovery. A second registration fails.
    pub fn register_spend_hold(
        &self,
        hold: Arc<dyn SpendHold>,
    ) -> Result<(), PortRegistrationError> {
        self.spend.register(hold)
    }

    /// The session-wide hold on its turns, including provider helpers.
    pub(crate) async fn reached_limit(
        &self,
        session_id: SessionId,
    ) -> Result<Option<UsdMicros>, QueueError> {
        match self.spend.port() {
            Some(hold) => hold.reached(session_id).await,
            None => Ok(None),
        }
    }

    /// Invalidates admissions that have checked the budget but are waiting on memory.
    pub fn note_spend_change(&self, session_id: SessionId) {
        self.spend_changes.raise(session_id);
    }

    /// Starts a check now and repeats it only after a new report or a saved limit.
    pub(super) fn watch_spend(&self, session_id: SessionId) -> watch::Receiver<()> {
        let mut changes = self.spend_changes.follow(session_id);
        changes.mark_changed();
        changes
    }

    async fn still_waiting(&self, run_id: RunId) -> Result<bool, QueueError> {
        if self.lock().released_before_enqueue.contains(&run_id) {
            return Ok(false);
        }
        Ok(read_run_through::<QueueError>(&self.deps.pool, run_id)
            .await?
            .is_some_and(|run| matches!(run.state, RunState::Queued | RunState::Interrupted)))
    }

    /// Lead work already accepted remains queued while the provider has an
    /// external writer. Follow its process exit, cancellation and shutdown
    /// without holding the queue lock or treating a wait as failed delivery.
    pub(super) async fn wait_for_lead(
        &self,
        session_id: SessionId,
        run_id: RunId,
        spend: &mut watch::Receiver<()>,
    ) -> Result<bool, QueueError> {
        let mut changes = self.run_changes.follow(session_id);
        let mut stopping = self.stopping.subscribe();
        let mut parked = false;
        loop {
            if !self.wait_for_spend(session_id, run_id, spend).await? {
                return Ok(false);
            }
            let sessions = &self.deps.provider_sessions;
            let writer = sessions
                .conversation_writer(session_id, WriterRead::Current)
                .await?;
            if writer == ConversationWriter::Available {
                if !parked {
                    return Ok(true);
                }
                let Some(mut admitted) = self.rejoin_after_writer(run_id)? else {
                    return Ok(false);
                };
                parked = false;
                tokio::select! {
                    _ = stopping.wait_for(|stop| *stop) => return Ok(false),
                    result = admitted.wait_for(Option::is_some) => if result.is_err() {
                        return Ok(false);
                    },
                }
                // A replacement could have opened while we waited for memory.
                continue;
            }

            if !self.still_waiting(run_id).await? {
                return Ok(false);
            }
            // Leave an interruption's existing parked place for its usual continue.
            if !parked
                && let Some(place) = self.lock().places.get(&run_id)
                && place.state() == MemoryAdmissionState::Admitted
            {
                place.park()?;
                parked = true;
            }
            let released = async {
                if writer == ConversationWriter::External
                    && sessions
                        .conversation_writer(session_id, WriterRead::AfterExit)
                        .await?
                        == ConversationWriter::Available
                {
                    return Ok::<_, QueueError>(());
                }
                // Without a reliable process pin, retry only on a session change.
                std::future::pending().await
            };
            tokio::select! {
                _ = stopping.wait_for(|stop| *stop) => return Ok(false),
                changed = changes.changed() => if changed.is_err() { return Ok(false); },
                result = released => result?,
            }
            if !self.still_waiting(run_id).await? {
                return Ok(false);
            }
        }
    }

    /// Subscribes before the check so a concurrent raise cannot be missed. Closing or canceling
    /// a held run ends its wait without starting it or timing its messages out.
    pub(super) async fn wait_for_spend(
        &self,
        session_id: SessionId,
        run_id: RunId,
        spend: &mut watch::Receiver<()>,
    ) -> Result<bool, QueueError> {
        match spend.has_changed() {
            Ok(true) => {
                spend.borrow_and_update();
            }
            Ok(false) => return Ok(true),
            Err(_) => return Ok(false),
        }
        let mut changes = self.run_changes.follow(session_id);
        let mut stopping = self.stopping.subscribe();
        while self.reached_limit(session_id).await?.is_some() {
            if !self.still_waiting(run_id).await? {
                return Ok(false);
            }
            tokio::select! {
                _ = stopping.wait_for(|stopping| *stopping) => return Ok(false),
                changed = changes.changed() => if changed.is_err() { return Ok(false); },
            }
        }
        Ok(true)
    }
}
