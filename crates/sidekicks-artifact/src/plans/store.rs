//! The plan row's writes, each the statement its event's live write and a rebuild's fold share,
//! with the guards the live write keeps, the reads of the plans whose held request a run's end or a
//! restart lets go and of the plans a newer plan of their session supersedes, and the plans as a
//! run's end and the session list read them.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::plan::{
    PlanHoldEndedPayload, PlanHoldEndedReason, PlanId, PlanProposedPayload, PlanState,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::MAX_SAFE_SIGNED_INTEGER;
use sidekicks_session::plan_holds::{HeldPlan, PlanHolds};
use sidekicks_store::database::schema::SESSION_EVENTS_TYPE_INDEX;
use sidekicks_store::database::session_scope::SessionScopedSql;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

static INSERT_PLAN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO plans
  (id, session_id, run_id, artifact_id, title, step_count, file_count,
   holds_request, state, created_at)
  VALUES (@id, @sessionId, @runId, @artifactId, @title, @steps, @files,
          @holdsRequest, '{waiting}', @createdAt)",
        waiting = <&'static str>::from(PlanState::Waiting)
    )
});

// Reopens a plan only while it waits on a request its driver holds.
static END_HOLD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE plans SET state = '{open}'
  WHERE id = @planId AND session_id = @sessionId AND state = '{waiting}' AND holds_request = 1",
        open = <&'static str>::from(PlanState::Open),
        waiting = <&'static str>::from(PlanState::Waiting)
    )
});

// Reopens a waiting plan a newer plan of its session took the place of, whether or not it holds a
// request.
static SUPERSEDE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE plans SET state = '{open}'
  WHERE id = @planId AND session_id = @sessionId AND state = '{waiting}'",
        open = <&'static str>::from(PlanState::Open),
        waiting = <&'static str>::from(PlanState::Waiting)
    )
});

// Both the card and its attention entry follow proposal order even if the clock went back.
// Seek backwards from the hold's end to the first proposal of either plan. On rebuild the
// later log can still contain damaged rows, even before the session records a skipped range.
static NEWER_CARD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "EXISTS (
        SELECT 1 FROM plans AS newer
        WHERE newer.session_id = plans.session_id AND newer.state = '{waiting}'
          AND newer.id = (
            SELECT json_extract(proposal.payload, '$.planId')
            FROM session_events AS proposal INDEXED BY {SESSION_EVENTS_TYPE_INDEX}
            WHERE proposal.session_id = plans.session_id AND proposal.type = '{proposed}'
              AND proposal.sequence < @read_bound
              AND CASE WHEN {unskipped} THEN
                json_extract(proposal.payload, '$.planId') IN (plans.id, newer.id)
              END
            ORDER BY proposal.sequence DESC LIMIT 1
          )
      )",
        waiting = <&'static str>::from(PlanState::Waiting),
        proposed = SessionEventType::PlanProposed.as_str(),
        unskipped = outside_skipped_ranges_sql("proposal"),
    )
});

/// The run to name on the restored wait, absent if a newer card stands. Read under the session
/// append lock before ending a hand-off. Fails on a database error or an unreadable run id.
pub(crate) fn restored_plan_run(
    connection: &Connection,
    plan_id: PlanId,
) -> rusqlite::Result<Option<RunId>> {
    let sql = format!(
        "SELECT run_id FROM plans WHERE id = @planId AND NOT {}",
        *NEWER_CARD_SQL
    );
    connection
        .query_row(
            &sql,
            named_params! {
                "@planId": plan_id.text().as_str(),
                "@read_bound": MAX_SAFE_SIGNED_INTEGER,
            },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )
        .optional()
}

// A hand-off that ended before admission releases the provider's hold and clears its verdict.
static WAIT_AGAIN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE plans
  SET state = CASE WHEN {newer} THEN '{open}' ELSE '{waiting}' END,
      holds_request = 0, fresh_session_id = NULL, hand_off_failure = NULL,
      resolved_by = NULL, resolved_at = NULL
  WHERE id = @planId AND session_id = @sessionId AND state = '{handed_off}'",
        newer = *NEWER_CARD_SQL,
        open = <&'static str>::from(PlanState::Open),
        waiting = <&'static str>::from(PlanState::Waiting),
        handed_off = <&'static str>::from(PlanState::HandedOff)
    )
});

