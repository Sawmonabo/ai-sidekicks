//! What a child's head reads from its own run's log: the tool calls it made and what the newest of
//! them does, when it ended, why it failed, its final message, and the ask a run of its own was
//! admitted with.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::usage::{
    SessionContextCompactedPayload, UsageContextWindowUpdatedPayload,
};
use sidekicks_contracts::orchestration::{
    CHILD_RUN_RESULT_MAX_LEN, ChildCompaction, ChildContext, ChildRunFailureReason, HelperLaunch,
};
use sidekicks_contracts::provider::tool_call::ToolCallAction;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, MessageText, read_message_words};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::{SubagentLifecyclePayload, SubagentProgressPayload};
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
use sidekicks_store::events::session::usage::{COUNTED_SIGHTINGS_SQL, attributed_usage_sql};
use sidekicks_store::transcript::rejoin::{RowReads, row_condition_sql};

use crate::agent_tree::store::read_child_handle;
use crate::transcript::tool::{Display, display_sql};

use super::{CURRENT_HELPER_SQL, HELPER_ALIAS_JOIN};

// Prefer each request's reported total, including a total without an input/output breakdown.
// Without one, count the normalized input and output once. The budget tally is independent.
static SELECT_TOKEN_COUNTS_SQL: LazyLock<String> = LazyLock::new(|| {
    let runs = "SELECT value FROM json_each(@run_ids)";
    format!(
        "WITH readings(run_id, payload, stored) AS (
     SELECT token.run_id, token.payload, NULL
       FROM session_events AS token
      WHERE token.session_id = @session_id AND token.type = '{usage}'
        AND token.run_id IN ({runs}) AND {readable}
     UNION ALL
     SELECT assigned.run_id, token.payload, NULL
       FROM ({assigned}) AS assigned JOIN session_events AS token ON token.id = assigned.event_id
      WHERE token.session_id = @session_id AND token.type = '{usage}'
        AND token.run_id IS NULL AND assigned.run_id IN ({runs}) AND {readable}
     UNION ALL
     SELECT marked.run_id, NULL, COALESCE(usage.total_tokens, marked.token_count)
       FROM ({COUNTED_SIGHTINGS_SQL}) AS marked LEFT JOIN provider_account_usage_turns AS usage
         ON usage.turn_id = marked.usage_row_id AND usage.account_id = marked.account_id
        AND usage.session_id IS NULL
      WHERE marked.session_id = @session_id AND marked.token_count IS NOT NULL
        AND marked.run_id IN ({runs})
        AND EXISTS (SELECT 1 FROM session_events AS queued
                     WHERE queued.session_id = @session_id AND queued.type = '{queued}'
                       AND queued.run_id = marked.run_id AND {queued_readable})
  )
  SELECT run_id, SUM(COALESCE(stored, json_extract(payload, '$.tokenCount'),
                              COALESCE(json_extract(payload, '$.inputTokens'), 0)
                              + COALESCE(json_extract(payload, '$.outputTokens'), 0)))
    FROM readings
   WHERE COALESCE(stored, json_extract(payload, '$.tokenCount'),
                  json_extract(payload, '$.inputTokens'),
                  json_extract(payload, '$.outputTokens')) IS NOT NULL
   GROUP BY run_id",
        assigned = attributed_usage_sql("@session_id", true),
        queued = SessionEventType::AgentRunQueued.as_str(),
        queued_readable = readable_event_sql("queued"),
        usage = SessionEventType::UsageTokenCountRecorded.as_str(),
        readable = readable_event_sql("token"),
    )
});

// Keep the original launch even after a new message opens another run. A late parent correction
// changes which carrier can report progress from that point onward. Match it before taking the
// latest snapshot, so an old carrier's late report cannot replace a valid reading.
static SELECT_HELPER_HEADS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT node.child_handle, queued.run_id, started.type, started.payload, MAX(started.sequence)
           FROM session_events AS started
           {HELPER_ALIAS_JOIN}
           JOIN session_events AS queued
             ON queued.session_id = started.session_id AND queued.type = '{queued}'
            AND queued.run_id = json_extract(started.payload, '$.childRunId')
            AND queued.sequence < started.sequence AND {queued_readable}
           JOIN agent_tree_nodes AS node
             ON node.session_id = started.session_id
            AND node.child_handle = json_extract(queued.payload, '$.providerChild.childHandle')
            AND node.provider_name = json_extract(queued.payload, '$.providerChild.provider')
            AND node.provider_name = json_extract(started.payload, '$.provider')
            AND node.subagent_id = {CURRENT_HELPER_SQL}
           LEFT JOIN session_events AS correction
             ON correction.session_id = queued.session_id AND correction.run_id = queued.run_id
            AND correction.type = '{corrected}' AND {correction_readable}
            AND correction.sequence > queued.sequence AND correction.sequence < started.sequence
          WHERE started.session_id = @session_id AND {readable}
            AND started.type IN ('{started}', '{progress}')
            AND started.run_id = json_extract(started.payload, '$.runId')
            AND (started.type = '{started}' OR
                 started.run_id = COALESCE(json_extract(correction.payload, '$.parentRunId'),
                                           json_extract(queued.payload, '$.parentRunId')))
          GROUP BY node.child_handle, queued.run_id, started.type,
                   CASE WHEN started.type = '{started}' THEN started.sequence END
          ORDER BY MAX(started.sequence)",
        started = SessionEventType::AgentSubagentStarted.as_str(),
        progress = SessionEventType::AgentSubagentProgress.as_str(),
        queued = SessionEventType::AgentRunQueued.as_str(),
        corrected = SessionEventType::AgentRunParentCorrected.as_str(),
        correction_readable = readable_event_sql("correction"),
        queued_readable = readable_event_sql("queued"),
        readable = readable_event_sql("started"),
    )
});

