//! The `agents` rows as the log keeps them in step: the lead from `session.created`, an agent
//! minted from a saved definition from the `agent.run.queued` that mints it, the binding an
//! applied switch lands from `agent.providerBinding.changed`, and the settled switch's clear from
//! either binding event. The daemon's own writes of the pending switch, the typed row and its
//! reads sit beside them. A rebuild writes every row through the live write's own statements and
//! keeps a pending switch, which no event carries, on a row whose birth it replayed.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use rusqlite::types::{Type, Value as SqlValue};
use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::agent::definition::{AgentId, AgentResolvedConfiguration, ToolName};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingSwitchPending, AgentProviderBindingChangedPayload,
    EffortToggleSelection, SwitchId,
};
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::queued::AgentRunQueuedPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};
use sidekicks_store::events::log_service::ProjectionError;
use sidekicks_store::events::projection::{
    ProjectionContradiction, SessionProjection, SessionProjectionFold,
};
use sidekicks_store::events::session::appender::UnsequencedEventEnvelope;
use sidekicks_store::events::session::read::readable_event_sql;

#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;

// Every type the fold reads: the lead's birth, a minted agent's, and a switch's two settlements.
const AGENTS_EVENT_TYPES: [SessionEventType; 4] = [
    SessionEventType::SessionCreated,
    SessionEventType::AgentRunQueued,
    SessionEventType::AgentProviderBindingChanged,
    SessionEventType::AgentProviderBindingChangeFailed,
];

const INSERT_AGENT_SQL: &str = "INSERT INTO agents
  (id, session_id, name, provider_name, model_id, provider_account_id, effort, options,
   output_speed, larger_window, resolved_configuration, ancestry, created_at, updated_at)
  VALUES (@agentId, @sessionId, @name, @providerName, @modelId, @providerAccountId, @effort,
          @options, @outputSpeed, @largerWindow, @resolvedConfiguration, @ancestry,
          @createdAt, @updatedAt)";

// A repeated birth may keep an existing row only in its own session. Both forms of
// birth must affect one row, so a conflicting owner refuses the entire transaction.
static INSERT_NEW_AGENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{INSERT_AGENT_SQL}
  ON CONFLICT(id) DO UPDATE SET id = excluded.id
  WHERE agents.session_id = excluded.session_id"
    )
});

// An agent's birth over the row a rebuild kept for its pending switch, which it leaves standing.
static REFRESH_AGENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{INSERT_AGENT_SQL}
  ON CONFLICT(id) DO UPDATE SET
    name = excluded.name,
    provider_name = excluded.provider_name, model_id = excluded.model_id,
    provider_account_id = excluded.provider_account_id, effort = excluded.effort,
    options = excluded.options, output_speed = excluded.output_speed,
    larger_window = excluded.larger_window,
    resolved_configuration = excluded.resolved_configuration, ancestry = excluded.ancestry,
    created_at = excluded.created_at, updated_at = excluded.updated_at
  WHERE agents.session_id = excluded.session_id"
    )
});

// An applied switch's binding, which clears the pending switch it settles.
const LAND_BINDING_SQL: &str = "UPDATE agents SET
    provider_name = @providerName, model_id = @modelId, provider_account_id = @providerAccountId,
    effort = @effort, options = @options, output_speed = @outputSpeed,
    larger_window = @largerWindow,
    name = COALESCE(@name, name),
    resolved_configuration = COALESCE(@resolvedConfiguration, resolved_configuration),
    pending_switch = CASE WHEN json_extract(pending_switch, '$.switchId') = @switchId
                          THEN NULL ELSE pending_switch END,
    updated_at = @updatedAt
  WHERE id = @agentId AND session_id = @sessionId";

const WRITE_PENDING_SWITCH_SQL: &str = "UPDATE agents
  SET pending_switch = @pendingSwitch, updated_at = @updatedAt WHERE id = @agentId";

// Clears the pending switch `@switchId` names; a switch replaced since is left standing.
const CLEAR_PENDING_SWITCH_SQL: &str =
    "UPDATE agents SET pending_switch = NULL, updated_at = @updatedAt
  WHERE id = @agentId AND (@sessionId IS NULL OR session_id = @sessionId)
    AND json_extract(pending_switch, '$.switchId') = @switchId";