// The preceding statement restored the plan only if every other waiting plan was older.
static REOPEN_OLDER_WAITING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE plans SET state = '{open}'
  WHERE session_id = @sessionId AND state = '{waiting}' AND id <> @planId AND EXISTS (
    SELECT 1 FROM plans AS put_back
    WHERE put_back.id = @planId AND put_back.state = '{waiting}'
      AND put_back.session_id = plans.session_id
  )",
        open = <&'static str>::from(PlanState::Open),
        waiting = <&'static str>::from(PlanState::Waiting)
    )
});

// Settles a waiting plan with a verdict.
static SETTLE_VERDICT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE plans
  SET state = @state, fresh_session_id = @freshSessionId, resolved_by = @resolvedBy,
      resolved_at = @resolvedAt
  WHERE id = @planId AND session_id = @sessionId AND state = '{waiting}'",
        waiting = <&'static str>::from(PlanState::Waiting)
    )
});

// The plans of one run still waiting on a held request.
static HELD_PLANS_OF_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, session_id FROM plans
  WHERE run_id = @runId AND state = '{waiting}' AND holds_request = 1",
        waiting = <&'static str>::from(PlanState::Waiting)
    )
});

// The plans of one session still waiting, on a held request or on none.
static WAITING_PLANS_OF_SESSION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id FROM plans WHERE session_id = @sessionId AND state = '{waiting}'",
        waiting = <&'static str>::from(PlanState::Waiting)
    )
});

// The plans of every run still waiting on a held request.
static HELD_PLANS_SQL: LazyLock<SessionScopedSql> = LazyLock::new(|| {
    SessionScopedSql::new("session_id", |session_condition| {
        format!(
            "SELECT id, session_id FROM plans
  WHERE state = '{waiting}' AND holds_request = 1 {session_condition}",
            waiting = <&'static str>::from(PlanState::Waiting)
        )
    })
});

/// The plans table as a run's end and the session list read it.
pub struct StoredPlanHolds;