/// The provider's description and original launch belong to the helper. Its counters belong
/// to individual invocations and never contribute to the usage ledger.
#[derive(Default)]
pub(super) struct HelperHead {
    /// The first description the provider supplied.
    pub(super) task: Option<MessageContent>,
    /// The original launch, excluding later messages.
    pub(super) launch: Option<HelperLaunch>,
    // Only a readable start creates an entry. A new start of the same run clears its snapshot.
    progress: HashMap<RunId, Option<SubagentProgressPayload>>,
}

impl HelperHead {
    /// Preserve the original launch and clear any progress from before this start.
    pub(super) fn started(&mut self, run_id: RunId, start: SubagentLifecyclePayload) {
        if self.task.is_none() {
            self.task = start.task;
        }
        if start.is_launch
            && self.launch.is_none()
            && let Some(call_id) = start.parent_tool_call_id
        {
            self.launch = Some(HelperLaunch {
                run_id: start.run_id,
                call_id,
                source_epoch: start.source_epoch,
            });
        }
        self.progress.insert(run_id, None);
    }

    /// The newest snapshot since this run's last start, if measured.
    pub(super) fn progress(&self, run_id: RunId) -> Option<&SubagentProgressPayload> {
        self.progress.get(&run_id)?.as_ref()
    }
}

/// Read the first launch and latest progress together so a resumed run cannot inherit stale
/// measurements. Match the helper's handle, provider identity, own run and carrier.
pub(super) fn helper_heads(
    reader: &Connection,
    session_id: &SessionId,
    read_bound: i64,
) -> rusqlite::Result<HashMap<ChildHandle, HelperHead>> {
    let mut statement = reader.prepare_cached(&SELECT_HELPER_HEADS_SQL)?;
    let mut rows = statement.query(named_params! {
        "@session_id": session_id.text().as_str(), "@read_bound": read_bound,
    })?;
    let mut heads: HashMap<_, HelperHead> = HashMap::new();
    while let Some(row) = rows.next()? {
        let head = heads
            .entry(text_column(row, 0, read_child_handle)?)
            .or_default();
        if row.get::<_, String>(2)? == SessionEventType::AgentSubagentStarted.as_str() {
            let start = text_column(row, 3, |text| {
                serde_json::from_str::<SubagentLifecyclePayload>(&text)
                    .map_err(StoredJsonFault::from)
            })?;
            head.started(run_id_column(row, 1)?, start);
        } else if let Some(snapshot) = head.progress.get_mut(&run_id_column(row, 1)?) {
            *snapshot = Some(text_column(row, 3, |text| {
                serde_json::from_str::<SubagentProgressPayload>(&text)
                    .map_err(StoredJsonFault::from)
            })?);
        }
    }
    Ok(heads)
}

/// Each of `run_ids` that has usage rows with its token count.
pub(super) fn read_token_counts(
    reader: &Connection,
    session_id: &SessionId,
    read_bound: i64,
    run_ids: &str,
) -> rusqlite::Result<HashMap<RunId, SafeInt<0>>> {
    reader
        .prepare_cached(&SELECT_TOKEN_COUNTS_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_ids": run_ids,
                "@read_bound": read_bound,
            },
            |row| {
                Ok((
                    text_column(row, 0, |text| RunId::new(&text))?,
                    safe_int_column::<0>(row, 1)?,
                ))
            },
        )?
        .collect()
}

// SQLite takes the bare payload from the row with the greatest sequence in
// each group. Keep the last reading and last boundary in their original order,
// without loading a provider's full summary into the list of children.
static SELECT_CONTEXT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT reading.run_id, reading.type,
                CASE WHEN reading.type = '{compacted}'
                     THEN json_remove(reading.payload, '$.summary')
                     WHEN reading.type = '{window}' THEN reading.payload END,
                COUNT(*), MAX(reading.sequence)
           FROM session_events AS reading
          WHERE reading.session_id = @session_id
            AND reading.type IN ('{window}', '{compacted}', '{paused}', '{interrupted}')
            AND reading.run_id IN (SELECT value FROM json_each(@run_ids))
            AND {readable}
          GROUP BY reading.run_id, reading.type
          ORDER BY MAX(reading.sequence)",
        window = SessionEventType::UsageContextWindowUpdated.as_str(),
        compacted = SessionEventType::SessionContextCompacted.as_str(),
        paused = SessionEventType::AgentRunPaused.as_str(),
        interrupted = SessionEventType::AgentRunInterrupted.as_str(),
        readable = readable_event_sql("reading"),
    )
});

