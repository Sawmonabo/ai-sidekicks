//! The `interventions` row: the statements that write it, each guarded so a write decided from a
//! stale read is refused whole, the read of a row by its id or saved under a reused idempotency
//! key, the read of whether a limit's interrupt of a run is pending, the settle at start of a
//! pending retry or an unaccepted guarded stop, and the record of an interrupt whose queue
//! hold's release failed to settle the run's waiting messages.

use std::borrow::Cow;
use std::str::FromStr as _;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::driver::length_limits::{
    PROVIDER_FAILURE_DETAIL_MAX_LEN, PROVIDER_FALLBACK_ACTION_MAX_LEN,
};
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use sidekicks_contracts::run::events::{
    AgentInterventionExpiredPayload, AgentInterventionExpiredState, AgentInterventionFailedPayload,
    AgentInterventionFailedState, DaemonInterventionActor, InterventionActor,
    InterventionDeviceActor,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    InterruptScope, InterventionId, InterventionState, InterventionType, RunLimit,
};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, UuidText};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::run_control::InterruptPendingChoice;
use sidekicks_store::database::session_scope::SessionScopedSql;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, json_list_binding, nullable_text_binding,
    text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

use crate::interventions::interrupt_queue::InterruptChoice;
use crate::queue_store::NO_NEWER_CURRENT_LEAD_RUN_SQL;
use crate::run::read::{LiveRun, newest_open_turn_sql};
use crate::run::restart::PendingInterrupt;

/// A new intervention as its `requested` row records it; `payload` is its type's own fields, as
/// JSON text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RequestedIntervention {
    /// The intervention.
    pub(crate) intervention_id: InterventionId,
    /// The run it acts on.
    pub(crate) target_run_id: RunId,
    /// What it does.
    pub(crate) intervention_type: InterventionType,
    /// Its type's own fields, as JSON text.
    pub(crate) payload: String,
    /// The run version the request was decided against.
    pub(crate) expected_run_version: SafeInt<0>,
    /// The requester's key, which a retry reuses.
    pub(crate) client_idempotency_key: ClientUuid,
    /// The device a person's request came from; `None` on the daemon's own.
    pub(crate) device_id: Option<DeviceId>,
}

/// The states an intervention moves out of: the two before its outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnresolvedInterventionState {
    /// Asked for.
    Requested,
    /// Taken by the daemon.
    Accepted,
}

impl From<UnresolvedInterventionState> for InterventionState {
    fn from(state: UnresolvedInterventionState) -> Self {
        match state {
            UnresolvedInterventionState::Requested => Self::Requested,
            UnresolvedInterventionState::Accepted => Self::Accepted,
        }
    }
}

/// An intervention state past its outcome, which no move leaves.
#[derive(Debug, thiserror::Error)]
#[error("an intervention in {} has an outcome", <&'static str>::from(*.0))]
pub(crate) struct InterventionResolvedError(InterventionState);

impl TryFrom<InterventionState> for UnresolvedInterventionState {
    type Error = InterventionResolvedError;

    fn try_from(state: InterventionState) -> Result<Self, Self::Error> {
        match state {
            InterventionState::Requested => Ok(Self::Requested),
            InterventionState::Accepted => Ok(Self::Accepted),
            InterventionState::Applied
            | InterventionState::Rejected
            | InterventionState::Degraded
            | InterventionState::Expired
            | InterventionState::Failed => Err(InterventionResolvedError(state)),
        }
    }
}

/// Why a stored state is not one an intervention leaves.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UnresolvedStateError {
    /// The stored word is no intervention state.
    #[error("the stored state is not an intervention state")]
    Unreadable(#[source] serde_json::Error),
    /// The state is an outcome.
    #[error(transparent)]
    Resolved(InterventionResolvedError),
}

