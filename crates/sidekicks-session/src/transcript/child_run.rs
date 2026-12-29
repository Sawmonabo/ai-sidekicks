//! Child runs in the transcript. A child's creation row, the `agent.run.queued` that names its
//! parent, carries the child's summary: its state and why it failed, the events the daemon holds
//! for it through the read's head, and whether those are all of them, counted for every child of a
//! page in one statement. `transcript.childRun.expand` reads one child's rows as a window of their
//! own, through the requested run. A provider helper keeps its previous runs on the same handle.
//! Each run retains its own attribution, interventions and child creation rows.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use serde_json::json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::event_cursor::{EventCursor, encode_event_cursor};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::child_run_summary::{
    ChildRunCompleteness, ChildRunIncompleteCause, ChildRunSummary,
};
use sidekicks_contracts::transcript::limits::TRANSCRIPT_READ_LIMIT_MAX;
use sidekicks_contracts::transcript::operations::{
    EarlierRunIds, ReadEntries, TranscriptChildRunExpandContinuing,
    TranscriptChildRunExpandRequest, TranscriptChildRunExpandResponse,
    TranscriptChildRunExpandTerminal,
};
use sidekicks_contracts::transcript::row::TranscriptReadRow;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::{SafeInt, count_bound};
use sidekicks_contracts::wire::{False, True};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::read::{
    SELECTED_COLUMNS, SessionEventReads, readable_event_sql, resolve_event_cursor,
};
use sidekicks_store::transcript::rejoin::{row_condition_sql, stored_patch_part_sql};

use crate::run::agent::queued_run_agent_sql;
use crate::run::read::{FailureCauseRead, RUN_FAILURE_CAUSE_SQL, RunStateReader};
use crate::run::refusals::RunRefusal;
use crate::transcript::block_cut::BlockParse;
use crate::transcript::projector::{ProjectionScope, project_window};
use crate::transcript::window::{
    PASSED_OVER_STRETCHES_MAX, TranscriptReadError, read_transcript_head,
};

pub(crate) mod queue;

/// The payload member of an `agent.run.queued` that names the run it is a child of.
const PARENT_RUN_ID_PAYLOAD_KEY: &str = "parentRunId";

// The immutable child handle survives provider aliases, new parents and repeated launches.
// An older expansion stops at the requested invocation even if the helper has since resumed.
static EARLIER_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT earlier.run_id
           FROM session_events AS anchor
           JOIN session_events AS earlier
             ON earlier.session_id = anchor.session_id AND earlier.type = anchor.type
            AND earlier.sequence < anchor.sequence AND earlier.run_id <> anchor.run_id
            AND json_extract(earlier.payload, '$.reachedBy') = '{helper}'
            AND json_extract(anchor.payload, '$.reachedBy') = '{helper}'
            AND json_extract(earlier.payload, '$.providerChild.childHandle')
                = json_extract(anchor.payload, '$.providerChild.childHandle')
            AND json_extract(earlier.payload, '$.providerChild.provider')
                = json_extract(anchor.payload, '$.providerChild.provider')
          WHERE anchor.session_id = @session_id AND anchor.run_id = @run_id
            AND anchor.type = '{queued}' AND {anchor} AND {earlier}",
        queued = SessionEventType::AgentRunQueued.as_str(),
        helper = <&'static str>::from(ChildRunProvenance::ProviderSubagent),
        anchor = readable_event_sql("anchor"),
        earlier = readable_event_sql("earlier"),
    )
});

