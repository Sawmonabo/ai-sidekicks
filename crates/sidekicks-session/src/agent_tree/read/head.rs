//! What a child's head reads from its own run's log: the tool calls it made and what the newest of
//! them does, when it ended, why it failed, its final message, and the ask a run of its own was
//! admitted with.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::orchestration::{CHILD_RUN_RESULT_MAX_LEN, ChildRunFailureReason};
use sidekicks_contracts::provider::tool_call::ToolCallAction;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, MessageText, read_message_words};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::schema::RUN_TERMINAL_EVENT_TYPES_SQL;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::content::codec::{StoredBodyColumns, stored_body_columns_sql};
use sidekicks_store::events::session::read::{SessionEventReads, readable_event_sql};
use sidekicks_store::transcript::rejoin::{RowReads, row_condition_sql};

use crate::queue_store::QueueItemReader;
use crate::run::read::read_run_provider;
use crate::transcript::tool::{Display, display_sql};

// Each listed run's tool calls, counted over the same rows as its tokens.
static SELECT_TOOL_COUNTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT invoked.run_id, COUNT(*)
  FROM session_events AS invoked
  WHERE invoked.session_id = @session_id
    AND invoked.type = '{invoked}'
    AND invoked.run_id IN (SELECT value FROM json_each(@run_ids))
    AND {readable}
  GROUP BY invoked.run_id",
        invoked = SessionEventType::AgentToolCallInvoked.as_str(),
        readable = readable_event_sql("invoked"),
    )
});

// Each run's newest opening with an action, including any later word or subject for that call.
static SELECT_NEWEST_TOOLS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT listed.value,
         (SELECT {activity}
            FROM session_events AS invoked
           WHERE invoked.session_id = @session_id
             AND invoked.type = '{invoked}'
             AND invoked.run_id = listed.value
             AND json_extract(invoked.payload, '$.action') IS NOT NULL
             AND {readable_invoked}
           ORDER BY invoked.sequence DESC LIMIT 1)
    FROM json_each(@run_ids) AS listed",
        invoked = SessionEventType::AgentToolCallInvoked.as_str(),
        activity = display_sql("invoked", Display::Activity, "@read_bound"),
        readable_invoked = readable_event_sql("invoked"),
    )
});

// Each listed run's newest readable terminal record: when it was written, and the cause and the
// provider's words a failure carries.
static SELECT_ENDS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT ended.run_id, MAX(ended.sequence), ended.occurred_at, ended.type,
       json_extract(ended.payload, '$.failureCause'),
       json_extract(ended.payload, '$.providerFailureDetail'),
       CASE WHEN ended.type = '{stopped}' THEN json_extract(ended.payload, '$.trigger') END
  FROM session_events AS ended
  WHERE ended.session_id = @session_id
    AND ended.type IN ({terminal})
    AND ended.run_id IN (SELECT value FROM json_each(@run_ids))
    AND {readable}
  GROUP BY ended.run_id",
        terminal = *RUN_TERMINAL_EVENT_TYPES_SQL,
        stopped = SessionEventType::AgentRunStopped.as_str(),
        readable = readable_event_sql("ended"),
    )
});

static SELECT_STRUCTURED_OUTPUT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} FROM session_events AS ended
         WHERE ended.session_id = @session_id AND ended.run_id = @run_id
           AND ended.type = '{}' AND {}
         ORDER BY ended.sequence DESC LIMIT 1",
        stored_body_columns_sql("ended"),
        SessionEventType::AgentRunCompleted.as_str(),
        readable_event_sql("ended"),
    )
});

// Message rows carry a run id but no turn number. Match a selected turn at
// the start of its row, even if a later turn has already produced a reply.
static SELECT_NEWEST_MESSAGES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sent.run_id, MAX(sent.sequence)
  FROM session_events AS sent
  WHERE sent.session_id = @session_id
    AND sent.type = '{sent}'
    AND sent.run_id IN (SELECT value FROM json_each(@run_ids))
    AND (@turn IS NULL OR @turn = (
        SELECT CASE WHEN {start_readable} THEN started.turn_number END
          FROM session_events AS started
         WHERE started.session_id = sent.session_id AND started.run_id = sent.run_id
           AND started.type = '{started}' AND started.sequence < sent.sequence
         ORDER BY started.sequence DESC LIMIT 1))
    AND {readable} AND {row}
  GROUP BY sent.run_id",
        started = SessionEventType::AgentTurnStarted.as_str(),
        start_readable = readable_event_sql("started"),
        sent = SessionEventType::AgentMessageSent.as_str(),
        readable = readable_event_sql("sent"),
        row = row_condition_sql("sent"),
    )
});

