//! Request receipts for workflow steps. The queue identifies a step execution, the runs
//! projection identifies its descendants, and the original usage events identify the payer.
//! The completion event freezes one reading. Reads always derive the latest receipt from
//! the requests, including charges that arrived after failure or completion.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::runs::record::queued_steps_sql;
use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::provider::account::record::BillingMode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::{
    WorkflowCost, WorkflowModeCost, WorkflowPayerCost, WorkflowSpend,
};
use sidekicks_store::database::statement::json_list_value;
use sidekicks_store::database::stored_column::{
    closed_word, optional_safe_int_column, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::usage::{charged_run_sql, request_charges_sql};

// Materialize only charges of sessions with agent steps on the requested page.
// The second grouping gives one row per payer across the run, with a null position.
static COSTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH RECURSIVE roots AS MATERIALIZED (
            SELECT workflow_run_id, session_id, execution_index, run_id
              FROM ({openings})
             WHERE workflow_run_id IN (SELECT value FROM json_each(?1))
               AND (?3 IS NULL OR execution_index = ?3)
        ), owners(workflow, session_id, position, run_id) AS (
            SELECT * FROM roots
            UNION
            SELECT owner.workflow, owner.session_id, owner.position, child.run_id
              FROM owners AS owner JOIN runs AS child
                ON child.session_id = owner.session_id AND child.parent_run_id = owner.run_id
        ), charges AS ({charges}), shares AS MATERIALIZED (
            SELECT owner.workflow, owner.position, charge.charged_account, charge.billing_mode,
                   SUM(charge.figure) AS micros,
                   SUM(CASE WHEN charge.figure IS NULL THEN charge.tokens END) AS pending,
                   MIN(charge.sequence) AS first_use
              FROM owners AS owner JOIN charges AS charge
                ON charge.session_id = owner.session_id AND charge.run_id = owner.run_id
             GROUP BY owner.workflow, owner.position, charge.charged_account, charge.billing_mode
            HAVING micros > 0 OR pending IS NOT NULL
        )
        SELECT * FROM shares WHERE ?2
        UNION ALL
        SELECT workflow, NULL, charged_account, billing_mode,
               SUM(micros), SUM(pending), MIN(first_use)
          FROM shares WHERE ?3 IS NULL GROUP BY workflow, charged_account, billing_mode
        ORDER BY first_use",
        openings = queued_steps_sql(),
        charges = request_charges_sql("SELECT DISTINCT session_id FROM roots"),
    )
});

/// One committed view of a run and, when requested, each execution in it.
#[derive(Default)]
pub(crate) struct RunCosts {
    /// Combined charges for the run when any were recorded.
    pub(crate) total: Option<WorkflowCost>,
    /// Requested step charges keyed by execution index.
    pub(crate) steps: HashMap<SafeInt<0>, WorkflowCost>,
}

#[derive(Clone, Copy)]
enum ReceiptScope {
    Totals,
    Full,
    Step(SafeInt<0>),
}

fn read_costs(
    reader: &Connection,
    runs: &[WorkflowRunId],
    scope: ReceiptScope,
) -> rusqlite::Result<HashMap<WorkflowRunId, RunCosts>> {
    let (include_steps, execution) = match scope {
        ReceiptScope::Totals => (false, None),
        ReceiptScope::Full => (true, None),
        ReceiptScope::Step(index) => (true, Some(i64::from(index))),
    };
    let mut costs = HashMap::<WorkflowRunId, RunCosts>::new();
    if runs.is_empty() {
        return Ok(costs);
    }
    let mut statement = reader.prepare_cached(&COSTS)?;
    let mut rows = statement.query((json_list_value(&runs), include_steps, execution))?;
    while let Some(row) = rows.next()? {
        let workflow = text_column(row, 0, |id| WorkflowRunId::new(&id))?;
        let run = costs.entry(workflow).or_default();
        let cost = match optional_safe_int_column(row, 1)? {
            Some(position) => run.steps.entry(position).or_default(),
            None => run.total.get_or_insert_with(WorkflowCost::default),
        };
        let billing_mode =
            optional_text_column(row, 3, closed_word)?.unwrap_or(BillingMode::Unknown);
        let spend = WorkflowSpend {
            usd_micros: optional_safe_int_column(row, 4)?.map(UsdMicros),
            unpriced_tokens: optional_safe_int_column(row, 5)?,
        };
        add_share(&mut cost.total, spend)?;
        let index = cost
            .modes
            .iter()
            .position(|mode| mode.billing_mode == billing_mode)
            .unwrap_or_else(|| {
                cost.modes.push(WorkflowModeCost {
                    billing_mode,
                    total: WorkflowSpend::default(),
                    payers: Vec::new(),
                });
                cost.modes.len() - 1
            });
        let mode = &mut cost.modes[index];
        add_share(&mut mode.total, spend)?;
        mode.payers.push(WorkflowPayerCost {
            provider_account_id: text_column(row, 2, closed_word)?,
            spend,
        });
    }
    Ok(costs)
}