// A run's rows: its own events, the events filed under it, and its children's creation rows, each
// a search of its own index, merged in log order. Some reports name only an agent.
// File it with that agent's newest run at the report, skipping helpers that share its process.
static RUN_ROWS_AFTER_SQL: LazyLock<String> = LazyLock::new(|| {
    let queued = SessionEventType::AgentRunQueued.as_str();
    let notice = SessionEventType::SessionNoticePosted.as_str();
    let updated = SessionEventType::SessionGoalUpdated.as_str();
    let cleared = SessionEventType::SessionGoalCleared.as_str();
    let helper = <&'static str>::from(ChildRunProvenance::ProviderSubagent);
    let agent = queued_run_agent_sql("start");
    let readable_start = readable_event_sql("start");
    let readable_report = readable_event_sql("report");
    format!(
        "WITH own(run_id) AS (SELECT @run_id UNION ALL {earlier})
         SELECT {SELECTED_COLUMNS} FROM (
         SELECT * FROM session_events
          WHERE session_id = @session_id AND run_id IN own AND sequence > @after_position
         UNION ALL
         SELECT * FROM session_events
          WHERE session_id = @session_id AND target_run_id IN own
            AND run_id IS NULL AND sequence > @after_position
         UNION ALL
         {outcomes}
         UNION ALL
         SELECT * FROM session_events
          WHERE session_id = @session_id AND type = '{queued}' AND sequence > @after_position
            AND run_id IN (SELECT run_id FROM runs WHERE parent_run_id IN own)
            AND run_id NOT IN own
         UNION ALL
         SELECT * FROM session_events AS report
          WHERE report.session_id = @session_id
            AND report.sequence > @after_position AND {readable_report}
            AND report.run_id IS NULL AND report.target_run_id IS NULL
            AND (report.type IN ('{updated}', '{cleared}')
              OR (report.type = '{notice}' AND json_extract(report.payload, '$.kind')
                  IN ('settingsIgnored', 'goalRead', 'goalNotMet', 'goalCheckUnfinished')))
            AND @run_id = (
               SELECT start.run_id FROM session_events AS start
               JOIN runs ON runs.run_id = start.run_id
                WHERE start.session_id = @session_id AND start.type = '{queued}'
                  AND start.sequence <= report.sequence AND {readable_start}
                  AND runs.reached_by IS NOT '{helper}'
                  AND {agent} = json_extract(report.payload, '$.agentId')
                ORDER BY start.sequence DESC LIMIT 1)
       ) AS event
      WHERE {} AND {}
      ORDER BY event.sequence ASC
      LIMIT @limit",
        readable_event_sql("event"),
        row_condition_sql("event"),
        earlier = *EARLIER_RUNS_SQL,
        outcomes = queue::outcomes_sql(),
    )
});

// Each child's state, why it failed, and its events through the head: all of them, and those the
// log can read; a completion's stored parts are no events, so neither count takes them.
static CHILD_COUNTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT runs.run_id, runs.state, {failure_cause},
            (SELECT count(*) FROM session_events AS held
              WHERE held.session_id = @session_id AND held.run_id = runs.run_id
                AND held.sequence <= @head AND NOT {held_part}),
            (SELECT count(*) FROM session_events AS event
              WHERE event.session_id = @session_id AND event.run_id = runs.run_id
                AND event.sequence <= @head AND {readable} AND NOT {event_part}), runs.parent_run_id
       FROM runs
      WHERE runs.run_id IN (SELECT value FROM json_each(@run_ids))",
        failure_cause = *RUN_FAILURE_CAUSE_SQL,
        held_part = stored_patch_part_sql("held"),
        readable = readable_event_sql("event"),
        event_part = stored_patch_part_sql("event"),
    )
});

// Each child's state alone, read when its events or causes could not be counted.
const CHILD_STATES_SQL: &str = "SELECT run_id, state, parent_run_id FROM runs WHERE run_id IN (SELECT value FROM json_each(@run_ids))";

/// A child's state and its events through a head, as one count read them.
pub(crate) struct ChildCount {
    // The live projection includes a late correction to a nested helper's original parent.
    parent_run_id: Option<RunId>,
    /// The child's state.
    pub(crate) state: RunState,
    /// The cause its newest readable `agent.run.failed` recorded, while it reads `failed`.
    pub(crate) failure_cause: Option<RunFailureCause>,
    /// Every event the log holds for it.
    pub(crate) total: u64,
    /// Those the log can read.
    pub(crate) readable: u64,
    /// Whether its events were counted; a child whose count failed holds none it can show.
    pub(crate) is_counted: bool,
    /// Whether its stored cause, where it has one, read as a cause.
    pub(crate) is_cause_readable: bool,
}