// Each listed run's first readable admitted message, as the person's or the dispatcher's send
// wrote its words and its first words; the bare columns read from the row `MIN` picks.
static SELECT_ADMITTED_ASKS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(admitted.payload, '$.runId'), MIN(admitted.sequence),
       json_extract(sent.payload, '$.message'), json_extract(sent.payload, '$.firstWords')
  FROM session_events AS admitted
  JOIN session_events AS sent
    ON sent.session_id = admitted.session_id
   AND sent.type = '{sent}'
   AND json_extract(sent.payload, '$.queueItemId')
       = json_extract(admitted.payload, '$.queueItemId')
  WHERE admitted.session_id = @session_id
    AND admitted.type = '{admitted}'
    AND json_extract(admitted.payload, '$.runId') IN (SELECT value FROM json_each(@run_ids))
    AND {readable_admitted} AND {readable_sent}
  GROUP BY json_extract(admitted.payload, '$.runId')",
        sent = SessionEventType::UserMessageSent.as_str(),
        admitted = SessionEventType::AgentQueueItemAdmitted.as_str(),
        readable_admitted = readable_event_sql("admitted"),
        readable_sent = readable_event_sql("sent"),
    )
});

// A new agent brings its binding with it. A later run of the same agent uses the binding
// after the last switch preceding that run. Read these in order once for all the heads.
static SELECT_INVOCATIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT CASE WHEN e.type = '{queued}' THEN e.run_id END,
                COALESCE(json_extract(e.payload, '$.agentId'),
                         json_extract(e.payload, '$.resolvedAgent.agentId'),
                         json_extract(e.payload, '$.mainAgent.agentId')),
                COALESCE(json_extract(e.payload, '$.resolvedAgent.binding'),
                         json_extract(e.payload, '$.mainAgent.binding'),
                         json_extract(e.payload, '$.to'))
           FROM session_events AS e
          WHERE e.session_id = @session_id
            AND ((e.type = '{queued}' AND e.run_id IN (SELECT value FROM json_each(@run_ids)))
                 OR (e.type = '{changed}'
                     AND json_extract(e.payload, '$.inheritedFromParent') IS NULL)
                 OR (e.type = '{created}' AND json_extract(e.payload, '$.mainAgent') IS NOT NULL))
            AND {readable}
          ORDER BY e.sequence",
        queued = SessionEventType::AgentRunQueued.as_str(),
        changed = SessionEventType::AgentProviderBindingChanged.as_str(),
        created = SessionEventType::SessionCreated.as_str(),
        readable = readable_event_sql("e"),
    )
});

/// The six head reads, a message row's pieces, a piece's body and a run's structured answer.
pub(super) const HEAD_LOG_STATEMENT_CAPACITY: usize = 9;

// The most UTF-8 bytes a result of `CHILD_RUN_RESULT_MAX_LEN` code points takes.
const RESULT_MAX_BYTES: usize = CHILD_RUN_RESULT_MAX_LEN * 4;

/// How a run ended: when, and why where it failed.
pub(super) struct RunEnd {
    /// A stop at a limit leaves the helper resumable.
    pub(super) stop_trigger: Option<StopTrigger>,
    /// When its terminal record was written.
    pub(super) ended_at: WireInstant,
    /// Why it failed, `None` unless the record is a failure.
    pub(super) failure_reason: Option<ChildRunFailureReason>,
}

/// What the heads read from each listed run's log, by run.
#[derive(Default)]
pub(super) struct HeadLog {
    tool_counts: HashMap<RunId, SafeInt<0>>,
    activities: HashMap<RunId, ToolCallAction>,
    ends: HashMap<RunId, RunEnd>,
    results: HashMap<RunId, FreeFormText<CHILD_RUN_RESULT_MAX_LEN>>,
    admitted_asks: HashMap<RunId, MessageContent>,
    bindings: HashMap<RunId, Option<AgentProviderBinding>>,
}

