//! Bind local requests to their first handoff, including endpoints without a session log.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{
    SessionMessageKind, SessionMessageOrigin, SessionMessageState, SessionMessageUpdatedPayload,
};
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use super::paused_queue::{TerminalReceiver, is_open_send, open_send_statement};

/// A hosted caller keeps its receipt even if the target no longer exists.
pub const PURGE: &str = "DELETE FROM session_local_receipts WHERE source_session_id = @sessionId";

/// Remove the private disposition when either endpoint is erased.
pub const PURGE_TERMINAL: &str = "DELETE FROM session_terminal_receipts
    WHERE source_session_id = @sessionId OR target_session_id = @sessionId";

/// Who can read a background task and where its single notification belongs.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct TaskCaller {
    /// The original run, including a helper's own run.
    pub run: RunId,
    /// The exact conversation that admitted the call.
    pub conversation: SessionId,
    /// A terminal's provider owns its private route and its result.
    pub terminal: Option<ProviderId>,
    /// A child receives the result only on its own hook.
    pub child: bool,
}

/// A start claims its delivery key before creation. Only an admitted request
/// has a message receipt, possibly in the receiving session alone.
pub struct Submission {
    /// Original caller.
    pub source: SessionId,
    /// Original recipient after choosing or creating it.
    pub target: Option<SessionId>,
    /// Canonical operation and arguments, including the actor.
    pub digest: String,
    /// The key given to session creation or fork.
    pub creation_key: Option<ClientUuid>,
    /// The original start answer, independent of later edits.
    pub created: Option<String>,
    /// The selected checkout while waiting to submit the first prompt.
    pub checkout: Option<String>,
    /// Only a question keeps an original caller alongside its copy id.
    pub question: Option<TaskCaller>,
    /// Whether a first message receipt committed or a question's notification was claimed.
    pub admitted: bool,
}

/// Check for a conflicting session message before admitting an ordinary queue item.
pub fn addressed(
    reader: &Connection,
    source: SessionId,
    key: &ClientUuid,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM session_local_receipts
        WHERE message_id = ?1 AND source_session_id = ?2)",
        )?
        .query_row([key.as_str(), source.text().as_str()], |row| row.get(0))
}

/// Look up the original route before resolving a name or opening another waiter.
pub fn submission(reader: &Connection, id: QueueItemId) -> rusqlite::Result<Option<Submission>> {
    reader
        .prepare_cached(
            "SELECT source_session_id, target_session_id, request_digest,
            creation_key, creation_result, checkout, admitted, question
        FROM session_local_receipts WHERE message_id = ?1",
        )?
        .query_row([id.to_string()], |row| {
            Ok(Submission {
                source: text_column(row, 0, |text| SessionId::new(&text))?,
                target: optional_text_column(row, 1, |text| SessionId::new(&text))?,
                digest: row.get(2)?,
                creation_key: optional_text_column(row, 3, ClientUuid::new)?,
                created: row.get(4)?,
                checkout: row.get(5)?,
                admitted: row.get(6)?,
                question: optional_text_column(row, 7, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?,
            })
        })
        .optional()
}

/// Recover the hosted caller's own settled wait. A reused call id alone
/// cannot name an answer, and a terminal caller has no transcript here.
pub fn wait_result(
    reader: &Connection,
    send: &SessionMessageUpdatedPayload,
    bound: i64,
) -> rusqlite::Result<Option<String>> {
    let (Some(run), Some(tool)) = (send.run_id, &send.tool_call_id) else {
        return Ok(None);
    };
    let row: Option<SessionToolUpdatedPayload> = reader
        .prepare_cached(&format!(
            "SELECT payload FROM session_events AS answer
         WHERE correlation_id=@id AND session_id=@session AND type=@type AND {}
           AND json_extract(payload, '$.runId')=@run AND json_extract(payload, '$.toolCallId')=@tool
           AND json_type(payload, '$.messageId') IS NULL
         ORDER BY sequence LIMIT 1",
            readable_event_sql("answer")
        ))?
        .query_row(
            rusqlite::named_params! {
                "@id": &send.message_id,
                "@session": &send.source_session_id,
                "@type": SessionEventType::SessionToolUpdated.as_str(),
                "@read_bound": bound,
                "@run": run.text().as_str(),
                "@tool": tool.as_str(),
            },
            |row| {
                text_column(row, 0, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })
            },
        )
        .optional()?;
    Ok(row.and_then(|row| {
        let mut result = row.result?;
        if let Some(body) = row.body {
            result.push('\n');
            result.push_str(&body);
        }
        Some(result)
    }))
}