/// The plan's row as `proposed` writes it, waiting, at `created_at`. Refused when the plan is
/// already recorded.
pub(crate) fn insert_plan_statement(
    proposed: &PlanProposedPayload,
    created_at: &WireInstant,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(INSERT_PLAN_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", proposed.plan_id.text().as_str()),
            text_binding("@sessionId", proposed.session_id.text().as_str()),
            text_binding("@runId", proposed.run_id.text().as_str()),
            text_binding("@artifactId", proposed.artifact_id.text().as_str()),
            text_binding("@title", &proposed.title),
            (
                Cow::Borrowed("@steps"),
                Value::Integer(i64::try_from(proposed.step_count.get()).expect("safe integer")),
            ),
            (
                Cow::Borrowed("@files"),
                Value::Integer(i64::try_from(proposed.file_count.get()).expect("safe integer")),
            ),
            (
                Cow::Borrowed("@holdsRequest"),
                Value::Integer(i64::from(proposed.holds_request)),
            ),
            text_binding("@createdAt", created_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Applies `ended` in one write. Supersession reopens any waiting plan. An ended hand-off
/// leaves the newest card waiting by proposal order before `read_bound`. Its last statement
/// checks that the event names the proposing run exactly when the card returns. All other
/// reasons reopen only a waiting plan whose provider holds a request.
pub(crate) fn hold_end_statements(
    ended: &PlanHoldEndedPayload,
    read_bound: i64,
) -> Vec<WriteStatement> {
    let bindings = || {
        vec![
            text_binding("@sessionId", ended.session_id.text().as_str()),
            text_binding("@planId", ended.plan_id.text().as_str()),
        ]
    };
    let plan_statement = |sql: &'static str, bindings, expected_row_count| WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count,
    };
    match ended.reason {
        PlanHoldEndedReason::Superseded => {
            vec![plan_statement(SUPERSEDE_SQL.as_str(), bindings(), Some(1))]
        }
        PlanHoldEndedReason::FreshSessionGone => {
            let mut restore = bindings();
            restore.push(("@read_bound".into(), read_bound.into()));
            let mut guard = bindings();
            let run = ended.restored_run_id.as_ref().map(RunId::text);
            let state = if run.is_some() {
                PlanState::Waiting
            } else {
                PlanState::Open
            };
            guard.push(text_binding("@state", state.into()));
            guard.push(nullable_text_binding(
                "@runId",
                run.as_ref().map(UuidText::as_str),
            ));
            vec![
                plan_statement(WAIT_AGAIN_SQL.as_str(), restore, Some(1)),
                plan_statement(REOPEN_OLDER_WAITING_SQL.as_str(), bindings(), None),
                plan_statement(
                    "SELECT 1 FROM plans WHERE id = @planId AND session_id = @sessionId
                       AND state = @state AND (@runId IS NULL OR run_id = @runId)",
                    guard,
                    Some(1),
                ),
            ]
        }
        PlanHoldEndedReason::Interrupted
        | PlanHoldEndedReason::Withdrawn
        | PlanHoldEndedReason::RunEnded => {
            vec![plan_statement(END_HOLD_SQL.as_str(), bindings(), Some(1))]
        }
    }
}

/// A verdict that settled `plan_id` in `state`, from `device_id` at `resolved_at`, naming the
/// session it was handed off to when it was; refused unless the plan waits.
pub fn settle_verdict_statement(
    session_id: SessionId,
    plan_id: &PlanId,
    state: PlanState,
    fresh_session_id: Option<&SessionId>,
    device_id: &DeviceId,
    resolved_at: &WireInstant,
) -> WriteStatement {
    let fresh_session_text = fresh_session_id.map(SessionId::text);
    WriteStatement {
        sql: Cow::Borrowed(SETTLE_VERDICT_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@planId", plan_id.text().as_str()),
            text_binding("@state", state.into()),
            nullable_text_binding(
                "@freshSessionId",
                fresh_session_text.as_ref().map(UuidText::as_str),
            ),
            text_binding("@resolvedBy", device_id.as_str()),
            text_binding("@resolvedAt", resolved_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// `plan.hold.ended` for `plan_id` of `session_id`, for `reason`, with the statements that reopen
/// it, run in order in the event's write.
pub(crate) fn hold_end_write(
    session_id: SessionId,
    plan_id: PlanId,
    reason: PlanHoldEndedReason,
    restored_run_id: Option<RunId>,
) -> (Vec<WriteStatement>, SessionEventDraft) {
    let ended = PlanHoldEndedPayload {
        session_id,
        plan_id,
        reason,
        restored_run_id,
    };
    let statements = hold_end_statements(&ended, MAX_SAFE_SIGNED_INTEGER);
    let event = SessionEventDraft::of_session(session_id, &SessionEvent::PlanHoldEnded(ended))
        .expect("a plan.hold.ended payload names only checked ids");
    (statements, event)
}

/// The plans of `session_id`, or of every session when it is `None`, still waiting on a request
/// their driver holds. Fails as SQLite does, or when a stored id does not read.
pub fn read_held_plans(
    connection: &Connection,
    session_id: Option<&SessionId>,
) -> rusqlite::Result<Vec<HeldPlan>> {
    HELD_PLANS_SQL.query(connection, session_id, held_plan_of_row)
}

/// The plans of `session_id` still waiting, whether or not they hold a request. Fails as SQLite
/// does, or when a stored id does not read.
pub(crate) fn read_waiting_plans_of_session(
    connection: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<PlanId>> {
    connection
        .prepare_cached(&WAITING_PLANS_OF_SESSION_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| text_column(row, 0, |text| PlanId::new(&text)),
        )?
        .collect()
}

impl PlanHolds for StoredPlanHolds {
    fn read_held_plans_of_run(
        &self,
        connection: &Connection,
        run_id: &RunId,
    ) -> rusqlite::Result<Vec<HeldPlan>> {
        connection
            .prepare_cached(&HELD_PLANS_OF_RUN_SQL)?
            .query_map(
                named_params! { "@runId": run_id.text().as_str() },
                held_plan_of_row,
            )?
            .collect()
    }

    fn hold_end_write(
        &self,
        held: HeldPlan,
        reason: PlanHoldEndedReason,
    ) -> (Vec<WriteStatement>, SessionEventDraft) {
        hold_end_write(held.session_id, held.plan_id, reason, None)
    }

    // An indexed lookup of the session's plans.
    fn waiting_plan_sql(&self, session_id_sql: &str) -> String {
        format!(
            "EXISTS (SELECT 1 FROM plans WHERE plans.session_id = {session_id_sql}
                AND plans.state = '{waiting}')",
            waiting = <&'static str>::from(PlanState::Waiting)
        )
    }
}

// A held plan's row, as both reads select it.
fn held_plan_of_row(row: &Row<'_>) -> rusqlite::Result<HeldPlan> {
    Ok(HeldPlan {
        plan_id: text_column(row, 0, |text| PlanId::new(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
    })
}