/// The stored state word `text` of a row a read selected for having no outcome yet; any other
/// state fails it, as a broken row.
pub(crate) fn unresolved_state_of(
    text: String,
) -> Result<UnresolvedInterventionState, UnresolvedStateError> {
    closed_word::<InterventionState>(text)
        .map_err(UnresolvedStateError::Unreadable)
        .and_then(|state| {
            UnresolvedInterventionState::try_from(state).map_err(UnresolvedStateError::Resolved)
        })
}

/// Who an intervention is from, read from its stored device: the device a person's came from, or
/// the daemon for its own, which names none.
pub(crate) fn stored_actor(device: Option<InterventionDeviceActor>) -> InterventionActor {
    device.map_or(
        InterventionActor::Daemon(DaemonInterventionActor::Value),
        InterventionActor::Device,
    )
}

/// One move of an intervention's row, each arm carrying only the states it may leave. Only a
/// rejected or failed row carries a reason, and only a degraded one a fallback. A request expires
/// only before dispatch: once dispatched, the driver's verdict stands. Only a restart that ends the
/// run for a stop still pending moves a `requested` row to `applied`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InterventionTransition {
    /// `requested` to `accepted`.
    Accept,
    /// To `expired`.
    Expire {
        /// The state it leaves.
        from: UnresolvedInterventionState,
    },
    /// To `rejected`, with why.
    Reject {
        /// The state it leaves.
        from: UnresolvedInterventionState,
        /// The machine-readable cause.
        reason: FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>,
    },
    /// `accepted` to `failed`: its dispatch threw, never completed (a daemon death among them), or
    /// was never sent because the run ended and was continued before it.
    Fail {
        /// The thrown error's code, else its message, or why it never completed or was never
        /// sent.
        reason: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    },
    /// To `applied`.
    Apply {
        /// The state it leaves.
        from: UnresolvedInterventionState,
    },
    /// `accepted` to `degraded`, with the fallback taken where the driver named one.
    Degrade {
        /// The fallback taken.
        fallback_action: Option<FreeFormText<PROVIDER_FALLBACK_ACTION_MAX_LEN>>,
    },
}

/// An intervention as saved, read back for a request that reused its idempotency key or whose row
/// reached an outcome another write gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedIntervention {
    /// The intervention.
    pub(crate) intervention_id: InterventionId,
    /// What it does.
    pub(crate) intervention_type: InterventionType,
    /// Where it stands.
    pub(crate) state: InterventionState,
    /// Its type's own fields, as JSON text.
    pub(crate) payload: String,
    /// Why it was rejected, on a rejected row.
    pub(crate) rejection_reason: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// Why its dispatch threw, never completed or was never sent, on a failed row.
    pub(crate) failure_reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

// Changes no row when the key was already spent on this run, so the write that carries it is
// refused and nothing saved is replaced.
static INSERT_REQUESTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO interventions
    (id, target_run_id, type, state, payload, expected_run_version, client_idempotency_key,
     device_id, created_at)
  VALUES (@id, @target_run_id, @type, '{}', @payload, @expected_run_version,
          @client_idempotency_key, @device_id, {DATABASE_NOW_SQL})
  ON CONFLICT (target_run_id, client_idempotency_key) DO NOTHING",
        <&'static str>::from(InterventionState::Requested)
    )
});

static MOVE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE interventions
    SET state = @to,
        rejection_reason = @rejection_reason,
        failure_reason = @failure_reason,
        fallback_action = @fallback_action,
        resolved_at = CASE WHEN @to = '{}' THEN NULL ELSE {DATABASE_NOW_SQL} END
  WHERE id = @id
    AND state = @from",
        <&'static str>::from(InterventionState::Accepted)
    )
});

const RUN_AT_VERSION_SQL: &str = "SELECT 1 FROM runs
  WHERE run_id = @run_id
    AND run_version = @run_version";

const RUN_IN_STATES_SQL: &str = "SELECT 1 FROM runs
  WHERE run_id = @run_id
    AND state IN (SELECT value FROM json_each(@states))";

