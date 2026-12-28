//! A received message belongs to the first visible delivery, even if a paused
//! queue on an earlier page holds its words. Sender tool calls own their own hits.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde_json::{Map, Value};
use sidekicks_contracts::event::envelope::EventEnvelopeType;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageKind, SessionWaitEnd};
use sidekicks_std::number::LocalNumberFormat;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, json_object_column, unsigned_integer_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use crate::directory::lookups::{SessionLabels, listed_titles};

/// Only a standalone receiving row can be a separate Find hit. A later
/// acknowledgment merges with that same row in the loaded transcript.
pub(crate) static DELIVERY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "json_extract(event.payload, '$.targetSessionId') = event.session_id
          AND json_extract(event.payload, '$.sourceSessionId') != event.session_id
          AND json_type(event.payload, '$.sourceName') = 'text'
          AND json_type(event.payload, '$.sourceSessionId') = 'text'
          AND json_type(event.payload, '$.toolCallId') IS NULL
          AND json_extract(event.payload, '$.senderOrigin') NOT IN ('webhook','requestWatch')
          AND json_extract(event.payload, '$.state') IN ('delivered','replied')
          AND json_extract(event.payload, '$.messageId') = event.correlation_id
          AND NOT EXISTS (
              SELECT 1 FROM session_events AS earlier
               WHERE earlier.session_id = event.session_id AND earlier.type = event.type
                 AND earlier.correlation_id = event.correlation_id
                 AND earlier.sequence < event.sequence AND {readable}
                 AND CASE WHEN json_valid(earlier.payload) THEN
                  json_extract(earlier.payload, '$.sourceSessionId')
                       = json_extract(event.payload, '$.sourceSessionId')
                  AND json_extract(earlier.payload, '$.targetSessionId') = event.session_id
                  AND json_extract(earlier.payload, '$.messageId') = event.correlation_id
                  AND json_extract(earlier.payload, '$.state') IN ('delivered','replied') END)",
        readable = readable_event_sql("earlier"),
    )
});

/// Restore a readable event's incoming message before sizing the window or stream frame.
/// The event's own sequence bounds the lookup even when the queue is outside the page.
pub fn restore(
    reader: &Connection,
    event_type: &EventEnvelopeType,
    session: &SessionId,
    sequence: i64,
    payload: &mut Map<String, Value>,
) -> rusqlite::Result<()> {
    if event_type.as_str() != SessionEventType::SessionToolUpdated.as_str() {
        return Ok(());
    }
    restore_message(reader, session.text().as_str(), sequence, payload)
}

fn restore_message(
    reader: &Connection,
    session: &str,
    sequence: i64,
    payload: &mut Map<String, Value>,
) -> rusqlite::Result<()> {
    static MESSAGE_BODY: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT original.payload FROM session_events AS original
         WHERE original.session_id = @session AND original.type = @type
           AND original.correlation_id = @message AND {}
           AND json_extract(original.payload, '$.messageId') = @message
           AND json_extract(original.payload, '$.sourceSessionId') = @source
           AND json_extract(original.payload, '$.targetSessionId') = @session
           AND json_type(original.payload, '$.content') IS NOT NULL
         ORDER BY original.sequence LIMIT 1",
            readable_event_sql("original")
        )
    });
    if payload.contains_key("content")
        || !matches!(
            payload.get("state").and_then(Value::as_str),
            Some("queued" | "delivered" | "replied")
        )
        || payload.get("targetSessionId").and_then(Value::as_str) != Some(session)
    {
        return Ok(());
    }
    let original = reader
        .prepare_cached(&MESSAGE_BODY)?
        .query_row(
            named_params! {
                "@session": session,
                "@type": SessionEventType::SessionToolUpdated.as_str(),
                "@read_bound": sequence,
                "@message": payload.get("messageId").and_then(Value::as_str),
                "@source": payload.get("sourceSessionId").and_then(Value::as_str),
            },
            |row| json_object_column(row, 0),
        )
        .optional()?;
    if let Some(mut original) = original {
        for member in ["content", "attachments"] {
            if let Some(value) = original.remove(member) {
                payload.insert(member.to_owned(), value);
            }
        }
    }
    Ok(())
}