// A rebuild keeps the rows holding a pending switch, which the log cannot write again.
const CLEAR_SESSION_AGENTS_SQL: &str =
    "DELETE FROM agents WHERE session_id = ? AND pending_switch IS NULL";

// A kept row whose birth the rebuild did not replay, one in a range of the log it skipped.
const DELETE_UNBORN_AGENTS_SQL: &str = "DELETE FROM agents
  WHERE session_id = @sessionId AND id NOT IN (SELECT value FROM json_each(@bornAgentIds))";

const AGENT_COLUMNS: &str = "id, session_id, name, provider_name, model_id, provider_account_id,
  effort, options, output_speed, larger_window, resolved_configuration, ancestry,
  pending_switch, created_at, updated_at";

static SELECT_AGENT_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = @agentId"));

static SELECT_SESSION_AGENTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE session_id = @sessionId
  ORDER BY created_at, rowid"
    )
});

static SELECT_PENDING_SWITCHES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE pending_switch IS NOT NULL
  ORDER BY created_at, rowid"
    )
});

/// Whether an interrupt a pending switch asked for has gone out: `requested` until the run
/// accepted it, then `dispatched`, so a restart sends it again only when it never went out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterruptDispatch {
    /// Asked for and not yet accepted by the run.
    Requested,
    /// Accepted by the run.
    Dispatched,
}

/// The switch an agent has pending as its row stores it: the record its acknowledgment and
/// `agent.subscribe` carry, with the device that asked for it and, on a switch that interrupts,
/// how far the interrupt went, neither of which a caller is ever sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredPendingSwitch {
    /// Retain the scope until this selection settles, including across a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_toggle: Option<EffortToggleSelection>,
    /// The record a caller is sent.
    #[serde(flatten)]
    pub switch: AgentBindingSwitchPending,
    /// The device whose connection carried the switch, which its settlement names.
    pub actor: DeviceId,
    /// How far the interrupt went, present exactly when the switch asked for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt_dispatch: Option<InterruptDispatch>,
}

/// An agent of a session as its row holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRow {
    /// The agent.
    pub agent_id: AgentId,
    /// Its session.
    pub session_id: SessionId,
    /// Its name.
    pub name: ToolName,
    /// The binding it runs on now, its account the one the binding pins, `None` for one that
    /// follows the provider's current account.
    pub binding: AgentProviderBinding,
    /// The definition applied at birth or on the latest use of a scratch lead.
    pub resolved_configuration: Option<AgentResolvedConfiguration>,
    /// The agent's ancestors, from the lead down to its parent.
    pub ancestry: Vec<AgentTreeMember>,
    /// The switch it has pending.
    pub pending_switch: Option<StoredPendingSwitch>,
    /// When it joined the session, in the stored form.
    pub created_at: WireInstant,
    /// When its row last moved, in the stored form.
    pub updated_at: String,
}

/// The `agents` rows as a rebuild replaces them, keeping each pending switch.
#[derive(Clone, Copy, Debug)]
pub struct AgentsProjection;

// The agents a rebuild of `session_id` has written so far: an agent's first birth refreshes the
// row the clear kept for its pending switch, and any later one keeps what is there; a kept row
// whose birth never came is dropped once the log is read.
struct AgentsFold {
    session_id: SessionId,
    born: HashSet<AgentId>,
}

// What an agent's birth does to a row already holding its id.
enum BirthConflict {
    // Leaves it as it is.
    Keep,
    // Writes the birth's columns over it, its pending switch kept.
    Refresh,
}

/// The statements that keep the agents in step with an append, run in the append's own write for
/// each event it stores. Fails when the event's payload does not read as its type's, which refuses
/// the append.
pub fn agents_projection_statements(
    envelope: &UnsequencedEventEnvelope,
) -> Result<Vec<WriteStatement>, ProjectionError> {
    if !AGENTS_EVENT_TYPES.contains(&envelope.event_type()) {
        return Ok(Vec::new());
    }
    let event = SessionEvent::from_payload(envelope.event_type(), envelope.payload())?;
    Ok(event_statements(
        envelope.session_id(),
        &event,
        envelope.occurred_at.as_str(),
        |_| BirthConflict::Keep,
    )?)
}