fn add_share(total: &mut WorkflowSpend, spend: WorkflowSpend) -> rusqlite::Result<()> {
    fn sum(
        current: Option<SafeInt<0>>,
        next: SafeInt<0>,
        column: usize,
    ) -> rusqlite::Result<SafeInt<0>> {
        let value = current.unwrap_or(SafeInt::ZERO).get() + next.get();
        SafeInt::new(value).ok_or_else(|| {
            rusqlite::Error::IntegralValueOutOfRange(
                column,
                i64::try_from(value).expect("the sum of two safe integers fits in i64"),
            )
        })
    }
    if let Some(amount) = spend.usd_micros {
        total.usd_micros = Some(UsdMicros(sum(
            total.usd_micros.map(|amount| amount.0),
            amount.0,
            4,
        )?));
    }
    if let Some(tokens) = spend.unpriced_tokens {
        total.unpriced_tokens = Some(sum(total.unpriced_tokens, tokens, 5)?);
    }
    Ok(())
}

/// The totals of a page, omitting runs that spent nothing.
pub(crate) fn run_totals(
    reader: &Connection,
    runs: &[WorkflowRunId],
) -> rusqlite::Result<HashMap<WorkflowRunId, WorkflowCost>> {
    Ok(read_costs(reader, runs, ReceiptScope::Totals)?
        .into_iter()
        .filter_map(|(id, cost)| cost.total.map(|total| (id, total)))
        .collect())
}

/// Read one run and all of its step receipts in the same snapshot.
pub(crate) fn run_costs(reader: &Connection, run: WorkflowRunId) -> rusqlite::Result<RunCosts> {
    Ok(read_costs(reader, &[run], ReceiptScope::Full)?
        .remove(&run)
        .unwrap_or_default())
}

/// One step receipt, read on completion or when a step changes. Execution indexes are
/// unique within a run.
pub fn execution_cost(
    reader: &Connection,
    run: WorkflowRunId,
    index: SafeInt<0>,
) -> rusqlite::Result<Option<WorkflowCost>> {
    Ok(read_costs(reader, &[run], ReceiptScope::Step(index))?
        .remove(&run)
        .and_then(|mut costs| costs.steps.remove(&index)))
}

// Walk up from the charged runs, using the same queue key as the receipt. A mixed
// request names no single run, so follow its token event ids instead. Only one step
// is read at a time, even when a single late price covers many.
static CHANGED_STEP: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH RECURSIVE charged(id) AS (
            SELECT ?2 WHERE ?2 IS NOT NULL
            UNION
            SELECT {charged_run}
              FROM session_events AS cost
              JOIN json_each(cost.payload, '$.pricedEvents') AS pair
              JOIN session_events AS token ON token.session_id = cost.session_id
                   AND token.id = json_extract(pair.value, '$.eventId')
             WHERE cost.session_id = ?1 AND cost.sequence = ?3
            UNION
            SELECT child.parent_run_id FROM charged
              JOIN runs AS child ON child.run_id = charged.id AND child.session_id = ?1
             WHERE child.parent_run_id IS NOT NULL
        )
        SELECT workflow_run_id, execution_index FROM ({openings})
         WHERE session_id = ?1 AND run_id IN charged
           AND (workflow_run_id, execution_index) > (?4, ?5)
         ORDER BY workflow_run_id, execution_index LIMIT 1",
        charged_run = charged_run_sql(),
        openings = queued_steps_sql(),
    )
});

/// Which request ownership changed. Ordinary prices and tokens coalesce by run.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ChargeSource {
    /// Usage recorded on one run.
    Run(RunId),
    /// A price without a common run, keyed by its session event sequence.
    Price(SafeInt<0>),
}

impl ChargeSource {
    /// The next affected step in the committed session.
    pub(crate) fn next_step(
        self,
        reader: &Connection,
        session: SessionId,
        after: Option<(WorkflowRunId, u64)>,
    ) -> rusqlite::Result<Option<(WorkflowRunId, u64)>> {
        let (run, price) = match self {
            Self::Run(run) => (Some(run.to_string()), None),
            Self::Price(sequence) => (None, Some(i64::from(sequence))),
        };
        let (workflow, position) = after.map_or_else(
            || (String::new(), 0),
            |(run, index)| {
                (
                    run.to_string(),
                    i64::try_from(index).expect("a safe step index fits i64"),
                )
            },
        );
        reader
            .prepare_cached(&CHANGED_STEP)?
            .query_row(
                (session.text().as_str(), run, price, workflow, position),
                |row| {
                    Ok((
                        text_column(row, 0, |id| WorkflowRunId::new(&id))?,
                        safe_int_column::<0>(row, 1)?.get(),
                    ))
                },
            )
            .optional()
    }
}
