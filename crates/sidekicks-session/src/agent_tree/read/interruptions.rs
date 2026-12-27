//! The live descendants of interrupted turns. A branch belongs to the turn that dispatched
//! its first run, even if that run has ended or the lead has started another turn.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::orchestration::{
    ChildRunCounts, ChildRunLink, InterruptedLead, InterruptedTurnCount,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, safe_int_column, text_column, unsigned_integer_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use crate::queue_store::QueueItemReader;
use crate::run::agent::RunAgentReader;
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;
use crate::transcript::tool::{Display, display_sql};

use super::{AgentTreeReadError, LinkDraft, LinkSubject, SessionTree};

/// A sweep may include interrupted runs. In a person's list only a provider helper can
/// remain held past its interruption for a final stop.
pub(in crate::agent_tree) fn can_stop(state: RunState, include_interrupted: bool) -> bool {
    !state.is_terminal() || (include_interrupted && state == RunState::Interrupted)
}

// The badge counts live agents. The confirmation names every run a stop could reach.
pub(super) fn child_counts(children: &[ChildRunLink]) -> (ChildRunCounts, Vec<RunId>) {
    let mut stop_targets = Vec::new();
    let mut total = HashSet::new();
    let mut live = HashSet::new();
    let mut waiting = HashSet::new();
    for child in children {
        let (run, handle, state) = match child {
            ChildRunLink::Run {
                child_run_id,
                child_handle,
                state,
                ..
            }
            | ChildRunLink::ProviderChild {
                child_run_id,
                child_handle,
                state,
                ..
            } => (*child_run_id, child_handle, *state),
        };
        if can_stop(state, matches!(child, ChildRunLink::ProviderChild { .. })) {
            stop_targets.push(run);
        }
        total.insert(handle);
        if !state.is_terminal() {
            live.insert(handle);
        }
        if state == RunState::WaitingForApproval {
            waiting.insert(handle);
        }
    }
    let count = |value: usize| {
        u64::try_from(value)
            .ok()
            .and_then(SafeInt::new)
            .expect("a count of links held in memory is a safe integer")
    };
    let counts = ChildRunCounts {
        live: count(live.len()),
        total: count(total.len()),
        waiting: count(waiting.len()),
    };
    (counts, stop_targets)
}

// Find need not load a tree for a session without interruptions or without live children.
static HAS_INTERRUPTED_BRANCHES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM session_events WHERE session_id = @session_id
                         AND type IN ('{interrupted}', '{exchange}'))
            AND EXISTS (SELECT 1 FROM runs WHERE session_id = @session_id
                         AND parent_run_id IS NOT NULL AND state NOT IN ({terminal}))",
        interrupted = SessionEventType::AgentTurnInterrupted.as_str(),
        exchange = SessionEventType::SessionExchangeEnded.as_str(),
        terminal = *RUN_TERMINAL_STATES_SQL,
    )
});

// Sequence puts the dispatch inside the parent's turn. Match the end by turn number since
// a provider can report an older turn's end after a new start.
static INTERRUPTIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT message.rowid, message.id
           FROM session_events AS message
          WHERE message.session_id = @session_id AND message.run_id = @parent
            AND message.type IN ('{interrupted}', '{exchange}')
            AND message.sequence > @dispatch AND {message_readable}
            AND CASE WHEN message.type = '{exchange}'
                     THEN json_extract(message.payload, '$.turnNumber')
                     WHEN json_extract(message.payload, '$.cause') IS NULL
                      AND json_extract(message.payload, '$.origin') = 'provider'
                     THEN message.turn_number END = (
                SELECT started.turn_number FROM session_events AS started
                 WHERE started.session_id = @session_id AND started.run_id = @parent
                   AND started.type = '{started}' AND started.sequence < @dispatch
                   AND {start_readable}
                 ORDER BY started.sequence DESC LIMIT 1)",
        interrupted = SessionEventType::AgentTurnInterrupted.as_str(),
        exchange = SessionEventType::SessionExchangeEnded.as_str(),
        started = SessionEventType::AgentTurnStarted.as_str(),
        message_readable = readable_event_sql("message"),
        start_readable = readable_event_sql("started"),
    )
});

// A late tool result or usage reading cannot change a frozen line. The most recent turn
// and the lead's own output are the only facts the working line reports.
static INTERRUPTED_LEAD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT start.occurred_at, stop.occurred_at,
             (SELECT COALESCE(SUM(json_extract(usage.payload, '$.outputTokens')), 0)
                FROM session_events AS usage
               WHERE usage.session_id = @session_id AND usage.run_id = @run_id
                 AND usage.type = '{usage}' AND usage.sequence BETWEEN start.sequence AND stop.sequence
                 AND json_extract(usage.payload, '$.subagentId') IS NULL AND {usage_readable}),
             (SELECT {activity} FROM session_events AS tool
               WHERE tool.session_id = @session_id AND tool.run_id = @run_id
                 AND tool.type = '{invoked}' AND tool.sequence BETWEEN start.sequence AND stop.sequence
                 AND {tool_readable}
               ORDER BY tool.sequence DESC LIMIT 1)
           FROM (SELECT stop.sequence, stop.occurred_at FROM session_events AS stop
                  WHERE stop.session_id = @session_id AND stop.run_id = @run_id
                    AND stop.type = '{interrupted}' AND {stop_readable}
                  ORDER BY stop.sequence DESC LIMIT 1) AS stop
           JOIN session_events AS start
             ON start.session_id = @session_id AND start.run_id = @run_id
            AND start.type = '{started}' AND start.sequence < stop.sequence AND {start_readable}
          ORDER BY start.sequence DESC LIMIT 1",
        interrupted = SessionEventType::AgentRunInterrupted.as_str(),
        started = SessionEventType::AgentTurnStarted.as_str(),
        usage = SessionEventType::UsageTokenCountRecorded.as_str(),
        invoked = SessionEventType::AgentToolCallInvoked.as_str(),
        activity = display_sql("tool", Display::Activity, "stop.sequence"),
        start_readable = readable_event_sql("start"),
        stop_readable = readable_event_sql("stop"),
        usage_readable = readable_event_sql("usage"),
        tool_readable = readable_event_sql("tool"),
    )
});