// An interrupt of the run at one limit that has no outcome yet.
static PENDING_LIMIT_INTERRUPT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM interventions
   WHERE target_run_id = @run_id
     AND type = '{}'
     AND state IN ('{}', '{}')
     AND json_extract(payload, '$.limit') = @limit
   LIMIT 1",
        <&'static str>::from(InterventionType::Interrupt),
        <&'static str>::from(InterventionState::Requested),
        <&'static str>::from(InterventionState::Accepted)
    )
});

static SELECT_LIMIT_INTERRUPT_PENDING_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT EXISTS ({})", *PENDING_LIMIT_INTERRUPT_SQL));

// An accepted scope can lose its exchange even after the startup scan. This predicate
// runs in the reader and again inside the transition that would apply the interrupt.
fn stored_scope_matches_sql(expected_version: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM runs WHERE runs.run_id = interventions.target_run_id
             AND runs.run_version = {expected_version} AND {})",
        scope_matches_sql(
            "json_extract(interventions.payload, '$.scope.turnNumber')",
            "json_extract(interventions.payload, '$.scope.exchangeEventId')",
        )
    )
}

/// Only a plain, unscoped stop is authoritative before acceptance. A scoped one also
/// needs its original version, turn and any exchange at the time of the decision.
pub(crate) static STOP_AUTHORIZED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "CASE WHEN json_extract(interventions.payload, '$.scope') IS NOT NULL
            THEN interventions.state = '{}' AND {}
            ELSE interventions.state <> '{}' OR (
              json_extract(interventions.payload, '$.deliverFirst') IS NULL
              AND json_extract(interventions.payload, '$.pending') IS NOT '{}')
         END",
        <&'static str>::from(InterventionState::Accepted),
        stored_scope_matches_sql("interventions.expected_run_version"),
        <&'static str>::from(InterventionState::Requested),
        <&'static str>::from(InterruptPendingChoice::ReturnToDraft),
    )
});

// RunWriter swaps the run row before its companions and appends the turn end after
// them. The original turn must still be open and the swap must be the only advance.
static SCOPE_AFTER_SWAP_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM interventions WHERE id = @id AND {}",
        stored_scope_matches_sql("interventions.expected_run_version + 1")
    )
});

/// A settlement based on a pending scoped stop must still own the turn at the swap.
pub(crate) fn scope_after_swap_statement(id: &InterventionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(SCOPE_AFTER_SWAP_SQL.as_str()),
        bindings: StatementBindings::Named(vec![text_binding("@id", id.text().as_str())]),
        expected_row_count: Some(1),
    }
}

// An interrupt that never reached acceptance must not change the queue after restart.
// An accepted scope is also lost if the turn or exchange has changed. Expire it
// before the restart decides whether a pause should hold or a stop should win.
static SELECT_INTERRUPTED_REQUESTS_SQL: LazyLock<SessionScopedSql> = LazyLock::new(|| {
    SessionScopedSql::new("runs.session_id", |session_condition| {
        format!(
            "SELECT interventions.id, interventions.target_run_id, interventions.state,
       interventions.device_id, runs.session_id, interventions.type
  FROM interventions JOIN runs ON runs.run_id = interventions.target_run_id
  WHERE interventions.state IN ('{requested}', '{accepted}')
    AND (interventions.type = '{retry}' OR
        (interventions.type = '{interrupt}' AND NOT ({authorized})))
    {session_condition}
  ORDER BY interventions.created_at, interventions.id",
            retry = <&'static str>::from(InterventionType::FasterModelRetry),
            authorized = *STOP_AUTHORIZED_SQL,
            interrupt = <&'static str>::from(InterventionType::Interrupt),
            requested = <&'static str>::from(InterventionState::Requested),
            accepted = <&'static str>::from(InterventionState::Accepted)
        )
    })
});

// The reason an accepted retry records when the daemon went down before its outcome.
static RETRY_LOST_TO_RESTART: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new(
            "The background service restarted before the retry's outcome was known".to_owned(),
        )
        .expect("the reason is non-blank and within the cap")
    });

