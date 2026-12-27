//! A going run's status as a function of its steps, the run event a change of that status implies,
//! how the time the run waits on people moves with it, and the statements that store both and a
//! re-pinned run's version. Every write that changes a step, and the fold that rebuilds the rows
//! from the log, read the same answers, so the run row follows the log.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::WorkflowVersionId;
use sidekicks_contracts::workflow::run::events::WorkflowResumedStep;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{
    WorkflowRunStatus, WorkflowStepStatus, WorkflowWaitCause,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

/// What the status rules read of a going run's steps, kept as counts so a write or the fold keeps
/// them as it applies each change rather than scanning the run again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RunStepCounts {
    /// True once any step of the run was admitted.
    pub(crate) has_admitted_step: bool,
    /// Steps `running`: admitted, started or winding down.
    pub(crate) running: usize,
    /// Steps the memory gate holds before they start.
    pub(crate) waiting_memory: usize,
    /// Steps readied and not yet admitted.
    pub(crate) pending: usize,
    /// Steps `waiting`, whatever the cause.
    pub(crate) waiting: usize,
    /// Waits on an account or a timer, which count toward the run cap.
    pub(crate) automatic_waits: usize,
    /// Failed steps whose failure parks the run: failed under `onError: stop`.
    pub(crate) parking_failures: usize,
    /// Stopped steps, each of which the daemon's stop cut and parks the run.
    pub(crate) parking_stops: usize,
}

impl RunStepCounts {
    /// Moves one step from `from`, its status and wait cause, to `to`; `from` is `None` for a step
    /// new to the run. A settled status counts nowhere.
    pub(crate) fn moved(
        &mut self,
        from: Option<(WorkflowStepStatus, Option<WorkflowWaitCause>)>,
        to: (WorkflowStepStatus, Option<WorkflowWaitCause>),
    ) {
        if let Some(from) = from {
            self.count(from, false);
        }
        self.count(to, true);
    }

    /// Records that a step of the run was admitted.
    pub(crate) fn admitted(&mut self) {
        self.has_admitted_step = true;
    }

    /// Records a failed step whose failure parks the run.
    pub(crate) fn parked(&mut self) {
        self.parking_failures += 1;
    }

    /// Records that a person's Resume lifted a failed step's park, which runs it again.
    pub(crate) fn unparked(&mut self) {
        shift(&mut self.parking_failures, false);
    }

    /// Records a stopped step, which parks the run.
    pub(crate) fn stop_parked(&mut self) {
        self.parking_stops += 1;
    }

    /// Records that a person's Resume lifted a stopped step's park, which runs it again.
    pub(crate) fn stop_unparked(&mut self) {
        shift(&mut self.parking_stops, false);
    }

    // Counts one step in, or out of, the counts of `status`, and of its account wait.
    fn count(
        &mut self,
        (status, wait_cause): (WorkflowStepStatus, Option<WorkflowWaitCause>),
        is_in: bool,
    ) {
        let counted = match status {
            WorkflowStepStatus::Pending => &mut self.pending,
            WorkflowStepStatus::Running => &mut self.running,
            WorkflowStepStatus::WaitingMemory => &mut self.waiting_memory,
            WorkflowStepStatus::Waiting => &mut self.waiting,
            WorkflowStepStatus::Succeeded
            | WorkflowStepStatus::Failed
            | WorkflowStepStatus::Stopped
            | WorkflowStepStatus::Skipped
            | WorkflowStepStatus::Canceled => return,
        };
        shift(counted, is_in);
        if status == WorkflowStepStatus::Waiting
            && matches!(
                wait_cause,
                Some(WorkflowWaitCause::Account | WorkflowWaitCause::Timer)
            )
        {
            shift(&mut self.automatic_waits, is_in);
        }
    }
}

// Adds one to `count`, or takes one from it.
fn shift(count: &mut usize, is_in: bool) {
    *count = if is_in {
        *count + 1
    } else {
        count
            .checked_sub(1)
            .expect("a step leaves only a status it was counted in")
    };
}

