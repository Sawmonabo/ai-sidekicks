//! Delivery outcomes can reach a running turn. Posted results wait for a prompt. The queue is
//! written with the event. Only the senders that have work need a read at a tool boundary.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use rusqlite::named_params;
use sidekicks_agent::tools::session::send::SessionSendResult;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_contracts::workflow::run::events::WorkflowResultsPostedPayload;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::workflow_result_text;
use sidekicks_provider::port::session_message_reading_publisher::{
    DeliveryBoundary, DeliveryNotes,
};
use sidekicks_session::messaging::delivery_note;
use sidekicks_session::messaging::paused_queue::MessageSource;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, json_list_value};
use sidekicks_store::database::stored_column::{StoredJsonFault, text_column};
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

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
    tool: bool,
    prompt: bool,
    accepted: Option<Arc<[i64]>>,
}

enum Note {
    Outcome(String),
    Workflow(WorkflowResultsPostedPayload),
}

static READ_NOTES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT pending.sequence, pending.note, posted.payload
       FROM session_delivery_notes AS pending
       LEFT JOIN session_events AS posted
         ON posted.id = pending.workflow_event_id
        AND posted.session_id = pending.session_id AND posted.type = '{}'
        AND posted.causation_id IS NULL AND {}
      WHERE pending.session_id = @session
        AND (pending.note IS NOT NULL OR (@prompt AND posted.id IS NOT NULL))
      ORDER BY pending.sequence",
        SessionEventType::WorkflowResultsPosted.as_str(),
        readable_event_sql("posted")
    )
});

impl PendingNotes {
    /// A posted result alone never starts a tool-boundary handoff.
    pub(super) fn has(&self, session_id: SessionId, boundary: DeliveryBoundary) -> bool {
        lock(&self.senders).get(&session_id).is_some_and(|sender| {
            sender.tool || (boundary == DeliveryBoundary::Prompt && sender.prompt)
        })
    }

    pub(super) fn mark(&self, session_id: SessionId, boundary: DeliveryBoundary) {
        let mut senders = lock(&self.senders);
        let sender = senders.entry(session_id).or_default();
        sender.revision += 1;
        match boundary {
            DeliveryBoundary::Prompt => sender.prompt = true,
            DeliveryBoundary::Tool => sender.tool = true,
        }
    }