const SELECT_BY_IDEMPOTENCY_KEY_SQL: &str =
    "SELECT id, type, state, payload, rejection_reason, failure_reason FROM interventions
  WHERE target_run_id = @target_run_id AND client_idempotency_key = @client_idempotency_key";

const SELECT_BY_ID_SQL: &str =
    "SELECT id, type, state, payload, rejection_reason, failure_reason FROM interventions
  WHERE id = @id";

/// The statement that records a new intervention, refused when its key is already spent.
pub(crate) fn insert_requested_intervention_statement(
    intervention: &RequestedIntervention,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(INSERT_REQUESTED_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", intervention.intervention_id.text().as_str()),
            text_binding("@target_run_id", intervention.target_run_id.text().as_str()),
            text_binding(
                "@type",
                <&'static str>::from(intervention.intervention_type),
            ),
            text_binding("@payload", &intervention.payload),
            (
                Cow::Borrowed("@expected_run_version"),
                Value::Integer(i64::from(intervention.expected_run_version)),
            ),
            text_binding(
                "@client_idempotency_key",
                intervention.client_idempotency_key.as_str(),
            ),
            nullable_text_binding(
                "@device_id",
                intervention.device_id.as_ref().map(DeviceId::as_str),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement that moves an intervention's row, refused unless the row is still in the state
/// `transition` leaves. Every move but the one to `accepted` is an outcome and stamps when it was
/// reached.
pub(crate) fn move_intervention_statement(
    intervention_id: &InterventionId,
    transition: &InterventionTransition,
) -> WriteStatement {
    let mut rejection_reason = None;
    let mut failure_reason = None;
    let mut fallback_action = None;
    let (from, to) = match transition {
        InterventionTransition::Accept => {
            (InterventionState::Requested, InterventionState::Accepted)
        }
        InterventionTransition::Expire { from } => ((*from).into(), InterventionState::Expired),
        InterventionTransition::Reject { from, reason } => {
            rejection_reason = Some(reason.as_str());
            ((*from).into(), InterventionState::Rejected)
        }
        InterventionTransition::Fail { reason } => {
            failure_reason = Some(reason.as_str());
            (InterventionState::Accepted, InterventionState::Failed)
        }
        InterventionTransition::Apply { from } => ((*from).into(), InterventionState::Applied),
        InterventionTransition::Degrade {
            fallback_action: fallback,
        } => {
            fallback_action = fallback.as_ref().map(FreeFormText::as_str);
            (InterventionState::Accepted, InterventionState::Degraded)
        }
    };
    WriteStatement {
        sql: Cow::Borrowed(MOVE_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", intervention_id.text().as_str()),
            text_binding("@from", <&'static str>::from(from)),
            text_binding("@to", <&'static str>::from(to)),
            nullable_text_binding("@rejection_reason", rejection_reason),
            nullable_text_binding("@failure_reason", failure_reason),
            nullable_text_binding("@fallback_action", fallback_action),
        ]),
        expected_row_count: Some(1),
    }
}

/// A guard that refuses its write unless the run is still at `run_version`.
pub fn run_at_version_statement(run_id: &RunId, run_version: i64) -> WriteStatement {
    run_at_scope_statement(run_id, run_version, None)
}

// The same run may have entered a new turn without changing version. A person's message
// also closes the exchange independently of either endpoint's run.
fn scope_matches_sql(turn_number: &str, event_id: &str) -> String {
    format!(
        "runs.parent_run_id IS NULL AND {}
         AND ({}) IS {turn_number}
         AND ({event_id} IS NULL OR EXISTS (
             SELECT 1 FROM session_exchanges AS pair
              WHERE pair.latest_event_id = {event_id}
                AND runs.session_id IN (pair.session_id, pair.peer_session_id)))",
        NO_NEWER_CURRENT_LEAD_RUN_SQL.as_str(),
        newest_open_turn_sql("runs.run_id")
    )
}

static RUN_AT_SCOPE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{RUN_AT_VERSION_SQL} AND {}",
        scope_matches_sql("@turn_number", "@event_id")
    )
});

/// At acceptance and after driver resolution, require the same version, observed turn
/// (including its absence) and, for the peer, the same exchange.
pub(crate) fn run_at_scope_statement(
    run_id: &RunId,
    run_version: i64,
    scope: Option<&InterruptScope>,
) -> WriteStatement {
    let mut bindings = vec![
        text_binding("@run_id", run_id.text().as_str()),
        (Cow::Borrowed("@run_version"), Value::Integer(run_version)),
    ];
    let sql = if let Some(scope) = scope {
        bindings.push((
            Cow::Borrowed("@turn_number"),
            scope.turn_number.map(i64::from).into(),
        ));
        bindings.push(nullable_text_binding(
            "@event_id",
            scope.exchange_event_id.as_ref().map(FreeFormText::as_str),
        ));
        RUN_AT_SCOPE_SQL.as_str()
    } else {
        RUN_AT_VERSION_SQL
    };
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

/// A guard that refuses its write unless the run is in one of `states`.
pub(crate) fn run_in_states_statement(run_id: &RunId, states: &[RunState]) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RUN_IN_STATES_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", run_id.text().as_str()),
            json_list_binding("@states", &states),
        ]),
        expected_row_count: Some(1),
    }
}

