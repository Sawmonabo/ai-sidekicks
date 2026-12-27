//! Display facts paired with a tool opening. The original identifier and action in the log
//! remain untouched. A later use of the same call id starts another call.

use std::ops::ControlFlow;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, named_params};
use serde::Deserialize;
use sidekicks_contracts::event::envelope::SOURCE_EPOCH_PAYLOAD_KEY;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::row::TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{StoredJsonFault, text_column};
use sidekicks_store::events::content::codec::{StoredBodyPlace, stored_body_place_sql};
use sidekicks_store::events::session::insert::TOOL_CALL_ID_PAYLOAD_KEY;
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use sidekicks_store::transcript::whole_patch::{
    OMITTED_PATCHES_PAYLOAD_KEY, PATCH_OUTPUT_PAYLOAD_KEY,
};

use super::turn_attribution::COMMAND_OPENING_SEQUENCE;

const OPENING: &str = SessionEventType::AgentToolCallInvoked.as_str();
const SESSION: &str = SessionEventType::SessionToolUpdated.as_str();
const COMPLETED: &str = SessionEventType::AgentToolCallCompleted.as_str();
const FAILED: &str = SessionEventType::AgentToolCallFailed.as_str();
const MOVED: &str = SessionEventType::AgentToolCallBackgrounded.as_str();
const ENDED: &str = SessionEventType::AgentCommandEnded.as_str();
const LABEL_EVENTS: [&str; 6] = [OPENING, SESSION, COMPLETED, FAILED, MOVED, ENDED];
const LABEL_INDEX: &str = "idx_tool_display";

/// What a caller needs from one call, including facts the driver could only supply later.
#[derive(Clone, Copy)]
pub(crate) enum Display {
    /// The displayed session call or a label followed by the ordinary tool's arguments.
    Search,
    /// Printed output or the delivery identifying a background answer, for Find alone.
    Output,
    /// A background answer from the exact task that took this opening.
    Answer,
    /// A child's latest action, or a lead's action frozen at the interruption.
    Activity,
}

/// A verified session call replaces both protocol arguments and protocol output.
/// Before approval or for an imported call only its display word may be available.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ToolText {
    /// The resolved session heading and its visible output.
    Session(SessionText),
    /// An ordinary heading still needs the provider arguments.
    Ordinary(String),
}

/// Presentation fields from the call update, excluding addresses and event linkage.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionText {
    word: String,
    #[serde(default)]
    subject: String,
    result: Option<String>,
    body: Option<String>,
    #[serde(default)]
    failed: bool,
    /// The deferred reply is held separately in the task's output.
    pub(crate) task_answer_start: Option<u64>,
}

/// Results without an opening have a row of their own, visible only inside the session.
pub(crate) fn output_types_sql() -> String {
    sql_list_of([COMPLETED, FAILED, ENDED])
}

/// A result can carry a label alone. A patch list is never printed output.
pub(crate) fn printed_output_sql(row: &str) -> String {
    format!(
        "({row}.content_payload IS NOT NULL
          OR json_extract({row}.payload, '$.endCause') IS NOT NULL)
        AND (coalesce(json_array_length({row}.payload, '$.{OMITTED_PATCHES_PAYLOAD_KEY}'), 0) = 0
          OR json_extract({row}.payload, '$.{PATCH_OUTPUT_PAYLOAD_KEY}') = 1)"
    )
}

/// Only events that can change a tool opening's display word, subject or output.
pub(crate) fn changes_sql(alias: &str) -> String {
    format!(
        "{alias}.joins_sequence IS NULL AND {alias}.type IN ({})",
        sql_list_of(LABEL_EVENTS[1..].iter().copied()),
    )
}