impl ChildCount {
    /// Whether every event the log holds for the child was counted and can be read, and its
    /// stored cause with them.
    pub(crate) fn is_complete(&self) -> bool {
        self.is_counted && self.is_cause_readable && self.readable == self.total
    }
}

/// Stamps every child-creation row of `rows` with its child's summary through `head`, read on
/// `reader`: a child whose events cannot all be read, because its session
/// skipped or cannot yet read some of them or its count failed, is marked incomplete as of
/// `observed_at` with the count the log can read, and its row is kept; so is a child whose stored
/// cause does not read as one, with no cause. Fails when SQLite refuses the children's states as
/// well as their count.
pub(crate) fn stamp_child_run_summaries<DamagedFrom>(
    reader: &Connection,
    read_damaged_from_sequence: &DamagedFrom,
    session_id: &SessionId,
    rows: &mut [TranscriptReadRow],
    head: i64,
    observed_at: &WireInstant,
) -> rusqlite::Result<()>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64> + ?Sized,
{
    let parents: Vec<(usize, RunId, RunId)> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            // A child's creation names its run, so it stands on the run's arm.
            let TranscriptReadRow::Run(row) = row else {
                return None;
            };
            if row.event_type.as_str() != SessionEventType::AgentRunQueued.as_str() {
                return None;
            }
            let parent_run_id = row
                .payload
                .get(PARENT_RUN_ID_PAYLOAD_KEY)?
                .as_str()
                .and_then(|text| RunId::new(text).ok())?;
            (row.run_id != parent_run_id).then_some((index, row.run_id, parent_run_id))
        })
        .collect();
    if parents.is_empty() {
        return Ok(());
    }
    let run_ids: Vec<String> = parents
        .iter()
        .map(|(_, run_id, _)| run_id.to_string())
        .collect();
    let read_bound =
        SessionEventReads::new(reader, read_damaged_from_sequence).read_bound(session_id, None);
    let counts = read_child_counts(reader, session_id, &run_ids, head, read_bound)?;
    for (index, run_id, parent_run_id) in parents {
        // A child the runs table does not hold has no state to show; its row stays as it is.
        let Some(count) = counts.get(&run_id.to_string()) else {
            continue;
        };
        let completeness = if count.is_complete() {
            ChildRunCompleteness::Complete {}
        } else {
            ChildRunCompleteness::Incomplete {
                cause: ChildRunIncompleteCause::DetailFetchFailed,
                observed_at: observed_at.clone(),
            }
        };
        let summary = ChildRunSummary {
            run_id,
            parent_run_id: count.parent_run_id.unwrap_or(parent_run_id),
            state: count.state,
            failure_cause: count.failure_cause.clone(),
            event_count: SafeInt::new(count.readable).expect("an event count is a safe integer"),
            completeness,
        };
        set_child_run_summary(&mut rows[index], summary);
    }
    Ok(())
}

/// The state, failure cause and event counts through `head` of each of `run_ids` in `session_id`,
/// by run id, read on `reader`; `read_bound` is where the session's reads stop. A run the runs
/// table does not hold is left out. A stored cause that does not read as one is logged and costs
/// only its own run the cause. When SQLite refuses the count, that is logged and each run comes
/// with its state alone, with no cause and not counted. Fails when SQLite refuses the states' read
/// too.
pub(crate) fn read_child_counts(
    reader: &Connection,
    session_id: &SessionId,
    run_ids: &[String],
    head: i64,
    read_bound: i64,
) -> rusqlite::Result<HashMap<String, ChildCount>> {
    let run_ids_json = serde_json::to_string(run_ids).expect("a list of strings serializes");
    match count_child_events(reader, session_id, &run_ids_json, head, read_bound) {
        Ok(counts) => Ok(counts),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "child runs' summaries are read without their counts and marked incomplete"
            );
            reader
                .prepare_cached(CHILD_STATES_SQL)?
                .query_map(named_params! { "@run_ids": run_ids_json }, |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        ChildCount {
                            parent_run_id: optional_text_column(row, 2, |text| RunId::new(&text))?,
                            state: text_column(row, 1, closed_word)?,
                            failure_cause: None,
                            total: 0,
                            readable: 0,
                            is_counted: false,
                            is_cause_readable: true,
                        },
                    ))
                })?
                .collect()
        }
    }
}