/// Writes `record` as the switch `agent_id` has pending, replacing any it had. Refused when the
/// agent has no row.
pub fn write_pending_switch(agent_id: &AgentId, record: &StoredPendingSwitch) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(WRITE_PENDING_SWITCH_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding(
                "@pendingSwitch",
                &serde_json::to_string(record).expect("a pending switch writes as JSON"),
            ),
            text_binding("@updatedAt", WireInstant::now().as_str()),
            text_binding("@agentId", agent_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Clears the switch `switch_id` that `agent_id` has pending. Refused when the agent has another
/// pending, or none, so a switch replaced since is never cleared.
pub fn clear_pending_switch(agent_id: &AgentId, switch_id: &SwitchId) -> WriteStatement {
    WriteStatement {
        expected_row_count: Some(1),
        ..clear_statement(None, agent_id, switch_id, WireInstant::now().as_str())
    }
}

/// The row of `agent_id`, or `None` when the table holds none. Fails as SQLite does, or when a
/// stored column does not read as its type.
pub fn read_agent_row(
    connection: &Connection,
    agent_id: &AgentId,
) -> rusqlite::Result<Option<AgentRow>> {
    connection
        .prepare_cached(&SELECT_AGENT_SQL)?
        .query_row(
            named_params! { "@agentId": agent_id.text().as_str() },
            agent_row,
        )
        .optional()
}

/// The rows of `session_id`'s agents, in the order they joined it. Fails as [`read_agent_row`]
/// does.
pub fn read_session_agents(
    connection: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<AgentRow>> {
    connection
        .prepare_cached(&SELECT_SESSION_AGENTS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            agent_row,
        )?
        .collect()
}

/// Agents awaiting a switch, oldest first. Fails if SQLite or a stored row cannot be read.
pub fn read_pending_switches(connection: &Connection) -> rusqlite::Result<Vec<AgentRow>> {
    connection
        .prepare_cached(&SELECT_PENDING_SWITCHES_SQL)?
        .query_map([], agent_row)?
        .collect()
}

// Readable failures in one session. Keep the individual row keys for searching the refusals.
static SWITCH_FAILURES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT failed.rowid AS event_key, failed.sequence,
                json_extract(failed.payload, '$.agentId') AS agent,
                json_extract(failed.payload, '$.switchId') AS switch_id
           FROM session_events AS failed
          WHERE failed.session_id = @session_id AND failed.type = '{failed}'
            AND {readable} AND json_valid(failed.payload)
            AND json_extract(failed.payload, '$.sessionId') = @session_id",
        failed = SessionEventType::AgentProviderBindingChangeFailed.as_str(),
        readable = readable_event_sql("failed"),
    )
});

static SWITCH_FAILED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (
           SELECT 1 FROM ({})
            WHERE sequence > @after AND agent = @agent_id AND switch_id = @switch_id)",
        *SWITCH_FAILURES_SQL,
    )
});

/// Each readable switch row's key and whether to omit its notice. A search sees the whole
/// session, so join against the failures once before matching text or reading snippets.
pub(crate) fn switch_notice_keys_sql() -> String {
    let current = serde_json::to_value(AgentBindingChangeSource::CurrentAccount)
        .expect("a closed word serializes");
    format!(
        "WITH failures AS MATERIALIZED ({failures})
         SELECT event_key, FALSE FROM failures
         UNION ALL
         SELECT changed.rowid, failure.sequence IS NOT NULL
           FROM session_events AS changed
           LEFT JOIN failures AS failure
             ON failure.agent = json_extract(changed.payload, '$.agentId')
            AND failure.switch_id = json_extract(changed.payload, '$.switchId')
            AND failure.sequence > changed.sequence
            AND json_extract(changed.payload, '$.sessionId') = @session_id
            AND json_extract(changed.payload, '$.source') = '{current}'
          WHERE changed.session_id = @session_id AND changed.type = '{changed}'
            AND {readable} AND json_valid(changed.payload)",
        failures = *SWITCH_FAILURES_SQL,
        changed = SessionEventType::AgentProviderBindingChanged.as_str(),
        current = current.as_str().expect("a closed word serializes as text"),
        readable = readable_event_sql("changed"),
    )
}