/// A going run's status as its steps give it. The ended statuses never come from here: each comes
/// only from its own run event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoingRunStatus {
    /// No step admitted yet.
    New,
    /// A step runs, is held for memory or is ready to admit, with no failed or stopped park.
    Running,
    /// Only waits are left, a failed or stopped park beside them included.
    Waiting,
    /// A failed step parked the run and no step waits: `failed` with no `finished_at`.
    FailedPark,
    /// A stopped step parked the run, with no failed park and no step waiting: `stopped`, which
    /// never has a `finished_at`.
    StoppedPark,
    /// Every step settled: the run's ending, not this status, writes what follows.
    Settled,
}

/// The status `counts` give a going run, by the first rule that holds: nothing admitted is new; a
/// step running, held for memory or pending, with no park, is running; a waiting step is waiting;
/// a failed park is a parked failure; a stopped park is a stopped park; else every step settled.
pub(crate) fn going_run_status(counts: &RunStepCounts) -> GoingRunStatus {
    let has_failed_park = counts.parking_failures > 0;
    let has_stopped_park = counts.parking_stops > 0;
    let has_park = has_failed_park || has_stopped_park;
    if !counts.has_admitted_step {
        GoingRunStatus::New
    } else if !has_park && counts.running + counts.waiting_memory + counts.pending > 0 {
        GoingRunStatus::Running
    } else if counts.waiting > 0 {
        GoingRunStatus::Waiting
    } else if has_failed_park {
        GoingRunStatus::FailedPark
    } else if has_stopped_park {
        GoingRunStatus::StoppedPark
    } else {
        GoingRunStatus::Settled
    }
}

/// The run event a move between two going statuses implies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunStatusChange {
    /// `workflow.run.waiting`: the run went from running to only waits.
    Waiting,
    /// `workflow.run.resumed`: the run went back to running from a wait or a park.
    Resumed,
    /// `workflow.run.failed` with the park marker: the run parked on a failed step.
    FailedPark,
    /// `workflow.run.stopped`: the run parked on a stopped step, with no failed park.
    StoppedPark,
}

/// The run event the move from `before` to `after` implies, or `None` where the move has none:
/// the first admission's own event starts the run, an unchanged status repeats nothing, and a
/// settled run's ending decides what it writes.
pub(crate) fn run_status_change(
    before: GoingRunStatus,
    after: GoingRunStatus,
) -> Option<RunStatusChange> {
    match (before, after) {
        (GoingRunStatus::Running, GoingRunStatus::Waiting) => Some(RunStatusChange::Waiting),
        (
            GoingRunStatus::Waiting | GoingRunStatus::FailedPark | GoingRunStatus::StoppedPark,
            GoingRunStatus::Running,
        ) => Some(RunStatusChange::Resumed),
        (
            GoingRunStatus::Running | GoingRunStatus::Waiting | GoingRunStatus::StoppedPark,
            GoingRunStatus::FailedPark,
        ) => Some(RunStatusChange::FailedPark),
        (GoingRunStatus::Running | GoingRunStatus::Waiting, GoingRunStatus::StoppedPark) => {
            Some(RunStatusChange::StoppedPark)
        }
        _ => None,
    }
}

/// The run's person-wait columns: when its open wait on people began, and the milliseconds its
/// closed ones took.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RunPersonWait {
    /// The instant of the `workflow.run.waiting` that opened the wait, while one is open.
    pub(crate) since: Option<WireInstant>,
    /// The milliseconds of every closed wait on people.
    pub(crate) total_ms: u64,
}

/// The person-wait columns after a change at `at`: a `Waiting` change opens a wait at `at` where
/// no step holds an automatic wait; a `Resumed`, `FailedPark` or `StoppedPark` change, or
/// `leaves_waiting` (which
/// the ending, Cancel and the crash sweep pass), closes an open one, adding the whole milliseconds
/// since it opened, never fewer than 0; anything else leaves the columns as they are.
pub(crate) fn person_wait_after(
    before: RunPersonWait,
    change: Option<RunStatusChange>,
    leaves_waiting: bool,
    automatic_waits: usize,
    at: &WireInstant,
) -> RunPersonWait {
    let closes = leaves_waiting
        || matches!(
            change,
            Some(
                RunStatusChange::Resumed
                    | RunStatusChange::FailedPark
                    | RunStatusChange::StoppedPark
            )
        );
    match before.since {
        Some(since) if closes => RunPersonWait {
            since: None,
            total_ms: before
                .total_ms
                .saturating_add(whole_milliseconds_between(&since, at)),
        },
        None if change == Some(RunStatusChange::Waiting) && automatic_waits == 0 => RunPersonWait {
            since: Some(at.clone()),
            total_ms: before.total_ms,
        },
        since => RunPersonWait {
            since,
            total_ms: before.total_ms,
        },
    }
}