// The counts of `read_child_counts`, each child's stored cause read on its own once the rows are,
// so a cause that does not read costs only its own child.
fn count_child_events(
    reader: &Connection,
    session_id: &SessionId,
    run_ids_json: &str,
    head: i64,
    read_bound: i64,
) -> rusqlite::Result<HashMap<String, ChildCount>> {
    reader
        .prepare_cached(&CHILD_COUNTS_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_ids": run_ids_json,
                "@head": head,
                "@read_bound": read_bound,
            },
            |row| {
                let run_id = row.get::<_, String>(0)?;
                let cause = row.get::<_, Option<String>>(2)?;
                let cause =
                    FailureCauseRead::of(&run_id, cause.map(|text| serde_json::from_str(&text)));
                let count = ChildCount {
                    state: text_column(row, 1, closed_word)?,
                    is_cause_readable: cause.is_readable,
                    failure_cause: cause.cause,
                    total: row.get(3)?,
                    readable: row.get(4)?,
                    parent_run_id: optional_text_column(row, 5, |text| RunId::new(&text))?,
                    is_counted: true,
                };
                Ok((run_id, count))
            },
        )?
        .collect()
}

fn set_child_run_summary(row: &mut TranscriptReadRow, summary: ChildRunSummary) {
    let slot = match row {
        TranscriptReadRow::RollbackBoundary(row) => &mut row.child_run_summary,
        TranscriptReadRow::Run(row) => &mut row.child_run_summary,
        TranscriptReadRow::General(row) => &mut row.child_run_summary,
    };
    *slot = Some(summary);
}

// At most one owner per returned row. A nested child's summary names its owner as its parent.
fn named_runs(rows: &[TranscriptReadRow]) -> HashSet<RunId> {
    rows.iter()
        .flat_map(|row| {
            row.run_id()
                .copied()
                .into_iter()
                .chain(row.child_run_summary().map(|child| child.parent_run_id))
        })
        .collect()
}

// Only send earlier runs that occur on this page. Check their membership against the same
// readable starts used to select rows, so a nested child's creation never makes it an owner.
fn earlier_runs(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
    read_bound: i64,
    rows: &[TranscriptReadRow],
) -> rusqlite::Result<Vec<RunId>> {
    static NAMED_EARLIER_RUNS: LazyLock<String> = LazyLock::new(|| {
        format!(
            "{} AND earlier.run_id IN (SELECT value FROM json_each(@named)) ORDER BY earlier.sequence",
            *EARLIER_RUNS_SQL,
        )
    });
    let named = serde_json::to_string(&named_runs(rows)).expect("run ids serialize");
    reader
        .prepare_cached(&NAMED_EARLIER_RUNS)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@read_bound": read_bound,
                "@named": named,
            },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )?
        .collect()
}