/// A handoff repeats the opening's provider name, including for hidden daemon servers.
/// A named result can omit that name. Only a provider-marked MCP opening can learn
/// its server later, and an exact task can supply a missing server on close.
pub(crate) fn same_call_sql(row: &str, held: &str) -> String {
    format!(
        "{row}.session_id = {held}.session_id
        AND {row}.run_id = {held}.run_id
        AND json_extract({row}.payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}')
          = json_extract({held}.payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}')
        AND (json_extract({row}.payload, '$.toolName') = json_extract({held}.payload, '$.toolName')
          OR {held}.type = '{ENDED}'
          OR ({held}.type = '{SESSION}' AND (
              json_extract({row}.payload, '$.action.appToolFamily') = 'session'
              OR json_extract({row}.payload, '$.action.mcpServerPending') = 1))
          OR (json_extract({row}.payload, '$.mcpServerLabel') IS NOT NULL
            AND json_extract({held}.payload, '$.mcpServerLabel') IS NOT NULL
            AND NOT ({row}.type = '{OPENING}' AND {held}.type = '{MOVED}'))
          OR json_extract({row}.payload, '$.taskId') = json_extract({held}.payload, '$.taskId'))
        AND (json_extract({row}.payload, '$.mcpServerLabel')
               IS json_extract({held}.payload, '$.mcpServerLabel')
          OR ({row}.type = '{OPENING}' AND {held}.type <> '{OPENING}'
            AND json_extract({row}.payload, '$.mcpServerLabel') IS NULL
            AND json_extract({row}.payload, '$.action.mcpServerPending') = 1)
          OR ({row}.type = '{OPENING}' AND {held}.type IN ('{COMPLETED}', '{FAILED}')
            AND json_extract({held}.payload, '$.taskId') IS NOT NULL
            AND json_extract({held}.payload, '$.mcpServerLabel') IS NULL)
          OR (json_extract({row}.payload, '$.taskId') = json_extract({held}.payload, '$.taskId')
            AND (json_extract({row}.payload, '$.mcpServerLabel') IS NULL
              OR json_extract({held}.payload, '$.mcpServerLabel') IS NULL)))
        AND (json_extract({row}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}') IS NULL
          OR json_extract({held}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}') IS NULL
          OR json_extract({row}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}')
            = json_extract({held}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}'))"
    )
}

/// Both the outbox and the projections seek within a single run and call id.
pub(crate) fn label_index_sql() -> String {
    format!(
        "CREATE INDEX {LABEL_INDEX} ON session_events(
             session_id, run_id, json_extract(payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}'),
             type, sequence)
          WHERE joins_sequence IS NULL AND json_valid(payload) AND type IN ({});",
        sql_list_of(LABEL_EVENTS),
    )
}

// A stamped result may arrive after a rollback and the reuse of an id in the new epoch.
fn same_call(opening: &str, update: &str) -> String {
    let epoch = format!("json_extract({update}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}')");
    format!(
        "{same_call} AND {opening}.sequence < {update}.sequence
         AND CASE WHEN {epoch} IS NULL THEN TRUE ELSE {epoch} = coalesce(
             json_extract({opening}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}'),
             (SELECT count(*) FROM session_events AS cut
               WHERE cut.session_id = {opening}.session_id AND cut.run_id = {opening}.run_id
                 AND cut.type = '{TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE}'
                 AND cut.sequence < {opening}.sequence AND {readable})) END",
        same_call = same_call_sql(opening, update),
        readable = outside_skipped_ranges_sql("cut"),
    )
}

fn indexed(alias: &str) -> String {
    format!(
        "{alias}.joins_sequence IS NULL AND json_valid({alias}.payload)
         AND {alias}.type IN ({})",
        sql_list_of(LABEL_EVENTS)
    )
}

/// A known server outranks an opening still awaiting its provider metadata.
pub(crate) fn opening_order_sql(opening: &str) -> String {
    format!(
        "json_extract({opening}.payload, '$.mcpServerLabel') IS NOT NULL DESC, {opening}.sequence DESC"
    )
}