/// The intervention saved on `target_run_id` under `client_idempotency_key`, if one is, read on
/// `reader`. Fails when the read fails or a stored column does not read as its type.
pub(crate) fn read_intervention_by_idempotency_key(
    reader: &Connection,
    target_run_id: &RunId,
    client_idempotency_key: &ClientUuid,
) -> rusqlite::Result<Option<SavedIntervention>> {
    reader
        .prepare_cached(SELECT_BY_IDEMPOTENCY_KEY_SQL)?
        .query_row(
            named_params! {
                "@target_run_id": target_run_id.text().as_str(),
                "@client_idempotency_key": client_idempotency_key.as_str(),
            },
            saved_intervention,
        )
        .optional()
}

/// The intervention saved as `intervention_id`, if one is, read on `reader`. Fails when the read
/// fails or a stored column does not read as its type.
pub(crate) fn read_intervention(
    reader: &Connection,
    intervention_id: &InterventionId,
) -> rusqlite::Result<Option<SavedIntervention>> {
    reader
        .prepare_cached(SELECT_BY_ID_SQL)?
        .query_row(
            named_params! { "@id": intervention_id.text().as_str() },
            saved_intervention,
        )
        .optional()
}

// A row of the saved-intervention reads.
fn saved_intervention(row: &rusqlite::Row<'_>) -> rusqlite::Result<SavedIntervention> {
    Ok(SavedIntervention {
        intervention_id: text_column(row, 0, |text| InterventionId::new(&text))?,
        intervention_type: text_column(row, 1, closed_word)?,
        state: text_column(row, 2, closed_word)?,
        payload: row.get(3)?,
        rejection_reason: optional_text_column(row, 4, FreeFormText::new)?,
        failure_reason: optional_text_column(row, 5, FreeFormText::new)?,
    })
}

/// A guard that refuses its write while an interrupt of `run_id` at `limit` is `requested` or
/// `accepted`, so one limit's interrupt of a run is pending once at a time.
pub(crate) fn no_pending_limit_interrupt_statement(
    run_id: &RunId,
    limit: RunLimit,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(PENDING_LIMIT_INTERRUPT_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", run_id.text().as_str()),
            text_binding("@limit", <&'static str>::from(limit)),
        ]),
        expected_row_count: Some(0),
    }
}

/// Whether an interrupt of `run_id` at `limit` is `requested` or `accepted`, read on `reader`.
/// Fails as the read fails.
pub(crate) fn is_limit_interrupt_pending(
    reader: &Connection,
    run_id: &RunId,
    limit: RunLimit,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(&SELECT_LIMIT_INTERRUPT_PENDING_SQL)?
        .query_row(
            named_params! {
                "@run_id": run_id.text().as_str(),
                "@limit": <&'static str>::from(limit),
            },
            |row| row.get(0),
        )
}