/// Reads one page of `request`'s child conversation on `reader`, oldest first, each child-creation
/// row among them summarized as of `observed_at`, each reply cut into blocks by `parse` and each
/// native task-list call omitted.
/// `read_damaged_from_sequence` answers where a damaged session's reads stop. Fails with
/// [`TranscriptReadError::Refused`] for a run this daemon does not hold (`agent.run.notFound`)
/// or one with no parent (`agent.run.notChild`), and with
/// [`TranscriptReadError::CursorUnresolvable`] for a cursor that names no position.
pub(crate) fn expand_child_run<DamagedFrom>(
    reader: &Connection,
    read_damaged_from_sequence: &DamagedFrom,
    request: &TranscriptChildRunExpandRequest,
    observed_at: &WireInstant,
    parse: BlockParse,
) -> Result<TranscriptChildRunExpandResponse, TranscriptReadError>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64> + ?Sized,
{
    let snapshot = reader.unchecked_transaction()?;
    let run_id = request.run_id;
    let Some(run) = RunStateReader::new(reader).read_run_parentage(&run_id)? else {
        return Err(DomainError::from(RunRefusal::NotFound { run_id }).into());
    };
    let Some(parent_run_id) = run.parent_run_id else {
        return Err(DomainError::new(
            "That run has no parent, so it has no child rows to expand.",
            RefusalCode::AgentRunNotChild,
        )
        .with_detail(json!({ "runId": run_id }))
        .into());
    };
    let session_id = run.session_id;
    let reads = SessionEventReads::new(reader, read_damaged_from_sequence);
    let head = read_transcript_head(&reads, read_damaged_from_sequence, &session_id)?;
    let after_position = resolve_event_cursor(request.after_cursor.as_ref(), head)?;
    let Some(head) = head else {
        snapshot.commit()?;
        return Ok(TranscriptChildRunExpandResponse::Terminal(
            TranscriptChildRunExpandTerminal {
                run_id,
                parent_run_id,
                state: run.state,
                earlier_run_ids: EarlierRunIds::new(Vec::new()).expect("an empty page has no runs"),
                entries: ReadEntries::new(Vec::new()).expect("an empty page is a page"),
                has_more: False::default(),
                next_cursor: None,
                joined_through: None,
            },
        ));
    };
    // A stretch whose every event stands as no row is passed over while more follow, so a page
    // that continues holds a row, up to the request's cap.
    let mut stretch_after = after_position;
    let mut stretches = 0;
    let (stretch, mut rows, has_later) = loop {
        stretches += 1;
        let mut stretch = reads.read_envelopes(
            &RUN_ROWS_AFTER_SQL,
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@after_position": stretch_after,
                "@read_bound": reads.read_bound(&session_id, None),
                "@limit": count_bound(TRANSCRIPT_READ_LIMIT_MAX + 1),
            },
        )?;
        let has_later = stretch.len() > TRANSCRIPT_READ_LIMIT_MAX;
        stretch.truncate(TRANSCRIPT_READ_LIMIT_MAX);
        let rows = project_window(
            reader,
            read_damaged_from_sequence,
            &session_id,
            &stretch,
            head,
            parse,
            ProjectionScope::Child,
        )?;
        let Some(newest) = stretch
            .last()
            .filter(|_| rows.is_empty() && has_later && stretches < PASSED_OVER_STRETCHES_MAX)
        else {
            break (stretch, rows, has_later);
        };
        stretch_after = i64::from(newest.sequence);
    };
    stamp_child_run_summaries(
        reader,
        read_damaged_from_sequence,
        &session_id,
        &mut rows,
        head,
        observed_at,
    )?;
    let projected_count = rows.len();
    let mut earlier = if run.reached_by == Some(ChildRunProvenance::ProviderSubagent) {
        earlier_runs(
            reader,
            session_id,
            run_id,
            reads.read_bound(&session_id, None),
            &rows,
        )?
    } else {
        Vec::new()
    };
    let earlier_bytes = json_utf8_byte_length(&earlier).expect("run ids serialize");
    let later = if let Some(last) = stretch.last().filter(|_| has_later) {
        let outcomes = queue::later_outcomes(&reads, session_id, &rows, i64::from(last.sequence))?;
        project_window(
            reader,
            read_damaged_from_sequence,
            &session_id,
            &outcomes,
            head,
            parse,
            ProjectionScope::Child,
        )?
    } else {
        Vec::new()
    };
    let queue_outcomes = queue::fit_page(
        &mut rows,
        later,
        PAGE_MAX_BYTES.saturating_sub(earlier_bytes),
    );
    let page_count = rows.len();
    if !earlier.is_empty() && page_count < projected_count {
        let named = named_runs(&rows);
        earlier.retain(|id| named.contains(id));
    }
    let earlier_run_ids = EarlierRunIds::new(earlier).expect("a row names at most one own run");
    snapshot.commit()?;
    let joined_through = cursor_at(head);
    if page_count < projected_count || has_later {
        // A budget cut continues after the newest row kept, else after the whole stretch.
        let continues_after = if page_count < projected_count {
            rows[page_count - 1].sequence()
        } else {
            stretch
                .last()
                .expect("a stretch with more after it is read")
                .sequence
        };
        return Ok(TranscriptChildRunExpandResponse::Continuing(
            TranscriptChildRunExpandContinuing {
                run_id,
                parent_run_id,
                state: run.state,
                earlier_run_ids,
                entries: ReadEntries::new(rows).expect("a page holds at most limit rows"),
                has_more: True::default(),
                next_cursor: cursor_at(i64::from(continues_after)),
                joined_through,
                queue_outcomes,
            },
        ));
    }
    Ok(TranscriptChildRunExpandResponse::Terminal(
        TranscriptChildRunExpandTerminal {
            run_id,
            parent_run_id,
            state: run.state,
            earlier_run_ids,
            entries: ReadEntries::new(rows).expect("a page holds at most limit rows"),
            has_more: False::default(),
            next_cursor: Some(cursor_at(head.max(after_position))),
            joined_through: Some(joined_through),
        },
    ))
}