/// The opening a late label can change. This is also the only row the search index must revisit.
pub(crate) fn opening_sql(update: &str) -> String {
    format!(
        "CASE WHEN json_valid({update}.payload) THEN (
         SELECT anchor.rowid FROM session_events AS anchor INDEXED BY {LABEL_INDEX}
          WHERE {indexed} AND anchor.type = '{OPENING}' AND {identity} AND {readable}
            AND ({update}.type <> '{ENDED}' OR
                anchor.sequence = json_extract({update}.payload, '$.{COMMAND_OPENING_SEQUENCE}'))
            AND anchor.sequence <
              CASE WHEN {update}.type IN ('{COMPLETED}', '{FAILED}')
                     AND json_extract({update}.payload, '$.taskId') IS NOT NULL THEN (
                SELECT held.sequence FROM session_events AS held INDEXED BY {LABEL_INDEX}
                 WHERE {held_index} AND held.type = '{MOVED}' AND {held_identity}
                   AND {anchor_identity} AND held.sequence < {update}.sequence AND {held_readable}
                   AND json_extract(held.payload, '$.taskId')
                     = json_extract({update}.payload, '$.taskId')
                 ORDER BY held.sequence DESC LIMIT 1) ELSE {update}.sequence END
          ORDER BY {opening_order} LIMIT 1) END",
        opening_order = opening_order_sql("anchor"),
        indexed = indexed("anchor"),
        identity = same_call("anchor", update),
        readable = outside_skipped_ranges_sql("anchor"),
        held_index = indexed("held"),
        held_identity = same_call_sql("held", update),
        anchor_identity = same_call_sql("anchor", "held"),
        held_readable = outside_skipped_ranges_sql("held"),
    )
}