/// A pending retry, an unaccepted guarded stop or a stop whose scope was lost at restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterruptedRequest {
    intervention_id: InterventionId,
    intervention_type: InterventionType,
    target_run_id: RunId,
    /// The run's session.
    pub session_id: SessionId,
    state: UnresolvedInterventionState,
    actor: InterventionActor,
}

impl InterruptedRequest {
    /// The exact acceptance a fresh restart decision found had lost its turn or exchange.
    pub(crate) fn lost_stop(run: &LiveRun, row: &PendingInterrupt) -> Option<Self> {
        if row.authorized || row.state != UnresolvedInterventionState::Accepted {
            return None;
        }
        Some(Self {
            intervention_id: row.intervention_id,
            intervention_type: InterventionType::Interrupt,
            target_run_id: run.run_id,
            session_id: run.run.session_id,
            state: row.state,
            actor: row.actor.clone(),
        })
    }
}

/// The guarded move and event that settle one request left over at startup.
pub struct RequestSettlement {
    /// The row's move, refused unless the row is still in the state it was read in.
    pub statement: WriteStatement,
    /// The move's `agent.intervention.*` event.
    pub event: SessionEventDraft,
}

/// The requests the daemon cannot carry over. Read before reopening sessions or
/// under the hold protecting one rebuilt session. Fails on a bad row or read.
pub fn read_interrupted_requests(
    reader: &Connection,
    session_id: Option<&SessionId>,
) -> rusqlite::Result<Vec<InterruptedRequest>> {
    SELECT_INTERRUPTED_REQUESTS_SQL.query(reader, session_id, |row| {
        Ok(InterruptedRequest {
            intervention_id: text_column(row, 0, |text| InterventionId::new(&text))?,
            target_run_id: text_column(row, 1, |text| RunId::new(&text))?,
            state: text_column(row, 2, unresolved_state_of)?,
            actor: stored_actor(optional_text_column(
                row,
                3,
                closed_word::<InterventionDeviceActor>,
            )?),
            session_id: text_column(row, 4, |text| SessionId::new(&text))?,
            intervention_type: text_column(row, 5, closed_word)?,
        })
    })
}

/// An unaccepted request or a lost interrupt scope expires. An accepted retry fails because its
/// outcome went with the old process. Fails if the event cannot be drafted.
pub fn settle_request_after_restart(
    request: &InterruptedRequest,
) -> Result<RequestSettlement, SessionEventDraftError> {
    let InterruptedRequest {
        intervention_id,
        intervention_type,
        target_run_id,
        session_id,
        state,
        actor,
    } = request.clone();
    let (transition, event) = match (state, intervention_type) {
        (UnresolvedInterventionState::Requested, _) | (_, InterventionType::Interrupt) => (
            InterventionTransition::Expire { from: state },
            SessionEvent::AgentInterventionExpired(AgentInterventionExpiredPayload {
                session_id,
                intervention_id,
                target_run_id,
                intervention_type,
                state: AgentInterventionExpiredState::Value,
                actor,
            }),
        ),
        (UnresolvedInterventionState::Accepted, InterventionType::FasterModelRetry) => (
            InterventionTransition::Fail {
                reason: RETRY_LOST_TO_RESTART.clone(),
            },
            SessionEvent::AgentInterventionFailed(AgentInterventionFailedPayload {
                session_id,
                intervention_id,
                target_run_id,
                intervention_type,
                state: AgentInterventionFailedState::Value,
                actor,
                failure_reason: RETRY_LOST_TO_RESTART.clone(),
            }),
        ),
    };
    let mut statement = move_intervention_statement(&intervention_id, &transition);
    if state == UnresolvedInterventionState::Accepted
        && intervention_type == InterventionType::Interrupt
    {
        statement.sql = Cow::Owned(format!(
            "{} AND NOT ({})",
            statement.sql, *STOP_AUTHORIZED_SQL
        ));
    }
    Ok(RequestSettlement {
        statement,
        event: SessionEventDraft::of_session(session_id, &event)?,
    })
}