fn cursor_at(position: i64) -> EventCursor {
    encode_event_cursor(position).expect("a position read from the log is a cursor position")
}

#[cfg(test)]
mod tests {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::{Value, json};
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::transcript::limits::TRANSCRIPT_READ_LIMIT_MAX;
    use sidekicks_contracts::transcript::operations::TranscriptChildRunExpandResponse;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_store::events::test_log::AT;

    use super::expand_child_run;
    use crate::transcript::block_cut::MARKDOWN_PARSE;
    use crate::transcript::test_log::{TranscriptTestLog, wire_message};
    use crate::transcript::window::{TranscriptReadError, read_transcript_window};

    // `run_id`'s expansion after `after_cursor`.
    fn expand(
        log: &TranscriptTestLog,
        run_id: RunId,
        after_cursor: Option<&Value>,
    ) -> Result<TranscriptChildRunExpandResponse, TranscriptReadError> {
        let mut request = json!({ "runId": run_id });
        if let Some(cursor) = after_cursor {
            request["afterCursor"] = cursor.clone();
        }
        let request = serde_json::from_value(request).expect("the test's request reads");
        expand_child_run(
            &log.session_log.reader(),
            &|_: &SessionId| None,
            &request,
            &WireInstant::now(),
            MARKDOWN_PARSE,
        )
    }