/// A start reserves before creation. Other sends claim their key with the queued event.
/// An intervening ordinary or child send rolls back the entire admission.
pub fn claim(
    id: QueueItemId,
    source: SessionId,
    digest: &str,
    destination: Destination<'_>,
) -> WriteStatement {
    let (target, key, question) = match destination {
        Destination::Start(key) => (None, Some(key.as_str()), None),
        Destination::Send(target) => (Some(target.to_string()), None, None),
        Destination::Question(caller) => (Some(source.to_string()), None, Some(caller)),
    };
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO session_local_receipts
          (message_id,source_session_id,target_session_id,request_digest,
           creation_key,question,admitted)
          SELECT @id,@source,@target,@digest,@key,@question,
                 @target IS NOT NULL AND @question IS NULL
          WHERE NOT EXISTS (SELECT 1 FROM queue_items
             WHERE session_id=@source AND client_idempotency_key=@id)
          AND NOT EXISTS (SELECT 1 FROM session_restore_resends
             WHERE session_id=@source AND client_idempotency_key=@id)
          AND NOT EXISTS (SELECT 1 FROM session_peer_deliveries WHERE message_id=@id)",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", &id.to_string()),
            text_binding("@source", source.text().as_str()),
            text_binding("@digest", digest),
            nullable_text_binding("@target", target.as_deref()),
            nullable_text_binding("@key", key),
            nullable_text_binding("@question", question),
        ]),
        expected_row_count: Some(1),
    }
}

/// Only a start can reserve a key before it knows its destination.
#[derive(Clone, Copy)]
pub enum Destination<'a> {
    /// An existing receiving session.
    Send(SessionId),
    /// A creation or fork with its own key.
    Start(&'a ClientUuid),
    /// The serialized task caller of a single disposable copy.
    Question(&'a str),
}

/// Claim the only notification with its local queue write, or before terminal handoff.
pub fn finish_question(source: SessionId, id: QueueItemId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_local_receipts SET admitted=1
             WHERE message_id=@id AND source_session_id=@source
               AND question IS NOT NULL AND admitted=0",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", &id.to_string()),
            text_binding("@source", source.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Only hosted leads can receive a notification after a restart.
pub fn pending_questions(reader: &Connection) -> rusqlite::Result<Vec<(SessionId, QueueItemId)>> {
    reader
        .prepare_cached(
            "SELECT source_session_id, message_id FROM session_local_receipts
         WHERE question IS NOT NULL AND admitted=0
           AND json_extract(question,'$.child')=0 AND json_extract(question,'$.terminal') IS NULL
         ORDER BY message_id",
        )?
        .query_map([], |row| {
            Ok((
                text_column(row, 0, |text| SessionId::new(&text))?,
                text_column(row, 1, |text| QueueItemId::new(&text))?,
            ))
        })?
        .collect()
}

/// Save the creation result and first checkout before staging files.
pub fn created(
    id: QueueItemId,
    key: &ClientUuid,
    target: SessionId,
    result: &str,
    checkout: Option<&str>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_local_receipts SET target_session_id=@target,
            creation_result=@result, checkout=@checkout
            WHERE message_id=@id AND creation_key=@key AND target_session_id IS NULL",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", &id.to_string()),
            text_binding("@key", key.as_str()),
            text_binding("@target", target.text().as_str()),
            text_binding("@result", result),
            nullable_text_binding("@checkout", checkout),
        ]),
        expected_row_count: Some(1),
    }
}