// Only a going or parked run's status moves here; an ended run's row is never written again.
const RUN_STATUS_SQL: &str = "UPDATE workflow_runs SET status = @status,
    person_wait_since = @person_wait_since, person_wait_ms = @person_wait_ms
  WHERE id = @id AND finished_at IS NULL";

/// The statement that stores `status` and the person-wait columns `person_wait` on the row of run
/// `run_id`, refusing the write unless the run is still going or parked: what a turn's status move
/// writes and what a rebuild writes for the same move.
pub(crate) fn run_status_statement(
    run_id: WorkflowRunId,
    status: WorkflowRunStatus,
    person_wait: &RunPersonWait,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RUN_STATUS_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@status", <&'static str>::from(status)),
            nullable_text_binding(
                "@person_wait_since",
                person_wait.since.as_ref().map(WireInstant::as_str),
            ),
            (
                Cow::Borrowed("@person_wait_ms"),
                // No run waits the 292 million years past which the milliseconds overflow.
                Value::Integer(i64::try_from(person_wait.total_ms).unwrap_or(i64::MAX)),
            ),
            text_binding("@id", run_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The last summary publication in settlement order among the executions a repair keeps.
/// Also used when that same turn ends the run and posts results before the row changes.
pub(crate) static KEPT_SUMMARY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "CASE WHEN run.summary IS NOT NULL THEN (
           SELECT json_extract(event.payload, '$.publication.text')
             FROM session_events AS event
            WHERE event.session_id = run.session_id AND event.workflow_run_id = run.id
              AND event.type = 'workflow.step.completed'
              AND json_extract(event.payload, '$.publication.kind') = 'summary'
              AND json_extract(event.payload, '$.executionIndex') IN (SELECT value FROM json_each(@kept))
              AND {}
            ORDER BY event.sequence DESC LIMIT 1) END",
        outside_skipped_ranges_sql("event")
    )
});

static REPIN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workflow_runs AS run SET workflow_version_id = @workflow_version_id, summary = {}
         WHERE id = @id AND finished_at IS NULL",
        *KEPT_SUMMARY_SQL
    )
});

/// One JSON array keeps the number of SQL parameters independent of the run's length.
pub(crate) fn kept_indices(kept: &[WorkflowResumedStep]) -> String {
    let indices = kept
        .iter()
        .map(|step| step.execution_index)
        .collect::<Vec<_>>();
    serde_json::to_string(&indices).expect("execution indices serialize as integers")
}

/// Projects a repair before inserting any new attempts. Only the kept execution indices
/// survive from the previous walk. Each index identifies exactly one step within this run.
pub(crate) fn repin_statements(
    run_id: WorkflowRunId,
    workflow_version_id: WorkflowVersionId,
    kept: &[WorkflowResumedStep],
) -> [WriteStatement; 2] {
    let indices = kept_indices(kept);
    [
        WriteStatement {
            sql: Cow::Borrowed(&REPIN_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@kept", &indices),
                text_binding("@workflow_version_id", workflow_version_id.text().as_str()),
                text_binding("@id", run_id.text().as_str()),
            ]),
            expected_row_count: Some(1),
        },
        WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE workflow_steps SET is_active = 0
                 WHERE workflow_run_id = @id AND is_active
                   AND execution_index NOT IN (SELECT value FROM json_each(@kept))",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", run_id.text().as_str()),
                text_binding("@kept", &indices),
            ]),
            expected_row_count: None,
        },
    ]
}

/// The whole milliseconds from `from` to `to`; 0 where `to` is earlier or either does not read.
pub(crate) fn whole_milliseconds_between(from: &WireInstant, to: &WireInstant) -> u64 {
    from.unix_millisecond()
        .zip(to.unix_millisecond())
        .map_or(0, |(from, to)| {
            u64::try_from(to.saturating_sub(from)).unwrap_or(0)
        })
}