/// Whether this switch has a readable failure after `after` and before `read_bound`.
/// Admission checks from the start of the log (-1). Cancellation records no failure.
/// Fails if SQLite cannot read the log.
pub fn switch_failed_after(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
    switch_id: &SwitchId,
    after: i64,
    read_bound: i64,
) -> rusqlite::Result<bool> {
    reader.prepare_cached(&SWITCH_FAILED_SQL)?.query_row(
        named_params! {
            "@session_id": session_id.text().as_str(),
            "@agent_id": agent_id.text().as_str(),
            "@switch_id": switch_id.as_str(),
            "@after": after,
            "@read_bound": read_bound,
        },
        |row| row.get(0),
    )
}

/// A refusal on the new account's first request replaces the landing's transcript notice,
/// even when the refusal is on another page. Fails if SQLite cannot read the log.
pub(crate) fn is_refused_account_move(
    reader: &Connection,
    change: &AgentProviderBindingChangedPayload,
    sequence: i64,
    read_bound: i64,
) -> rusqlite::Result<bool> {
    if change.source != AgentBindingChangeSource::CurrentAccount {
        return Ok(false);
    }
    switch_failed_after(
        reader,
        &change.session_id,
        &change.agent_id,
        &change.switch_id,
        sequence,
        read_bound,
    )
}

impl SessionProjection for AgentsProjection {
    fn name(&self) -> &'static str {
        "agents"
    }

    fn event_types(&self) -> &[SessionEventType] {
        &AGENTS_EVENT_TYPES
    }

    fn clear_statements(&self, session_id: &SessionId) -> Vec<WriteStatement> {
        vec![WriteStatement {
            sql: Cow::Borrowed(CLEAR_SESSION_AGENTS_SQL),
            bindings: StatementBindings::Positional(vec![SqlValue::Text(
                session_id.text().as_str().to_owned(),
            )]),
            expected_row_count: None,
        }]
    }

    fn fold(&self, session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        Box::new(AgentsFold {
            session_id: *session_id,
            born: HashSet::new(),
        })
    }
}

impl SessionProjectionFold for AgentsFold {
    fn apply(
        &mut self,
        envelope: &EventEnvelope,
        event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        statements.extend(event_statements(
            self.session_id,
            event,
            envelope.occurred_at.as_str(),
            |agent_id| {
                if self.born.insert(*agent_id) {
                    BirthConflict::Refresh
                } else {
                    BirthConflict::Keep
                }
            },
        )?);
        Ok(())
    }

    fn closing_statements(&self) -> Vec<WriteStatement> {
        let born: Vec<String> = self
            .born
            .iter()
            .map(|agent_id| agent_id.text().as_str().to_owned())
            .collect();
        vec![WriteStatement {
            sql: Cow::Borrowed(DELETE_UNBORN_AGENTS_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding(
                    "@bornAgentIds",
                    &serde_json::to_string(&born).expect("a list of ids writes as JSON"),
                ),
            ]),
            expected_row_count: None,
        }]
    }
}

