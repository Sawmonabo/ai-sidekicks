//! Delivery outcomes can reach a running turn. Posted results wait for a prompt. The queue is
//! written with the event. Only the senders that have work need a read at a tool boundary.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use rusqlite::named_params;
use sidekicks_agent::tools::session::send::SessionSendResult;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::run::events::WorkflowResultsPostedPayload;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::redaction::cap_text;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::terminal::READ_PAGE_MAX_BYTES;
use sidekicks_provider::driver::session_messages::workflow_result_text;
use sidekicks_provider::port::session_message_reading_publisher::{
    DeliveryBoundary, DeliveryNotes, NoteProof, NoteReceipt, NoteSubmission,
};
use sidekicks_session::messaging::delivery_note;
use sidekicks_session::messaging::paused_queue::MessageSource;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, json_list_value};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use super::SessionMessageService;
use super::send::SessionSendError;
use super::states::SendContext;

// Bound both the number of small outcomes and the number of files resolved in one handoff.
const BATCH_LIMIT: usize = 32;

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
    retry: Option<(String, NoteReceipt)>,
    checked_through: i64,
}

enum Note {
    Outcome(String),
    Workflow(WorkflowResultsPostedPayload),
    Reference(WorkflowRunId),
}

static READ_NOTES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT pending.sequence, substr(pending.note, 1, @bytes + 1),
              CASE WHEN length(CAST(posted.payload AS BLOB)) <= @bytes
                     AND json_array_length(posted.payload, '$.files') <= @count
                   THEN posted.payload END,
              json_extract(posted.payload, '$.workflowRunId')
       FROM session_delivery_notes AS pending
       LEFT JOIN session_events AS posted
         ON posted.id = pending.workflow_event_id
        AND posted.session_id = pending.session_id AND posted.type = '{}'
        AND posted.causation_id IS NULL AND posted.historical = 0 AND {}
        AND json_extract(posted.payload, '$.sessionId') = pending.session_id
      WHERE pending.session_id = @session AND pending.submission IS NULL
        AND (pending.note IS NOT NULL OR (@prompt AND posted.id IS NOT NULL))
      ORDER BY pending.sequence LIMIT @count",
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

    fn clear(
        &self,
        session_id: SessionId,
        revision: u64,
        boundary: DeliveryBoundary,
        recheck: bool,
    ) {
        let mut senders = lock(&self.senders);
        if let Some(sender) = senders.get_mut(&session_id)
            && sender.revision == revision
        {
            if recheck || (boundary == DeliveryBoundary::Tool && sender.prompt) {
                sender.tool = false;
                sender.prompt = true;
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
                                                  OR submission IS NOT NULL
                     FROM session_delivery_notes
                     WHERE submission IS NULL OR json_extract(submission, '$.check')",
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

    /// Reserve a bounded batch on the actual input before any bytes leave the driver.
    /// A failed read or reservation leaves every note pending.
    pub(super) async fn claim_notes(
        &self,
        session_id: SessionId,
        submission: NoteSubmission,
    ) -> Result<Option<DeliveryNotes<'_>>, DriverError> {
        let boundary = submission.boundary;
        // An earlier steer can still be waiting on its echo. Never hold up a later prompt.
        let Ok(hold) = self.notes.claims.try_acquire(session_id) else {
            return Ok(None);
        };
        let Some((revision, retry, checked_through)) =
            lock(&self.notes.senders).get(&session_id).map(|sender| {
                (
                    sender.revision,
                    sender.retry.clone(),
                    sender.checked_through,
                )
            })
        else {
            return Ok(None);
        };
        if let Some((claim, receipt)) = retry {
            self.settle_notes(session_id, &claim, receipt).await?;
        }
        if boundary == DeliveryBoundary::Prompt {
            self.check_claims(session_id, &submission, checked_through)
                .await?;
        }
        let damage = Arc::clone(&self.directory.read_damaged_from_sequence);
        let (notes, ids, recheck) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let mut query = reader.prepare(&READ_NOTES)?;
                let mut rows = query.query(named_params! {
                    "@session": session_id.text().as_str(),
                    "@prompt": boundary == DeliveryBoundary::Prompt,
                    "@read_bound": session_read_bound(&*damage, &session_id, None),
                    "@count": BATCH_LIMIT,
                    "@bytes": READ_PAGE_MAX_BYTES,
                })?;
                let mut notes = Vec::new();
                let mut ids = Vec::new();
                let mut bytes = 0;
                while let Some(row) = rows.next()? {
                    let note = if let Some(words) = row.get::<_, Option<String>>(1)? {
                        bytes += words.len();
                        Note::Outcome(words)
                    } else if let Some(value) = row.get::<_, Option<String>>(2)? {
                        bytes += value.len();
                        let result: WorkflowResultsPostedPayload = serde_json::from_str(&value)
                            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
                        if ids.len() + result.files.len() > BATCH_LIMIT {
                            break;
                        }
                        ids.extend(result.files.iter().map(|file| file.artifact_id));
                        Note::Workflow(result)
                    } else {
                        Note::Reference(text_column(row, 3, |id| WorkflowRunId::new(&id))?)
                    };
                    notes.push((row.get::<_, i64>(0)?, note));
                    if bytes >= READ_PAGE_MAX_BYTES {
                        break;
                    }
                }
                // Another conversation may own the unresolved batch. Keep its prompt hint
                // through a provider switch and through any number of intervening tool calls.
                let recheck = notes.is_empty()
                    && reader.query_row(
                        "SELECT EXISTS (SELECT 1 FROM session_delivery_notes
                      WHERE session_id = ?1 AND json_extract(submission, '$.check'))",
                        [session_id.text().as_str()],
                        |row| row.get::<_, bool>(0),
                    )?;
                Ok::<_, SessionSendError>((notes, ids, recheck))
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        if notes.is_empty() {
            self.notes.clear(session_id, revision, boundary, recheck);
            return Ok(None);
        }
        // Resolve at most one batch. Missing files get the usual markers.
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
        let mut sequences = Vec::new();
        let budget = submission.available_bytes.min(READ_PAGE_MAX_BYTES);
        let mut room = budget;
        for (sequence, note) in notes {
            let words = match note {
                // A JSON string uses at most six bytes per scalar after escaping. Keep
                // a marked excerpt of an exceptional notice so it cannot block the queue.
                Note::Outcome(words) if encoded_bytes(&words) > budget => {
                    // Wait for the next input if even an identifying excerpt won't fit.
                    if budget / 6 < 256 {
                        break;
                    }
                    cap_text(words, budget / 6)
                }
                Note::Outcome(words) => words,
                Note::Reference(id) => workflow_reference(id),
                Note::Workflow(result) => {
                    let (own, rest) = remaining.split_at(result.files.len());
                    remaining = rest;
                    let words = workflow_result_text(&result, own);
                    if encoded_bytes(&words) > budget {
                        workflow_reference(result.workflow_run_id)
                    } else {
                        words
                    }
                }
            };
            let separator = if text.is_empty() { "" } else { "\n" };
            let size = encoded_bytes(&words) + encoded_bytes(separator);
            if size > room {
                break;
            }
            text.push_str(separator);
            text.push_str(&words);
            sequences.push(sequence);
            room -= size;
        }
        if text.is_empty() {
            return Ok(None);
        }
        let claim = serde_json::json!({
            "id": mint_uuid_v7(),
            "provider": submission.provider,
            "conversation": submission.conversation,
            "input": submission.input,
            "digest": NoteProof::digest(&text),
            "check": submission.receipts.is_some(),
        })
        .to_string();
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE session_delivery_notes SET submission = ?1
                 WHERE session_id = ?2 AND submission IS NULL
                   AND sequence IN (SELECT value FROM json_each(?3))",
                ),
                bindings: StatementBindings::Positional(vec![
                    claim.clone().into(),
                    session_id.to_string().into(),
                    json_list_value(&sequences),
                ]),
                expected_row_count: Some(sequences.len()),
            }])
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(Some(DeliveryNotes {
            text,
            settle: Box::new(move |receipt| {
                Box::pin(async move {
                    let _hold = hold;
                    self.settle_notes(session_id, &claim, receipt).await
                })
            }),
        }))
    }

    // Never infer acceptance from a different conversation's history, or just a matching
    // message id. A retry may have used that id without the notes.
    async fn check_claims(
        &self,
        session: SessionId,
        submission: &NoteSubmission,
        checked_through: i64,
    ) -> Result<(), DriverError> {
        let Some(receipts) = &submission.receipts else {
            return Ok(());
        };
        let thread = submission.conversation.clone();
        let provider = submission.provider.clone();
        let pending = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare(
                    "SELECT submission, json_extract(submission, '$.input'),
                         json_extract(submission, '$.digest'), MIN(sequence) AS first_note
                 FROM session_delivery_notes
                 WHERE session_id = ?1 AND submission IS NOT NULL
                   AND json_extract(submission, '$.check')
                   AND json_extract(submission, '$.provider') = ?2
                   AND json_extract(submission, '$.conversation') = ?3
                 GROUP BY submission
                 ORDER BY first_note <= ?4, first_note LIMIT ?5",
                )?;
                let rows = statement.query_map(
                    rusqlite::params![
                        session.to_string(),
                        provider.as_str(),
                        thread,
                        checked_through,
                        BATCH_LIMIT
                    ],
                    |row| {
                        Ok((
                            (row.get::<_, String>(0)?, row.get::<_, i64>(3)?),
                            NoteProof {
                                input: row.get(1)?,
                                digest: row.get(2)?,
                            },
                        ))
                    },
                )?;
                Ok::<_, SessionSendError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let Some(((_, last), _)) = pending.last() else {
            return Ok(());
        };
        // Advance even when the history read is incomplete. A permanently uncertain
        // batch must not prevent later inputs from ever being verified.
        if let Some(sender) = lock(&self.notes.senders).get_mut(&session) {
            sender.checked_through = *last;
        }
        let (claims, proofs): (Vec<_>, Vec<_>) = pending.into_iter().unzip();
        let results = match receipts.check(&submission.conversation, proofs).await {
            Ok(results) => results,
            Err(error) => {
                tracing::warn!(
                    error = &sidekicks_ipc::redaction::RedactedError::new(&error)
                        as &(dyn std::error::Error + 'static),
                    "could not verify a previous delivery of session notes"
                );
                return Ok(());
            }
        };
        for ((claim, _), receipt) in claims.into_iter().zip(results) {
            self.settle_notes(session, &claim, receipt).await?;
        }
        Ok(())
    }

    // The claim names exactly the rows included. Interleaved prompt-only posts stay queued.
    async fn settle_notes(
        &self,
        session: SessionId,
        claim: &str,
        receipt: NoteReceipt,
    ) -> Result<(), DriverError> {
        let sql = match receipt {
            NoteReceipt::Accepted => {
                "DELETE FROM session_delivery_notes
                WHERE session_id = ?1 AND submission = ?2"
            }
            NoteReceipt::Refused => {
                "UPDATE session_delivery_notes SET submission = NULL
                WHERE session_id = ?1 AND submission = ?2"
            }
            NoteReceipt::Unconfirmed => return Ok(()),
        };
        if let Some(sender) = lock(&self.notes.senders).get_mut(&session) {
            sender.retry = Some((claim.to_owned(), receipt));
        }
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(sql),
                bindings: StatementBindings::Positional(vec![
                    session.to_string().into(),
                    claim.to_owned().into(),
                ]),
                expected_row_count: None,
            }])
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        if let Some(sender) = lock(&self.notes.senders).get_mut(&session) {
            sender.retry = None;
        }
        Ok(())
    }
}

fn encoded_bytes(words: &str) -> usize {
    json_utf8_byte_length(&words).expect("a string is valid JSON") - 2
}

fn workflow_reference(run: WorkflowRunId) -> String {
    format!("Workflow result for run {run} is too large to include. See its post in this session.")
}