impl HeadLog {
    /// What the log of `session_id` holds for `head_runs`, each a head's own run, with the asks of
    /// `admitted_runs`, the runs of their own that a send started; what the log reports is read
    /// before `read_bound`, the tool count as the token count is, and a final message only for
    /// `ended_runs`. Fails as SQLite or a stored column does, and on a stored body that does not
    /// decode.
    pub(super) fn read(
        reader: &Connection,
        session_id: &SessionId,
        read_bound: i64,
        (head_runs, ended_runs, admitted_runs): (&[RunId], &[RunId], &[RunId]),
    ) -> rusqlite::Result<Self> {
        let session_text = session_id.text().as_str().to_owned();
        let head_ids = run_ids_json(head_runs);
        let tool_counts = reader
            .prepare_cached(&SELECT_TOOL_COUNTS_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_text,
                    "@run_ids": head_ids,
                    "@read_bound": read_bound,
                },
                |row| Ok((run_id_column(row, 0)?, safe_int_column::<0>(row, 1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        let activities = reader
            .prepare_cached(&SELECT_NEWEST_TOOLS_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_text,
                    "@run_ids": head_ids,
                    "@read_bound": read_bound,
                },
                |row| {
                    Ok((
                        run_id_column(row, 0)?,
                        optional_text_column(row, 1, |text| {
                            serde_json::from_str::<ToolCallAction>(&text)
                                .map_err(StoredJsonFault::from)
                        })?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            // A run none of whose calls recorded an action has none.
            .filter_map(|(run_id, action)| Some((run_id, action?)))
            .collect();
        let ends = reader
            .prepare_cached(&SELECT_ENDS_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_text,
                    "@run_ids": head_ids,
                    "@read_bound": read_bound,
                },
                |row| {
                    let is_failure =
                        row.get::<_, String>(3)? == SessionEventType::AgentRunFailed.as_str();
                    let failure_reason = if is_failure {
                        Some(ChildRunFailureReason {
                            failure_cause: optional_text_column(row, 4, |text| {
                                serde_json::from_str::<RunFailureCause>(&text)
                                    .map_err(StoredJsonFault::from)
                            })?,
                            provider_failure_detail: optional_text_column(
                                row,
                                5,
                                FreeFormText::new,
                            )?,
                        })
                    } else {
                        None
                    };
                    Ok((
                        run_id_column(row, 0)?,
                        RunEnd {
                            ended_at: text_column(row, 2, WireInstant::try_from)?,
                            failure_reason,
                            stop_trigger: optional_text_column(
                                row,
                                6,
                                sidekicks_store::database::stored_column::closed_word,
                            )?,
                        },
                    ))
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        let ended_ids = run_ids_json(ended_runs);
        let newest_messages: Vec<(RunId, i64)> = reader
            .prepare_cached(&SELECT_NEWEST_MESSAGES_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_text,
                    "@run_ids": ended_ids,
                    "@turn": None::<i64>,
                    "@read_bound": read_bound,
                },
                |row| Ok((run_id_column(row, 0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        let reads = SessionEventReads::new(reader, |_: &SessionId| Some(read_bound));
        let rows = RowReads::new(&reads, reader, session_id);
        let mut results = HashMap::with_capacity(newest_messages.len());
        for (run_id, row_sequence) in newest_messages {
            let text = message_text(&rows, row_sequence, read_bound, RESULT_MAX_BYTES)?;
            // A provider's NUL is shown as the replacement character, as a lossy read shows it.
            let opening =
                cut_to_code_points(&text, CHILD_RUN_RESULT_MAX_LEN).replace('\0', "\u{FFFD}");
            match FreeFormText::new(opening) {
                Ok(result) => {
                    results.insert(run_id, result);
                }
                // A message of only whitespace draws no result line.
                Err(TextError::Blank) => {}
                Err(error @ (TextError::HoldsNul | TextError::OverCap { .. })) => {
                    return Err(rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    ));
                }
            }
        }
        let admitted_ids = run_ids_json(admitted_runs);
        let mut bindings = HashMap::with_capacity(admitted_runs.len());
        if !admitted_runs.is_empty() {
            let mut agents = HashMap::new();
            let mut statement = reader.prepare_cached(&SELECT_INVOCATIONS_SQL)?;
            let mut rows = statement.query(named_params! {
                "@session_id": session_text,
                "@run_ids": admitted_ids,
                "@read_bound": read_bound,
            })?;
            while let Some(row) = rows.next()? {
                let agent = text_column(row, 1, |text| AgentId::new(&text))?;
                if let Some(binding) = optional_text_column(row, 2, |text| {
                    serde_json::from_str::<AgentProviderBinding>(&text)
                        .map_err(StoredJsonFault::from)
                })? {
                    agents.insert(agent, binding);
                }
                if let Some(run) = optional_text_column(row, 0, |text| RunId::new(&text))? {
                    bindings.insert(run, agents.get(&agent).cloned());
                }
            }
        }
        let admitted_asks = reader
            .prepare_cached(&SELECT_ADMITTED_ASKS_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_text,
                    "@run_ids": admitted_ids,
                    "@read_bound": read_bound,
                },
                |row| {
                    let message = text_column(row, 2, MessageText::new)?;
                    // The ask is the message whole; a message of files alone asks as what it
                    // carries.
                    let ask = match read_message_words(&message) {
                        Some(words) => words,
                        None => text_column(row, 3, MessageContent::new)?,
                    };
                    Ok((run_id_column(row, 0)?, ask))
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            tool_counts,
            activities,
            ends,
            results,
            admitted_asks,
            bindings,
        })
    }

    /// Restores one readable run's opening and its overrides. A runtime binding names the
    /// provider that actually took the run. Fails on an unreadable queue item or runtime row.
    pub(super) fn apply_invocation(
        &mut self,
        reader: &Connection,
        session_id: &SessionId,
        run_id: RunId,
        binding: &mut AgentProviderBinding,
    ) -> rusqlite::Result<()> {
        if let Some(admitted) = self.bindings.remove(&run_id) {
            if let Some(admitted) = admitted {
                *binding = admitted;
            }
            if let Some(task) = QueueItemReader::new(reader).bridge_task(session_id, &run_id)? {
                task.apply_to(binding);
            }
        }
        if let Some(owner) = read_run_provider(reader, &run_id)? {
            binding.provider_name = owner.provider;
        }
        Ok(())
    }

    /// The tool calls `run_id` made, 0 where it made none.
    pub(super) fn tool_count(&self, run_id: RunId) -> SafeInt<0> {
        self.tool_counts
            .get(&run_id)
            .copied()
            .unwrap_or(SafeInt::ZERO)
    }

    /// What `run_id`'s newest call that recorded an action does, by its start, or by its end where
    /// the start named no subject; kept once the run ends, `None` before its first.
    pub(super) fn activity(&self, run_id: RunId) -> Option<ToolCallAction> {
        self.activities.get(&run_id).cloned()
    }

    /// How `run_id` ended, `None` where the log holds no terminal record of it.
    pub(super) fn end(&self, run_id: RunId) -> Option<&RunEnd> {
        self.ends.get(&run_id)
    }

    /// The opening of `run_id`'s final message, `None` where it was not read or sent none.
    pub(super) fn result(&self, run_id: RunId) -> Option<FreeFormText<CHILD_RUN_RESULT_MAX_LEN>> {
        self.results.get(&run_id).cloned()
    }

    /// The words `run_id` was admitted with, or for a send of files alone what it carries; `None`
    /// where no send started it.
    pub(super) fn admitted_ask(&self, run_id: RunId) -> Option<MessageContent> {
        self.admitted_asks.get(&run_id).cloned()
    }
}

/// The JSON body of this run's readable completion, absent if the provider gave no typed answer.
/// Fails on a database error or damaged body.
pub fn read_run_structured_output(
    reader: &Connection,
    session_id: &SessionId,
    run_id: RunId,
    read_bound: i64,
) -> rusqlite::Result<Option<String>> {
    Ok(reader
        .prepare_cached(&SELECT_STRUCTURED_OUTPUT)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@read_bound": read_bound,
            },
            |row| StoredBodyColumns::read(row, 0)?.decode(0),
        )
        .optional()?
        .flatten())
}

/// The full last reply of a run or one selected turn before the first unreadable event.
pub fn read_run_final_message(
    reader: &Connection,
    session_id: &SessionId,
    run_id: RunId,
    turn: Option<SafeInt<1>>,
    read_bound: i64,
) -> rusqlite::Result<Option<String>> {
    let row_sequence = reader
        .prepare_cached(&SELECT_NEWEST_MESSAGES_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_ids": run_ids_json(&[run_id]),
                "@turn": turn.map(i64::from),
                "@read_bound": read_bound,
            },
            |row| row.get::<_, i64>(1),
        )
        .optional()?;
    let reads = SessionEventReads::new(reader, |_: &SessionId| Some(read_bound));
    let rows = RowReads::new(&reads, reader, session_id);
    row_sequence
        .map(|sequence| message_text(&rows, sequence, read_bound, usize::MAX))
        .transpose()
}

fn message_text<DamagedFrom>(
    rows: &RowReads<'_, '_, DamagedFrom>,
    row_sequence: i64,
    read_bound: i64,
    max_bytes: usize,
) -> rusqlite::Result<String>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64>,
{
    let members = rows
        .row_members(&[row_sequence], read_bound - 1, -1)?
        .remove(&row_sequence)
        .unwrap_or_default();
    let mut text = String::new();
    for member in members {
        let room = max_bytes.saturating_sub(text.len());
        if room == 0 {
            break;
        }
        let length = usize::try_from(member.content_length).expect("a piece's length fits memory");
        if let Some(stretch) = rows.piece_stretch(member.sequence, 0, length.min(room))? {
            text.push_str(&stretch.text);
        }
    }
    Ok(text)
}

fn run_id_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<RunId> {
    text_column(row, index, |text| RunId::new(&text))
}

/// The JSON list of `run_ids`, which a statement reads through `json_each`.
pub(super) fn run_ids_json(run_ids: &[RunId]) -> String {
    serde_json::Value::from(
        run_ids
            .iter()
            .map(|run_id| run_id.text().as_str().to_owned())
            .collect::<Vec<_>>(),
    )
    .to_string()
}