/// Only this unchanged start and original recipient can admit the first prompt.
pub fn admit_start(id: QueueItemId, target: SessionId, digest: &str) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_local_receipts SET admitted=1, checkout=NULL
            WHERE message_id=@id AND request_digest=@digest AND target_session_id=@target
            AND admitted=0 AND creation_result IS NOT NULL",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", &id.to_string()),
            text_binding("@digest", digest),
            text_binding("@target", target.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// A terminal-only delivery has no event on either endpoint. Only its original
/// route may consume the disposition. A different route cannot insert the same id.
pub fn terminal(
    reader: &Connection,
    message: &str,
    source: SessionId,
    target: SessionId,
    origin: SessionMessageOrigin,
) -> rusqlite::Result<Option<(WireInstant, SessionMessageState)>> {
    let receipt = reader
        .prepare_cached(
            "SELECT created_at, terminal_state FROM session_terminal_receipts
         WHERE message_id=?1 AND source_session_id=?2 AND target_session_id=?3",
        )?
        .query_row(
            [message, source.text().as_str(), target.text().as_str()],
            |row| {
                let (sender, state): (SessionMessageOrigin, SessionMessageState) =
                    text_column(row, 1, |text| {
                        serde_json::from_str(&text).map_err(StoredJsonFault::from)
                    })?;
                Ok((text_column(row, 0, WireInstant::try_from)?, sender, state))
            },
        )
        .optional()?;
    Ok(receipt.and_then(|(time, sender, state)| (sender == origin).then_some((time, state))))
}

/// Commit a terminal disposition and its place in the ordinary provider follow-up
/// index together. The provider already owns the words, including any answer.
pub fn terminal_progress(
    mut send: SessionMessageUpdatedPayload,
    time: &WireInstant,
    initial: bool,
    receiver: Option<&TerminalReceiver>,
) -> Result<Vec<WriteStatement>, serde_json::Error> {
    let id = send.message_id.as_str();
    let mut bindings = vec![
        text_binding("@id", id),
        text_binding("@source", &send.source_session_id),
        text_binding("@target", send.target_session_id.text().as_str()),
        text_binding(
            "@state",
            &serde_json::to_string(&(send.sender_origin, send.state))?,
        ),
    ];
    let sql = if initial {
        bindings.push(text_binding("@time", time.as_str()));
        "INSERT INTO session_terminal_receipts
         (message_id,source_session_id,target_session_id,created_at,terminal_state)
         VALUES(@id,@source,@target,@time,@state)"
    } else {
        "UPDATE session_terminal_receipts SET terminal_state=@state WHERE message_id=@id
         AND source_session_id=@source AND target_session_id=@target"
    };
    let mut writes = vec![
        WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        },
        open_send_statement(&send, id, id, receiver),
    ];
    if is_open_send(&send) {
        // Terminal display labels can be previews of a private first message.
        send.source_name.clone_from(&send.source_session_id);
        send.target_name = send.target_session_id.to_string();
        send.reason = None;
        send.attachments.clear();
        send.content = match send.content {
            Some(SessionMessageKind::Message {
                sender_level,
                hop_chain,
                ..
            }) => Some(SessionMessageKind::Message {
                sender_level,
                hop_chain,
                body: String::new(),
            }),
            _ => None,
        };
        writes.push(WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE session_open_sends SET terminal_route=@route
              WHERE message_id=@id AND source_event_id=@id AND latest_event_id=@id",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", id),
                text_binding("@route", &serde_json::to_string(&send)?),
            ]),
            expected_row_count: Some(1),
        });
    }
    Ok(writes)
}