fn read_contexts(
    reader: &Connection,
    session: &str,
    head_ids: &str,
    read_bound: i64,
) -> rusqlite::Result<HashMap<RunId, ChildContext>> {
    let mut statement = reader.prepare_cached(&SELECT_CONTEXT_SQL)?;
    let mut rows = statement.query(named_params! {
        "@session_id": session,
        "@run_ids": head_ids,
        "@read_bound": read_bound,
    })?;
    let mut contexts = HashMap::<RunId, ChildContext>::new();
    while let Some(row) = rows.next()? {
        let run = run_id_column(row, 0)?;
        let kind = row.get::<_, String>(1)?;
        // A resumed run may reuse its id. Never revive an abandoned start.
        if kind == SessionEventType::AgentRunPaused.as_str()
            || kind == SessionEventType::AgentRunInterrupted.as_str()
        {
            if let Some(context) = contexts.get_mut(&run) {
                context.is_compacting = false;
            }
            continue;
        }
        let context = contexts.entry(run).or_default();
        if kind == SessionEventType::UsageContextWindowUpdated.as_str() {
            let window = text_column(row, 2, |text| {
                serde_json::from_str::<UsageContextWindowUpdatedPayload>(&text)
                    .map_err(StoredJsonFault::from)
            })?;
            context.used_tokens = window.window_used_tokens;
            context.window_tokens = window.window_max_tokens;
            context.is_compacting = window.is_compacting;
            context.last_request = window.last_request;
            context.exceeded = window.exceeded;
        } else {
            let boundary = text_column(row, 2, |text| {
                serde_json::from_str::<SessionContextCompactedPayload>(&text)
                    .map_err(StoredJsonFault::from)
            })?;
            context.latest_compaction = Some(ChildCompaction {
                count: safe_int_column::<1>(row, 3)?,
                trigger: boundary.trigger,
                duration_ms: boundary.duration_ms,
                pre_compaction_tokens: boundary.pre_compaction_tokens,
                post_compaction_tokens: boundary.post_compaction_tokens,
            });
            // Nothing in the replaced history describes the new request.
            context.last_request = None;
            context.is_compacting = false;
            context.exceeded = false;
            context.used_tokens = boundary.post_compaction_tokens;
        }
    }
    Ok(contexts)
}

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
         JOIN runs AS current_run ON current_run.run_id = ended.run_id
           AND current_run.session_id = ended.session_id AND current_run.run_version = ended.run_version
         WHERE ended.session_id = @session_id AND ended.run_id = @run_id
           AND ended.type IN ('{}', '{}') AND {}",
        stored_body_columns_sql("ended"),
        SessionEventType::AgentRunCompleted.as_str(),
        SessionEventType::AgentRunInterrupted.as_str(),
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

/// The seven head reads, a message row's pieces, a piece's body and a run's structured answer.
pub(super) const HEAD_LOG_STATEMENT_CAPACITY: usize = 10;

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
    contexts: HashMap<RunId, ChildContext>,
    tool_counts: HashMap<RunId, SafeInt<0>>,
    activities: HashMap<RunId, ToolCallAction>,
    ends: HashMap<RunId, RunEnd>,
    results: HashMap<RunId, FreeFormText<CHILD_RUN_RESULT_MAX_LEN>>,
    admitted_asks: HashMap<RunId, MessageContent>,
}

impl HeadLog {
    /// What the log of `session_id` holds for `head_runs`, each a head's own run, with the asks of
    /// `admitted_runs`, the runs of their own that a send started; what the log reports is read
    /// before `read_bound`. Counts include all of the children's `own_ids`. Only
    /// `ended_runs` need a final message. Fails as SQLite or a stored
    /// column does, and on a stored body that does not decode.
    pub(super) fn read(
        reader: &Connection,
        session_id: &SessionId,
        read_bound: i64,
        own_ids: &str,
        (head_runs, ended_runs, admitted_runs): (&[RunId], &[RunId], &[RunId]),
    ) -> rusqlite::Result<Self> {
        let session_text = session_id.text().as_str().to_owned();
        let head_ids = run_ids_json(head_runs);
        let tool_counts = reader
            .prepare_cached(&SELECT_TOOL_COUNTS_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_text,
                    "@run_ids": own_ids,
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
            contexts: read_contexts(reader, &session_text, &head_ids, read_bound)?,
            tool_counts,
            activities,
            ends,
            results,
            admitted_asks,
        })
    }

    /// A turn ending during compaction clears its activity without inventing a boundary.
    pub(super) fn context(&self, run_id: RunId, state: RunState) -> Option<ChildContext> {
        let mut context = *self.contexts.get(&run_id)?;
        context.is_compacting &= matches!(state, RunState::Running | RunState::Pausing);
        Some(context)
    }

    /// The tool calls recorded for `run_id`, absent without any observations.
    pub(super) fn tool_count(&self, run_id: RunId) -> Option<SafeInt<0>> {
        self.tool_counts.get(&run_id).copied()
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

/// The JSON body of this run's current completion or step-limit report, if the provider gave one.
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