/// An interrupt whose queue hold went while what it held back was left unsettled: the run and the
/// person's choice for its waiting messages, which the queue settles again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnreleasedInterrupt {
    /// The interrupt.
    pub intervention_id: InterventionId,
    /// The run it held.
    pub run_id: RunId,
    /// The choice its release had to apply.
    pub choice: InterruptChoice,
}

const RECORD_UNRELEASED_SQL: &str = "UPDATE interventions
  SET unreleased_choice = @choice, unreleased_deliver_first = @deliver_first
  WHERE id = @id";

const CLEAR_UNRELEASED_SQL: &str = "UPDATE interventions
  SET unreleased_choice = NULL, unreleased_deliver_first = NULL
  WHERE id = @id";

// The session's unsettled releases through the partial index on them, which every hold of a
// session's queue reads and which is empty but for a release that failed, oldest first.
const SELECT_UNRELEASED_SQL: &str = "SELECT interventions.id, interventions.target_run_id,
       interventions.unreleased_choice, interventions.unreleased_deliver_first
  FROM interventions INDEXED BY idx_interventions_unreleased
    JOIN runs ON runs.run_id = interventions.target_run_id
  WHERE interventions.unreleased_choice IS NOT NULL AND runs.session_id = ?
  ORDER BY interventions.created_at, interventions.id";

static SELECT_SESSIONS_WITH_UNRELEASED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT runs.session_id
  FROM interventions INDEXED BY idx_interventions_unreleased
    JOIN runs ON runs.run_id = interventions.target_run_id
  WHERE interventions.unreleased_choice IS NOT NULL AND {}",
        sidekicks_store::events::session::ownership::writable_sql("runs.session_id")
    )
});

/// The statement that records `choice` as left unsettled by the release of the queue hold
/// `intervention_id` took; refused when no row is saved as `intervention_id`.
pub fn record_unreleased_statement(
    intervention_id: &InterventionId,
    choice: InterruptChoice,
) -> WriteStatement {
    let deliver_first = choice.deliver_first.map(|item_id| item_id.text());
    WriteStatement {
        sql: Cow::Borrowed(RECORD_UNRELEASED_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", intervention_id.text().as_str()),
            text_binding("@choice", <&'static str>::from(choice.pending)),
            nullable_text_binding(
                "@deliver_first",
                deliver_first.as_ref().map(UuidText::as_str),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement that clears what [`record_unreleased_statement`] recorded on `intervention_id`,
/// once settled; a row purged meanwhile changes nothing.
pub fn clear_unreleased_statement(intervention_id: &InterventionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(CLEAR_UNRELEASED_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@id",
            intervention_id.text().as_str(),
        )]),
        expected_row_count: None,
    }
}

/// Every interrupt of a run of `session_id` whose release left its choice unsettled, read on
/// `reader`, oldest first. Fails when the read fails or a stored column does not read as its type.
pub fn read_unreleased_interrupts(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<UnreleasedInterrupt>> {
    reader
        .prepare_cached(SELECT_UNRELEASED_SQL)?
        .query_map([session_id.text().as_str()], |row| {
            Ok(UnreleasedInterrupt {
                intervention_id: text_column(row, 0, |text| InterventionId::new(&text))?,
                run_id: text_column(row, 1, |text| RunId::new(&text))?,
                choice: InterruptChoice {
                    pending: text_column(row, 2, |text| InterruptPendingChoice::from_str(&text))?,
                    deliver_first: optional_text_column(row, 3, |text| QueueItemId::new(&text))?,
                },
            })
        })?
        .collect()
}

/// Every writable session with an interrupt whose release left its choice unsettled.
/// Fails when the read fails or a stored id does not read as its type.
pub fn read_sessions_with_unreleased_interrupts(
    reader: &Connection,
) -> rusqlite::Result<Vec<SessionId>> {
    reader
        .prepare_cached(&SELECT_SESSIONS_WITH_UNRELEASED_SQL)?
        .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
        .collect()
}