/// Read the word and server separately. A session's own word is authoritative, and a result
/// without a word never displaces the one already reported on the opening.
pub(crate) fn display_sql(opening: &str, display: Display, through: &str) -> String {
    // A named task or a command with a committed opening can outlive a new use of its id.
    let reuse = format!(
        "(SELECT newer.rowid FROM session_events AS newer INDEXED BY {LABEL_INDEX}
           WHERE {indexed} AND newer.type = '{OPENING}' AND {identity} AND {readable}
             AND NOT EXISTS (SELECT 1 FROM session_events AS cut
                  WHERE cut.session_id = first_call.session_id AND cut.run_id = first_call.run_id
                    AND cut.type = '{TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE}'
                    AND cut.sequence BETWEEN first_call.sequence AND newer.sequence
                    AND {cut_readable})
           ORDER BY newer.sequence LIMIT 1)",
        indexed = indexed("newer"),
        identity = same_call("first_call", "newer"),
        readable = readable_event_sql("newer"),
        cut_readable = outside_skipped_ranges_sql("cut"),
    );
    let latest = |condition: &str, before: &str| {
        format!(
            "(SELECT update_row.rowid FROM session_events AS update_row INDEXED BY {LABEL_INDEX}
               WHERE {indexed} AND {condition} AND {identity} AND {readable}
                 AND update_row.sequence > first_call.sequence
                 AND update_row.sequence <= {through} AND update_row.sequence < {before}
                 AND {anchor} = first_call.rowid
               ORDER BY update_row.sequence DESC LIMIT 1)",
            indexed = indexed("update_row"),
            identity = same_call_sql("first_call", "update_row"),
            readable = readable_event_sql("update_row"),
            anchor = opening_sql("update_row"),
        )
    };
    let before = "coalesce(reused.sequence, @read_bound)";
    let session = latest(
        &format!(
            "update_row.type = '{SESSION}'
             AND json_extract(update_row.payload, '$.word') IS NOT NULL"
        ),
        before,
    );
    let background = latest(&format!("update_row.type = '{MOVED}'"), before);
    let result = latest(
        &format!("update_row.type IN ('{COMPLETED}', '{FAILED}')"),
        &format!("CASE WHEN moved.rowid IS NULL THEN {before} ELSE @read_bound END"),
    );
    let word = "coalesce(json_extract(delivery.payload, '$.word'),
                         json_extract(result.payload, '$.toolWord'),
                         json_extract(moved.payload, '$.toolWord'),
                         json_extract(first_call.payload, '$.toolWord'), 'Tool')";
    let server = "CASE WHEN delivery.rowid IS NULL
                  AND json_extract(result.payload, '$.action.appToolFamily') IS NULL
                  AND json_extract(moved.payload, '$.action.appToolFamily') IS NULL
                  AND json_extract(first_call.payload, '$.action.appToolFamily') IS NULL
                  THEN coalesce(json_extract(result.payload, '$.mcpServerLabel'),
                                json_extract(moved.payload, '$.mcpServerLabel'),
                                json_extract(first_call.payload, '$.mcpServerLabel')) END";
    let label = format!("{word} || coalesce(' · ' || ({server}), '')");
    let session_tool = "delivery.rowid IS NOT NULL OR coalesce(
        json_extract(result.payload, '$.action.appToolFamily'),
        json_extract(moved.payload, '$.action.appToolFamily'),
        json_extract(first_call.payload, '$.action.appToolFamily')) = 'session'";
    let mut message_join = String::new();
    let text = match display {
        Display::Search => {
            // Settling a wait replaces the call's subject. Keep the message from
            // its own delivery, even when the provider later reuses the call id.
            let message = latest(
                &format!(
                    "update_row.type = '{SESSION}'
                     AND json_extract(update_row.payload, '$.content.kind') = 'message'
                     AND json_extract(update_row.payload, '$.sourceSessionId')
                         = first_call.session_id
                     AND (delivery.correlation_id IS NULL
                          OR delivery.correlation_id = update_row.correlation_id)"
                ),
                before,
            );
            message_join = format!(
                "LEFT JOIN session_events AS sent ON sent.rowid =
                 CASE WHEN json_extract(delivery.payload, '$.word')
                           IN ('SessionSend', 'SessionStart')
                      THEN {message} END"
            );
            format!(
                "CASE WHEN sent.rowid IS NOT NULL THEN
                     json_set(delivery.payload, '$.subject',
                       '@' || json_extract(sent.payload, '$.targetName') ||
                       coalesce(' · ' ||
                         nullif(json_extract(sent.payload, '$.content.body'), ''), ''))
                  WHEN {session_tool} THEN coalesce(delivery.payload, json_object('word', {word}))
                  ELSE json_quote({label}
                    || coalesce(' ' || json_extract(result.payload, '$.action.notebookCellId'), '')
                    || CASE WHEN {word} = json_extract(first_call.payload, '$.toolName') THEN ''
                            ELSE coalesce(' ' || json_extract(first_call.payload, '$.toolName'), '')
                       END) END"
            )
        }
        Display::Output => {
            let printed = printed_output_sql("result");
            // A command's own full output takes precedence over the provider's shortened
            // result, whichever arrived first. A patch list opening is never printed text.
            let command = latest(
                &format!("update_row.type = '{ENDED}' AND length(update_row.content_payload) > 0"),
                "@read_bound",
            );
            format!(
                "CASE
               WHEN {session_tool} THEN delivery.rowid
               ELSE coalesce(
                 CASE WHEN coalesce(json_array_length(result.payload,
                               '$.{OMITTED_PATCHES_PAYLOAD_KEY}'), 0) = 0
                   AND coalesce(json_extract(first_call.payload, '$.action.kind'), '')
                       <> 'fileChange'
                   AND coalesce(json_extract(result.payload, '$.action.kind'), '') <> 'fileChange'
                 THEN {command} END,
                 CASE WHEN {printed} THEN result.rowid END) END"
            )
        }
        Display::Answer => "CASE WHEN json_extract(result.payload, '$.taskId')
            = json_extract(moved.payload, '$.taskId')
            THEN result.rowid END"
            .to_owned(),
        Display::Activity => {
            let action = "coalesce(json_extract(result.payload, '$.action'),
                                   json_extract(moved.payload, '$.action'),
                                   json_extract(first_call.payload, '$.action'))";
            format!(
                "CASE WHEN json_extract({action}, '$.kind') = 'tool'
                      THEN json_set({action}, '$.subject', {label}) ELSE {action} END"
            )
        }
    };
    format!(
        "(SELECT {text} FROM session_events AS first_call
            LEFT JOIN session_events AS reused ON reused.rowid = {reuse}
            LEFT JOIN session_events AS moved ON moved.rowid = {background}
            LEFT JOIN session_events AS result ON result.rowid = {result}
            LEFT JOIN session_events AS delivery ON delivery.rowid = {session}
            {message_join}
           WHERE first_call.rowid = {opening}.rowid)"
    )
}