    // Killed by a failed count failing the page, by the child's row dropped or left with no
    // summary, by a failed count read as complete, and by a page served when the child's state
    // cannot be read either.
    #[test]
    fn an_uncounted_child_is_marked_incomplete_and_an_unread_state_fails_the_page() {
        let log = TranscriptTestLog::new(crate::questions::schema::schema_parts());
        let session_log = &log.session_log;
        let child = log.child_run(session_log.run_id, "completed");
        session_log.piece(
            "agent.message.sent",
            child,
            "m1",
            Some((0, 1)),
            "One row.",
            AT,
        );
        let request = serde_json::from_value(json!({ "sessionId": session_log.session_id }))
            .expect("the test's request reads");
        // Only the child counts call `count`, and in a session's window only the children's reads
        // read the runs table, so refusing either fails just those reads.
        let read_refusing = |refuses_runs: bool| {
            let reader = session_log.reader();
            reader
                .authorizer(Some(move |context: AuthContext<'_>| {
                    let is_refused = matches!(
                        context.action,
                        AuthAction::Function {
                            function_name: "count"
                        }
                    ) || (refuses_runs
                        && matches!(
                            context.action,
                            AuthAction::Read {
                                table_name: "runs",
                                ..
                            }
                        ));
                    if is_refused {
                        Authorization::Deny
                    } else {
                        Authorization::Allow
                    }
                }))
                .expect("the test sets its authorizer");
            read_transcript_window(&reader, &|_: &SessionId| None, &request, MARKDOWN_PARSE)
        };
        let refused = read_refusing(true);
        assert!(
            matches!(
                &refused,
                Err(TranscriptReadError::Database(rusqlite::Error::SqliteFailure(failure, _)))
                    if failure.code == rusqlite::ErrorCode::AuthorizationForStatementDenied
            ),
            "a page whose child states cannot be read fails with SQLite's refusal: {refused:?}"
        );
        let page = read_refusing(false).expect("the window reads with the count refused");
        let page = wire_message(&page).0;
        let summary = &page["entries"]
            .as_array()
            .expect("a page holds entries")
            .iter()
            .find(|row| row["type"] == "agent.run.queued" && row["runId"] == json!(child))
            .expect("the child's creation row is on the page")["childRunSummary"];
        assert_eq!(summary["state"], "completed");
        assert_eq!(summary["eventCount"], 0);
        assert_eq!(summary["completeness"]["state"], "incomplete");
        assert_eq!(summary["completeness"]["cause"], "detailFetchFailed");
    }

    // Killed by an expansion reading only the child's own events, by one leaving out the
    // interventions on it or its own children's rows, by one reading the parent's, by a page
    // that leaves more without saying so, and by a lead run or an unknown run expanded.
    #[test]
    fn a_child_run_expands_to_its_rows_interventions_and_children_in_pages() {
        let log = TranscriptTestLog::new(crate::questions::schema::schema_parts());
        let session_log = &log.session_log;
        let child = log.child_run(session_log.run_id, "completed");
        session_log.reply("lead", Some((0, 1)), "The lead's own row.");
        for index in 0..TRANSCRIPT_READ_LIMIT_MAX {
            session_log.piece(
                "agent.message.sent",
                child,
                &format!("m{index}"),
                Some((0, 1)),
                "A child row.",
                AT,
            );
        }
        let (_, intervention_id) = log.intervention(child, "applied");
        let grandchild = log.child_run(child, "running");

        let Ok(TranscriptChildRunExpandResponse::Continuing(first)) = expand(&log, child, None)
        else {
            panic!("the child's rows fill more than one page");
        };
        let first = wire_message(&first).0;
        let next_cursor = first["nextCursor"].clone();
        let Ok(TranscriptChildRunExpandResponse::Terminal(last)) =
            expand(&log, child, Some(&next_cursor))
        else {
            panic!("the second page ends the child's rows");
        };
        let last = wire_message(&last).0;
        let rows: Vec<&Value> = [&first, &last]
            .iter()
            .flat_map(|page| page["entries"].as_array().expect("a page holds entries"))
            .collect();
        assert_eq!(rows.len(), TRANSCRIPT_READ_LIMIT_MAX + 3);
        assert!(
            rows.iter()
                .all(|row| row["content"]["body"] != "The lead's own row.")
        );
        assert!(rows.iter().any(|row| row["id"] == intervention_id));
        let grandchild_row = rows
            .iter()
            .find(|row| row["runId"] == json!(grandchild))
            .expect("the grandchild's creation row is read");
        assert_eq!(
            grandchild_row["childRunSummary"]["parentRunId"],
            json!(child)
        );

        let refusal_code = |run_id| match expand(&log, run_id, None) {
            Err(TranscriptReadError::Refused(refusal)) => refusal.code,
            other => panic!("the expansion is refused: {other:?}"),
        };
        assert_eq!(
            refusal_code(session_log.run_id),
            RefusalCode::AgentRunNotChild
        );
        assert_eq!(
            refusal_code(RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id")),
            RefusalCode::AgentRunNotFound
        );
    }
}