/// Read the current interruption counts by event rowid for a search in this read transaction.
pub(crate) fn read_interrupted_turns(
    reader: &Connection,
    session_id: &SessionId,
    read_bound: i64,
) -> Result<BTreeMap<u64, InterruptedTurnCount>, AgentTreeReadError> {
    let has_candidates: bool = reader
        .prepare_cached(&HAS_INTERRUPTED_BRANCHES_SQL)?
        .query_row(
            named_params! { "@session_id": session_id.text().as_str() },
            |row| row.get(0),
        )?;
    if !has_candidates {
        return Ok(BTreeMap::new());
    }
    let tree = SessionTree::read(reader, session_id, read_bound)?;
    tree.interrupted_turns(reader, read_bound, &tree.link_drafts()?)
}

impl SessionTree {
    /// Read a stopped lead only while this session's children keep the line visible.
    pub(super) fn interrupted_lead(
        &self,
        reader: &Connection,
        read_bound: i64,
        live: SafeInt<0>,
    ) -> rusqlite::Result<Option<InterruptedLead>> {
        if live == SafeInt::ZERO {
            return Ok(None);
        }
        let Some(lead) = QueueItemReader::new(reader)
            .read_current_lead_run(&self.session_id)?
            .filter(|lead| lead.state == RunState::Interrupted)
        else {
            return Ok(None);
        };
        reader
            .prepare_cached(&INTERRUPTED_LEAD_SQL)?
            .query_row(
                named_params! {
                    "@session_id": self.session_id.text().as_str(),
                    "@run_id": lead.run_id.text().as_str(),
                    "@read_bound": read_bound,
                },
                |row| {
                    Ok(InterruptedLead {
                        run_id: lead.run_id,
                        started_at: text_column(row, 0, WireInstant::try_from)?,
                        interrupted_at: text_column(row, 1, WireInstant::try_from)?,
                        tokens_received: safe_int_column(row, 2)?,
                        activity: optional_text_column(row, 3, |text| {
                            serde_json::from_str(&text).map_err(StoredJsonFault::from)
                        })?,
                    })
                },
            )
            .optional()
    }

    /// Each child counts once per interrupted turn, including when it has queued follow-ups.
    pub(super) fn interrupted_turns(
        &self,
        reader: &Connection,
        read_bound: i64,
        links: &[LinkDraft],
    ) -> Result<BTreeMap<u64, InterruptedTurnCount>, AgentTreeReadError> {
        let agents = RunAgentReader::new(reader);
        let mut branches = HashMap::new();
        let mut conversations = HashMap::new();
        for link in links
            .iter()
            .filter(|link| !link.subject.state().is_terminal())
        {
            // Use one representative run per conversation. A native helper already has one.
            let child = match link.subject {
                LinkSubject::Run { .. } => {
                    let agent = agents.read_agent(&self.session_id, &link.head_run)?;
                    *conversations.entry(agent).or_insert(link.head_run)
                }
                LinkSubject::Node { .. } => link.head_run,
            };
            let mut run = self.run(link.head_run)?;
            while let Some(parent) = run.parent_run_id {
                if self.workflow_roots.contains(&parent) {
                    break;
                }
                if let Some(sequence) = run.queued_sequence {
                    branches
                        .entry((parent, sequence))
                        .or_insert_with(Vec::new)
                        .push(child);
                }
                run = self.run(parent)?;
            }
        }
        let mut counts = BTreeMap::new();
        let mut statement = reader.prepare_cached(&INTERRUPTIONS_SQL)?;
        for ((parent, sequence), children) in branches {
            let rows = statement.query_map(
                named_params! {
                    "@session_id": self.session_id.text().as_str(),
                    "@read_bound": read_bound,
                    "@parent": parent.text().as_str(),
                    "@dispatch": sequence,
                },
                |row| {
                    Ok((
                        unsigned_integer_column(row, 0)?,
                        text_column(row, 1, FreeFormText::new)?,
                    ))
                },
            )?;
            for row in rows {
                let (key, row_id) = row?;
                counts
                    .entry(key)
                    .or_insert_with(|| (row_id, HashSet::<RunId>::new()))
                    .1
                    .extend(children.iter().copied());
            }
        }
        Ok(counts
            .into_iter()
            .map(|(key, (row_id, live))| {
                (
                    key,
                    InterruptedTurnCount {
                        row_id,
                        live: u64::try_from(live.len())
                            .ok()
                            .and_then(SafeInt::new)
                            .expect("a nonempty subset of the tree fits a safe integer"),
                    },
                )
            })
            .collect())
    }
}