/// Recheck only the deliveries whose live sender label differs from the stored
/// snapshot, and file counts that can be affected by the requested locale.
pub(crate) fn current_labels(
    reader: &Connection,
    session: &SessionId,
    bound: i64,
    counts: bool,
) -> rusqlite::Result<HashMap<u64, String>> {
    static SENDERS: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT event.rowid, json_extract(event.payload,'$.sourceSessionId'),
                json_extract(event.payload,'$.sourceName'),
                json_extract(event.payload,'$.senderOrigin') = 'hosted',
                @counts AND (json_array_length(event.payload, '$.attachments') > 0
                             OR json_type(event.payload, '$.content') IS NULL)
           FROM session_events AS event
          WHERE event.session_id = @session AND event.type = @kind AND {readable}
            AND CASE WHEN json_valid(event.payload) THEN
                (@counts OR json_extract(event.payload,'$.senderOrigin') = 'hosted')
                AND {delivery} END",
            readable = readable_event_sql("event"),
            delivery = *DELIVERY_SQL
        )
    });
    let mut statement = reader.prepare_cached(&SENDERS)?;
    let mut rows = statement.query(named_params! {
        "@session": session.text().as_str(),
        "@kind": SessionEventType::SessionToolUpdated.as_str(),
        "@read_bound": bound,
        "@counts": counts,
    })?;
    let mut changed = HashMap::new();
    let mut hosted = HashMap::new();
    while let Some(row) = rows.next()? {
        let key = unsigned_integer_column(row, 0)?;
        let name: String = row.get(2)?;
        let recheck_count: bool = row.get(4)?;
        if row.get::<_, bool>(3)? {
            let sender: String = row.get(1)?;
            hosted
                .entry((sender, name))
                .or_insert_with(Vec::new)
                .push((key, recheck_count));
        } else if recheck_count {
            changed.insert(key, name);
        }
    }
    let senders = hosted
        .keys()
        .map(|(sender, _)| sender.as_str())
        .collect::<HashSet<_>>();
    let snapshots = hosted
        .keys()
        .map(|(_, name)| name.as_str())
        .collect::<HashSet<_>>();
    let titles = listed_titles(reader, &senders, &snapshots)?;
    let labels: SessionLabels<'_> = titles
        .iter()
        .map(|(id, title)| (id.as_str(), title.as_str()))
        .collect();
    for ((sender, name), rows) in hosted {
        let label = labels.label((&sender, titles.get(&sender).unwrap_or(&name)));
        for (key, recheck_count) in rows {
            if recheck_count || label != name {
                changed.insert(key, label.clone());
            }
        }
    }
    Ok(changed)
}

/// Only the words of a visible delivery belong to Find. The transport
/// addresses, turn metadata and hop chain remain internal.
pub(crate) fn find_text(
    reader: &Connection,
    mut payload: Map<String, Value>,
    sequence: i64,
    current: Option<&str>,
    numbers: &LocalNumberFormat,
) -> rusqlite::Result<String> {
    let Some(session) = payload
        .get("targetSessionId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(String::new());
    };
    restore_message(reader, &session, sequence, &mut payload)?;
    let Some(content) = payload.remove("content") else {
        return Ok(String::new());
    };
    let content: SessionMessageKind = serde_json::from_value(content).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            Box::new(StoredJsonFault::from(error)),
        )
    })?;
    let name = current
        .or_else(|| payload.get("sourceName").and_then(Value::as_str))
        .unwrap_or_default();
    let peer = format!("@{name}");
    let files = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut text = match content {
        SessionMessageKind::Message { body, .. } | SessionMessageKind::Answer { body } => {
            let mut text = format!("SessionSend\nfrom {peer}");
            detail(&mut text, &body);
            text.push_str("\nDelivered");
            if !files.is_empty() {
                let count = numbers.count(files.len() as u64);
                let unit = if files.len() == 1 { "file" } else { "files" };
                detail(&mut text, &format!("{count} {unit}"));
            }
            if !body.is_empty() {
                text.push('\n');
                text.push_str(&body);
            }
            text
        }
        SessionMessageKind::WakeUp(end) => {
            let (state, details, failed) = match end {
                SessionWaitEnd::NotFound {} => ("not found", String::new(), true),
                SessionWaitEnd::Deleted {} => ("deleted", String::new(), true),
                SessionWaitEnd::Failed { notice } => ("failed", notice, true),
                SessionWaitEnd::NeedsPerson { what } => ("is waiting on you", what, false),
                SessionWaitEnd::Finished { answer } => ("finished", answer, false),
            };
            let mut text = format!("SessionWait\n{peer}\n");
            if failed {
                text.push_str("Failed\n");
            }
            write!(text, "{peer} {state}").expect("writing to a String cannot fail");
            detail(&mut text, &details);
            text
        }
        SessionMessageKind::TaskResult { .. }
        | SessionMessageKind::Reminder { .. }
        | SessionMessageKind::Webhook(_)
        | SessionMessageKind::RequestUpdate { .. } => return Ok(String::new()),
    };
    for file in files.iter().filter_map(Value::as_str) {
        text.push('\n');
        text.push_str(file);
    }
    Ok(text)
}

fn detail(line: &mut String, words: &str) {
    if !words.is_empty() {
        line.push_str(" · ");
        line.push_str(words);
    }
}