// The statements `event`, occurring at `occurred_at`, writes; `conflict_of` answers what a birth
// does to a row already holding its agent.
fn event_statements(
    session_id: SessionId,
    event: &SessionEvent,
    occurred_at: &str,
    mut conflict_of: impl FnMut(&AgentId) -> BirthConflict,
) -> Result<Vec<WriteStatement>, ProjectionContradiction> {
    let owner = match event {
        SessionEvent::SessionCreated(created) => created.session_id,
        SessionEvent::AgentRunQueued(queued) => queued.session_id(),
        SessionEvent::AgentProviderBindingChanged(changed) => changed.session_id,
        SessionEvent::AgentProviderBindingChangeFailed(failed) => failed.session_id,
        _ => return Ok(Vec::new()),
    };
    if owner != session_id {
        return Err(ProjectionContradiction(
            "The agent event belongs to a different session".to_owned(),
        ));
    }
    let agent = match event {
        SessionEvent::SessionCreated(created) => {
            let Some(lead) = &created.main_agent else {
                return Ok(Vec::new());
            };
            lead
        }
        SessionEvent::AgentRunQueued(AgentRunQueuedPayload::ResolvedAgent(queued)) => {
            &queued.resolved_agent
        }
        SessionEvent::AgentRunQueued(AgentRunQueuedPayload::SessionAgent(queued)) => {
            return Ok(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "SELECT 1 WHERE NOT EXISTS (
                       SELECT 1 FROM agents WHERE id = ? AND session_id <> ?)",
                ),
                bindings: StatementBindings::Positional(vec![
                    queued.agent_id.to_string().into(),
                    session_id.to_string().into(),
                ]),
                expected_row_count: Some(1),
            }]);
        }
        SessionEvent::AgentProviderBindingChanged(changed)
            if changed.inherited_from_parent.is_none() =>
        {
            return Ok(vec![land_binding_statement(changed, occurred_at)]);
        }
        SessionEvent::AgentProviderBindingChangeFailed(failed) => {
            return Ok(vec![clear_statement(
                Some(session_id),
                &failed.agent_id,
                &failed.switch_id,
                occurred_at,
            )]);
        }
        _ => return Ok(Vec::new()),
    };
    let sql = match conflict_of(&agent.agent_id) {
        BirthConflict::Keep => INSERT_NEW_AGENT_SQL.as_str(),
        BirthConflict::Refresh => REFRESH_AGENT_SQL.as_str(),
    };
    let mut bindings = vec![
        text_binding("@agentId", agent.agent_id.text().as_str()),
        text_binding("@sessionId", session_id.text().as_str()),
        text_binding("@name", agent.name.as_str()),
        nullable_text_binding(
            "@resolvedConfiguration",
            agent
                .resolved_configuration
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .expect("the resolved agent configuration writes as JSON")
                .as_deref(),
        ),
        text_binding(
            "@ancestry",
            &serde_json::to_string(&agent.ancestry).expect("the agent's ancestry writes as JSON"),
        ),
        text_binding("@createdAt", agent.created_at.as_str()),
        text_binding("@updatedAt", occurred_at),
    ];
    bindings.extend(binding_columns(&agent.binding));
    Ok(vec![WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }])
}

// The binding an applied switch lands, with the account its `to` pins and never the one it landed
// on, so an agent that follows the current account still follows it; clearing the pending switch
// it settles.
fn land_binding_statement(
    changed: &AgentProviderBindingChangedPayload,
    occurred_at: &str,
) -> WriteStatement {
    let mut bindings = vec![
        text_binding("@agentId", changed.agent_id.text().as_str()),
        text_binding("@sessionId", changed.session_id.text().as_str()),
        text_binding("@switchId", changed.switch_id.as_str()),
        nullable_text_binding(
            "@name",
            changed.scratch_lead.as_ref().map(|lead| lead.name.as_str()),
        ),
        nullable_text_binding(
            "@resolvedConfiguration",
            changed
                .scratch_lead
                .as_ref()
                .map(|lead| serde_json::to_string(&lead.resolved_configuration))
                .transpose()
                .expect("a saved scratch configuration writes as JSON")
                .as_deref(),
        ),
        text_binding("@updatedAt", occurred_at),
    ];
    bindings.extend(binding_columns(&changed.to));
    WriteStatement {
        sql: Cow::Borrowed(LAND_BINDING_SQL),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: None,
    }
}

// Clears the pending switch `switch_id` of `agent_id` at `updated_at`, whatever it finds.
fn clear_statement(
    session: Option<SessionId>,
    agent_id: &AgentId,
    switch_id: &SwitchId,
    updated_at: &str,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(CLEAR_PENDING_SWITCH_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@agentId", agent_id.text().as_str()),
            nullable_text_binding("@sessionId", session.map(|id| id.to_string()).as_deref()),
            text_binding("@switchId", switch_id.as_str()),
            text_binding("@updatedAt", updated_at),
        ]),
        expected_row_count: None,
    }
}

