//! A send's later results travel with the sender's next provider input. The durable queue is
//! written with the event. Only the senders that have work need a read at a tool boundary.

use sidekicks_session::messaging::paused_queue::MessageSource;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Mutex;

use sidekicks_agent::tools::session::send::SessionSendResult;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::session_message_reading_publisher::DeliveryNotes;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::text_column;

use super::SessionMessageService;
use super::send::SessionSendError;
use super::states::SendContext;

/// One claim at a time per sender, including across a provider change.
#[derive(Default)]
pub(super) struct PendingNotes {
    claims: KeyedLock<SessionId>,
    senders: Mutex<HashMap<SessionId, PendingSender>>,
}

#[derive(Default)]
struct PendingSender {
    revision: u64,
    accepted_through: i64,
}

impl PendingNotes {
    /// Check the in-memory hint without reading the store at every step.
    pub(super) fn has(&self, session_id: SessionId) -> bool {
        lock(&self.senders).contains_key(&session_id)
    }

    fn mark(&self, session_id: SessionId) {
        lock(&self.senders).entry(session_id).or_default().revision += 1;
    }

    fn clear(&self, session_id: SessionId, revision: u64) {
        let mut senders = lock(&self.senders);
        if senders
            .get(&session_id)
            .is_some_and(|sender| sender.revision == revision)
        {
            senders.remove(&session_id);
        }
    }
}

impl SessionMessageService {
    /// Queue the note in the same write as the state change. A reply has its own arrival.
    pub(super) fn sender_notice(
        context: &SendContext,
        state: SessionMessageState,
        reason: Option<&str>,
    ) -> Option<WriteStatement> {
        if context.run_id.is_none() || context.tool_call_id.is_none() {
            return None;
        }
        let name = context.target_name.clone();
        let id = context.target_session_id.to_string();
        let result = match state {
            SessionMessageState::Sent | SessionMessageState::Replied => return None,
            SessionMessageState::Queued => SessionSendResult::Queued { name, id },
            SessionMessageState::Delivered => SessionSendResult::Delivered { name, id },
            SessionMessageState::Held => SessionSendResult::Held { name, id },
            SessionMessageState::Refused => SessionSendResult::Refused {
                name,
                id,
                reason: reason.unwrap_or("No reason given").to_owned(),
            },
            SessionMessageState::NotDelivered => SessionSendResult::NotDelivered {
                name,
                id,
                reason: reason.map(str::to_owned),
            },
        };
        Some(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO session_delivery_notes (session_id, note) VALUES (@sessionId, @note)",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", context.source.peer_id()?.text().as_str()),
                text_binding("@note", &result.to_string()),
            ]),
            expected_row_count: Some(1),
        })
    }

    /// Make a committed note visible without waking the sender.
    pub(super) fn notify_sender(&self, context: &SendContext, state: SessionMessageState) {
        if !matches!(
            state,
            SessionMessageState::Sent | SessionMessageState::Replied
        ) {
            if let MessageSource::Hosted(sender) = context.source {
                self.notes.mark(sender);
            }
        }
    }

    /// Discard the in-memory hint after the purge removes the sender's durable notes.
    pub(crate) fn forget_sender_notes(&self, session_id: SessionId) {
        lock(&self.notes.senders).remove(&session_id);
    }

    /// Restore only the pending senders. The words stay on disk until a turn needs them.
    pub(super) async fn recover_notes(&self) -> Result<(), SessionSendError> {
        let pending = self
            .directory
            .pool
            .read(ReadLength::Short, |reader| {
                let mut query =
                    reader.prepare("SELECT DISTINCT session_id FROM session_delivery_notes")?;
                let rows =
                    query.query_map([], |row| text_column(row, 0, |id| SessionId::new(&id)))?;
                Ok::<_, SessionSendError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        for session_id in pending {
            self.notes.mark(session_id);
        }
        Ok(())
    }

    /// Keep the claim until the provider answers. A refused input leaves every note pending.
    pub(super) async fn claim_notes(
        &self,
        session_id: SessionId,
    ) -> Result<Option<DeliveryNotes<'_>>, DriverError> {
        let hold = self.notes.claims.acquire(session_id).await;
        let Some((revision, accepted)) = lock(&self.notes.senders)
            .get(&session_id)
            .map(|sender| (sender.revision, sender.accepted_through))
        else {
            return Ok(None);
        };
        if accepted > 0 {
            self.forget_notes(session_id, accepted).await?;
        }
        let batch = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let mut query = reader.prepare(
                    "SELECT sequence, note FROM session_delivery_notes
                     WHERE session_id = ?1 ORDER BY sequence",
                )?;
                let mut rows = query.query([session_id.text().as_str()])?;
                let mut text = String::new();
                let mut last = None;
                while let Some(row) = rows.next()? {
                    if last.is_some() {
                        text.push('\n');
                    }
                    text.push_str(&row.get::<_, String>(1)?);
                    last = Some(row.get::<_, i64>(0)?);
                }
                Ok::<_, SessionSendError>(last.map(|sequence| (sequence, text)))
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let Some((sequence, text)) = batch else {
            self.notes.clear(session_id, revision);
            return Ok(None);
        };
        Ok(Some(DeliveryNotes {
            text,
            acknowledge: Box::pin(async move {
                let _hold = hold;
                // If the receipt write fails, retry that write before handing out another batch.
                if let Some(sender) = lock(&self.notes.senders).get_mut(&session_id) {
                    sender.accepted_through = sequence;
                }
                self.forget_notes(session_id, sequence).await?;
                self.notes.clear(session_id, revision);
                Ok(())
            }),
        }))
    }

    async fn forget_notes(&self, session_id: SessionId, sequence: i64) -> Result<(), DriverError> {
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "DELETE FROM session_delivery_notes WHERE session_id = ?1 AND sequence <= ?2",
                ),
                bindings: StatementBindings::Positional(vec![
                    session_id.to_string().into(),
                    sequence.into(),
                ]),
                expected_row_count: None,
            }])
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(())
    }
}