impl SessionText {
    /// The displayed tool word and the resolved subject, including any message.
    pub(crate) fn heading(&self) -> String {
        if self.subject.is_empty() {
            self.word.clone()
        } else {
            format!("{} {}", self.word, self.subject)
        }
    }

    /// Visible result and expanded body, preserving blank lines in the answer.
    pub(crate) fn output(self) -> String {
        let mut text = if self.failed {
            String::from("Failed\n")
        } else {
            String::new()
        };
        if let Some(first) = self.result {
            text.push_str(&first);
        }
        if let Some(body) = self.body {
            text.push('\n');
            text.push_str(&body);
        }
        text
    }
}

/// Skip the provider introduction across compressed frames. The recorded length
/// counts UTF-16 code units, including both halves of a non-BMP character.
pub(crate) fn answer_frame<'a>(mut frame: &'a str, skip: &mut u64) -> &'a str {
    while *skip > 0
        && let Some(first) = frame.chars().next()
    {
        *skip = skip.saturating_sub(first.len_utf16() as u64);
        frame = &frame[first.len_utf8()..];
    }
    frame
}

/// Resolve a nested invocation or completion through the same opening used by search.
/// A background reply must belong to this exact task. Decode at most one read page.
/// Fails if the readable display data cannot be retrieved or decoded.
pub fn session_text(
    reader: &Connection,
    session: SessionId,
    event_id: &str,
    read_bound: i64,
    limit: usize,
) -> rusqlite::Result<Option<String>> {
    static READ: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT {display}, event.type, {body} FROM session_events AS event
               JOIN session_events AS invocation ON invocation.rowid =
                 CASE WHEN event.type = '{OPENING}' THEN event.rowid ELSE {opening} END
               LEFT JOIN session_events AS answer ON answer.rowid = event.rowid
                 AND CASE WHEN json_extract(event.payload, '$.taskId') IS NOT NULL
                       AND event.content_payload IS NOT NULL THEN event.rowid = {answer} END
              WHERE event.session_id = @session AND event.id = @id AND {readable}
                AND event.type IN ('{OPENING}', '{COMPLETED}', '{FAILED}')",
            display = display_sql("invocation", Display::Search, "@read_bound"),
            opening = opening_sql("event"),
            answer = display_sql("invocation", Display::Answer, "@read_bound"),
            body = stored_body_place_sql("answer"),
            readable = readable_event_sql("event"),
        )
    });
    let text = reader
        .prepare_cached(&READ)?
        .query_row(
            named_params! {
                "@session": session.text().as_str(),
                "@id": event_id,
                "@read_bound": read_bound,
            },
            |row| {
                let label = text_column(row, 0, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?;
                let ToolText::Session(call) = label else {
                    return Ok(None);
                };
                let kind: String = row.get(1)?;
                if kind == OPENING {
                    return Ok(Some(call.heading()));
                }
                if let Some(start) = call.task_answer_start
                    && let Some(body) = StoredBodyPlace::read(row, 2)?
                {
                    let mut skip = if kind == FAILED { 0 } else { start };
                    let mut reply = String::new();
                    let _ = body.stream_column(reader, 2, |frame| {
                        let answer = answer_frame(frame, &mut skip);
                        let room = limit - reply.len();
                        reply.push_str(&answer[..answer.floor_char_boundary(room)]);
                        if answer.len() >= room {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    })?;
                    return Ok(Some(reply));
                }
                Ok(Some(if call.result.is_none() && call.body.is_none() {
                    call.heading()
                } else {
                    call.output()
                }))
            },
        )
        .optional()?;
    Ok(text.flatten())
}