    fn clear(&self, session_id: SessionId, revision: u64, boundary: DeliveryBoundary) {
        let mut senders = lock(&self.senders);
        if let Some(sender) = senders.get_mut(&session_id)
            && sender.revision == revision
        {
            if boundary == DeliveryBoundary::Tool && sender.prompt {
                sender.tool = false;
                sender.accepted = None;
            } else {
                senders.remove(&session_id);
            }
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
        Some(delivery_note(
            context.source.peer_id()?,
            &result.to_string(),
        ))
    }

    /// Make a committed note visible without waking the sender.
    pub(super) fn notify_sender(&self, context: &SendContext, state: SessionMessageState) {
        if !matches!(
            state,
            SessionMessageState::Sent | SessionMessageState::Replied
        ) {
            if let MessageSource::Hosted(sender) = context.source {
                self.notes.mark(sender, DeliveryBoundary::Tool);
            }
        }
    }

    /// Discard the in-memory hint after the purge removes the sender's durable notes.
    pub(crate) fn forget_sender_notes(&self, session_id: SessionId) {
        lock(&self.notes.senders).remove(&session_id);
    }

    /// Restore only the pending senders. The words stay on disk until a turn needs them.
    pub(crate) async fn recover_notes(
        &self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pending = self
            .directory
            .pool
            .read(ReadLength::Short, |reader| {
                let mut query = reader.prepare(
                    "SELECT DISTINCT session_id, workflow_event_id IS NOT NULL
                     FROM session_delivery_notes",
                )?;
                let rows = query.query_map([], |row| {
                    let session = text_column(row, 0, |id| SessionId::new(&id))?;
                    let boundary = if row.get::<_, bool>(1)? {
                        DeliveryBoundary::Prompt
                    } else {
                        DeliveryBoundary::Tool
                    };
                    Ok((session, boundary))
                })?;
                Ok::<_, SessionSendError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        for (session_id, boundary) in pending {
            self.notes.mark(session_id, boundary);
        }
        Ok(())
    }

    /// Keep the claim until the provider answers. A refused input leaves every note pending.
    pub(super) async fn claim_notes(
        &self,
        session_id: SessionId,
        boundary: DeliveryBoundary,
    ) -> Result<Option<DeliveryNotes<'_>>, DriverError> {
        let hold = self.notes.claims.acquire(session_id).await;
        let Some((revision, accepted)) = lock(&self.notes.senders)
            .get(&session_id)
            .map(|sender| (sender.revision, sender.accepted.clone()))
        else {
            return Ok(None);
        };
        if let Some(accepted) = accepted {
            self.forget_notes(session_id, &accepted).await?;
        }
        let damage = Arc::clone(&self.directory.read_damaged_from_sequence);
        let (sequences, notes, ids) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let mut query = reader.prepare(&READ_NOTES)?;
                let mut rows = query.query(named_params! {
                    "@session": session_id.text().as_str(),
                    "@prompt": boundary == DeliveryBoundary::Prompt,
                    "@read_bound": session_read_bound(&*damage, &session_id, None),
                })?;
                let mut sequences = Vec::new();
                let mut notes = Vec::new();
                let mut ids = Vec::new();
                while let Some(row) = rows.next()? {
                    let note = if let Some(words) = row.get::<_, Option<String>>(1)? {
                        Note::Outcome(words)
                    } else {
                        let result: WorkflowResultsPostedPayload = text_column(row, 2, |value| {
                            serde_json::from_str(&value).map_err(StoredJsonFault::from)
                        })?;
                        if result.session_id != session_id {
                            return Err(SessionSendError::Internal(
                                "The stored workflow result belongs to another session.".into(),
                            ));
                        }
                        ids.extend(result.files.iter().map(|file| file.artifact_id));
                        Note::Workflow(result)
                    };
                    notes.push(note);
                    sequences.push(row.get::<_, i64>(0)?);
                }
                Ok::<_, SessionSendError>((sequences, notes, ids))
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        if notes.is_empty() {
            self.notes.clear(session_id, revision, boundary);
            return Ok(None);
        }
        // One session-scoped read. The resolver returns a marker in place of a missing file.
        let files = if ids.is_empty() {
            Vec::new()
        } else {
            self.attachments
                .resolve_attachments(session_id, ids)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?
        };
        let mut remaining = files.as_slice();
        let mut text = String::new();
        for note in notes {
            if !text.is_empty() {
                text.push('\n');
            }
            match note {
                Note::Outcome(words) => text.push_str(&words),
                Note::Workflow(result) => {
                    let (own, rest) = remaining.split_at(result.files.len());
                    text.push_str(&workflow_result_text(&result, own));
                    remaining = rest;
                }
            }
        }
        let accepted: Arc<[i64]> = sequences.into();
        Ok(Some(DeliveryNotes {
            text,
            acknowledge: Box::pin(async move {
                let _hold = hold;
                // If the receipt write fails, retry that write before handing out another batch.
                if let Some(sender) = lock(&self.notes.senders).get_mut(&session_id) {
                    sender.accepted = Some(Arc::clone(&accepted));
                }
                self.forget_notes(session_id, &accepted).await?;
                self.notes.clear(session_id, revision, boundary);
                Ok(())
            }),
        }))
    }

    // A tool can take notes on either side of a workflow result. Never retire the gap.
    async fn forget_notes(
        &self,
        session_id: SessionId,
        sequences: &[i64],
    ) -> Result<(), DriverError> {
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "DELETE FROM session_delivery_notes WHERE session_id = ?1
                       AND sequence IN (SELECT value FROM json_each(?2))",
                ),
                bindings: StatementBindings::Positional(vec![
                    session_id.to_string().into(),
                    json_list_value(&sequences),
                ]),
                expected_row_count: None,
            }])
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(())
    }
}