// The binding's columns.
fn binding_columns(binding: &AgentProviderBinding) -> [(Cow<'static, str>, SqlValue); 7] {
    [
        text_binding("@providerName", binding.provider_name.as_str()),
        text_binding("@modelId", binding.model_id.as_str()),
        nullable_text_binding(
            "@providerAccountId",
            binding
                .provider_account_id
                .as_ref()
                .map(ProviderAccountId::as_str),
        ),
        nullable_text_binding(
            "@effort",
            binding.effort.as_ref().map(ProviderToken::as_str),
        ),
        nullable_text_binding(
            "@options",
            binding
                .options
                .as_ref()
                .map(|options| {
                    serde_json::to_string(options).expect("a list of options writes as JSON")
                })
                .as_deref(),
        ),
        nullable_text_binding(
            "@outputSpeed",
            binding.output_speed.as_ref().map(ProviderToken::as_str),
        ),
        (
            Cow::Borrowed("@largerWindow"),
            binding.larger_window.map_or(SqlValue::Null, |window| {
                SqlValue::Integer(i64::from(window))
            }),
        ),
    ]
}

// A row of `AGENT_COLUMNS`.
fn agent_row(row: &Row<'_>) -> rusqlite::Result<AgentRow> {
    Ok(AgentRow {
        agent_id: text_column(row, 0, |text| AgentId::new(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
        name: text_column(row, 2, ToolName::new)?,
        binding: stored_binding(row, 3)?,
        resolved_configuration: optional_text_column(row, 10, |text| {
            serde_json::from_str(&text).map_err(StoredJsonFault::from)
        })?,
        ancestry: text_column(row, 11, |text| {
            serde_json::from_str(&text).map_err(StoredJsonFault::from)
        })?,
        pending_switch: optional_text_column(row, 12, |text| {
            serde_json::from_str(&text).map_err(StoredJsonFault::from)
        })?,
        created_at: text_column(row, 13, WireInstant::try_from)?,
        updated_at: row.get(14)?,
    })
}

// The binding the seven columns from `first` on hold, in `binding_columns`' order, read as the
// wire reads one: an absent option, speed or window is left out.
fn stored_binding(row: &Row<'_>, first: usize) -> rusqlite::Result<AgentProviderBinding> {
    let text = |index: usize| -> rusqlite::Result<Value> {
        Ok(Value::from(row.get::<_, Option<String>>(first + index)?))
    };
    let mut binding = Map::new();
    binding.insert("providerName".to_owned(), text(0)?);
    binding.insert("modelId".to_owned(), text(1)?);
    binding.insert("providerAccountId".to_owned(), text(2)?);
    binding.insert("effort".to_owned(), text(3)?);
    if let Some(options) = optional_text_column(row, first + 4, |text| {
        serde_json::from_str::<Value>(&text).map_err(StoredJsonFault::from)
    })? {
        binding.insert("options".to_owned(), options);
    }
    if let Value::String(speed) = text(5)? {
        binding.insert("outputSpeed".to_owned(), Value::String(speed));
    }
    if let Some(window) = row.get::<_, Option<i64>>(first + 6)? {
        binding.insert("largerWindow".to_owned(), Value::from(window));
    }
    serde_json::from_value(Value::Object(binding)).map_err(|failure| {
        rusqlite::Error::FromSqlConversionFailure(
            first,
            Type::Text,
            Box::new(StoredJsonFault::from(failure)),
        )
    })
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use serde_json::json;
    use sidekicks_contracts::agent::definition::AgentId;
    use sidekicks_contracts::agent::provider_binding::{
        AgentBindingSwitchBoundary, AgentBindingSwitchPending, AgentBindingSwitchTarget,
        PendingSwitchStatus, SwitchId,
    };
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, test_envelope, test_session_id,
    };
    use sidekicks_store::events::projection::SessionProjection as _;
    use sidekicks_store::events::test_log::stored_envelope;

    use super::test_fixture::{
        binding, project, resolved_run_queued, run_statements, session_created,
    };
    use super::{
        AgentRow, AgentsProjection, InterruptDispatch, StoredPendingSwitch, read_agent_row,
        read_session_agents, write_pending_switch,
    };
    use crate::agents::schema::schema_parts;

    // A database on the agents' schema, and one session in it.
    struct Agents {
        _database: TestDatabase,
        connection: Connection,
        session_id: SessionId,
    }

    impl Agents {
        fn new() -> Self {
            let database = TestDatabase::new(schema_parts());
            let connection = database.opener()().expect("the test creates its database");
            Self {
                _database: database,
                connection,
                session_id: test_session_id(),
            }
        }

        fn row(&self, agent_id: &str) -> AgentRow {
            read_agent_row(&self.connection, &agent_id_of(agent_id))
                .expect("the row reads")
                .expect("the agent has a row")
        }
    }

    fn agent_id_of(text: &str) -> AgentId {
        AgentId::new(text).expect("a minted UUID is an agent id")
    }

    fn pending_switch(switch_id: &str, dispatch: Option<InterruptDispatch>) -> StoredPendingSwitch {
        StoredPendingSwitch {
            effort_toggle: None,
            switch: AgentBindingSwitchPending {
                status: PendingSwitchStatus::Value,
                switch_id: SwitchId::new(switch_id.to_owned())
                    .expect("the test's switch id is text"),
                applies_at: AgentBindingSwitchBoundary::TurnBoundary,
                interrupt_requested: dispatch.is_some(),
                pending_axes: serde_json::from_value::<AgentBindingSwitchTarget>(json!({
                    "effort": "high",
                    "outputSpeed": "fast",
                }))
                .expect("the test writes a switch's target"),
                replaced_switch_id: None,
            },
            actor: serde_json::from_value(json!("device-1")).expect("the test names a device"),
            interrupt_dispatch: dispatch,
        }
    }

    // A rebuild keeps a pending switch on a row whose birth it replays, and drops a kept row whose
    // birth it never read, as one in a range of the log it skipped. Killed by no closing delete
    // (the unborn row kept), and by a closing delete of every kept row (the lead's switch lost).
    #[test]
    fn a_rebuild_keeps_a_born_agents_switch_and_drops_an_unborn_one() {
        let agents = Agents::new();
        let provider = STAND_IN_PROVIDERS[0].id;
        let (lead, helper) = (mint_uuid_v7().to_string(), mint_uuid_v7().to_string());
        let created = session_created(agents.session_id, &lead, &binding(provider, "model-a"));
        project(&agents.connection, agents.session_id, &created);
        project(
            &agents.connection,
            agents.session_id,
            &resolved_run_queued(
                agents.session_id,
                &mint_uuid_v7().to_string(),
                &helper,
                &binding(provider, "model-b"),
            ),
        );
        let record = pending_switch("switch-1", None);
        run_statements(
            &agents.connection,
            &[
                write_pending_switch(&agent_id_of(&lead), &record),
                write_pending_switch(&agent_id_of(&helper), &pending_switch("switch-2", None)),
            ],
        );

        run_statements(
            &agents.connection,
            &AgentsProjection.clear_statements(&agents.session_id),
        );
        let mut fold = AgentsProjection.fold(&agents.session_id);
        let mut statements = Vec::new();
        fold.apply(
            &stored_envelope(&test_envelope(agents.session_id, &created), 0),
            &created,
            &mut statements,
        )
        .expect("the lead's birth folds");
        statements.extend(fold.closing_statements());
        run_statements(&agents.connection, &statements);

        let rows =
            read_session_agents(&agents.connection, &agents.session_id).expect("the rows read");
        let kept: Vec<String> = rows
            .iter()
            .map(|row| row.agent_id.text().as_str().to_owned())
            .collect();
        assert_eq!(kept, std::slice::from_ref(&lead));
        assert_eq!(agents.row(&lead).pending_switch, Some(record));
    }
}
