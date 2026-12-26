//! Reads which agent a run is for, from the session's log: the agent its `agent.run.queued` names,
//! the one minted from a saved definition with it, else the session's lead, for a lead run queued
//! before a run named its agent; the binding that agent runs on now, from its `agents` row; the
//! account that event admitted the run against; the session's lead, which `session.created` names,
//! with the binding it runs on now; and whether the log names an agent at all.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::FirstSendDestination;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::{IdError, UuidText};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

use crate::agent_tree::store::read_child_handle;
use crate::agents::projection::{AgentRow, read_agent_row};
use crate::run::stored_leg::read_agent_runtime_binding;

/// The agent of the run whose `agent.run.queued` row is aliased `queued`, as SQL: the agent the row
/// names, the one minted from a saved definition with it, else the session's lead.
pub(crate) fn queued_run_agent_sql(queued: &str) -> String {
    let session_created = SessionEventType::SessionCreated.as_str();
    format!(
        "COALESCE(
      json_extract({queued}.payload, '$.agentId'),
      json_extract({queued}.payload, '$.resolvedAgent.agentId'),
      (SELECT json_extract(created.payload, '$.mainAgent.agentId')
         FROM session_events AS created
        WHERE created.session_id = {queued}.session_id
          AND created.type = '{session_created}'
          AND created.sequence < {queued}.sequence
          AND {outside_created}))",
        outside_created = outside_skipped_ranges_sql("created"),
    )
}

static SELECT_RUN_AGENT_SQL: LazyLock<String> = LazyLock::new(|| {
    let run_queued = SessionEventType::AgentRunQueued.as_str();
    format!(
        "SELECT {agent} AS agent_id, json_extract(queued.payload, '$.providerChild.childHandle')
   FROM session_events AS queued
  WHERE queued.session_id = @session_id
    AND queued.type = '{run_queued}'
    AND queued.run_id = @run_id",
        agent = queued_run_agent_sql("queued"),
    )
});

static SELECT_RUN_ACCOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    let run_queued = SessionEventType::AgentRunQueued.as_str();
    format!(
        "SELECT json_extract(payload, '$.admittedProviderAccountId')
   FROM session_events
  WHERE session_id = @session_id AND type = '{run_queued}' AND run_id = @run_id"
    )
});

// Only a running lead with a queue opening reaches saved-goal installation. A daemon command
// such as a local goal read may run before that first send. A fork already has a conversation,
// and a goal the person changed or cleared takes precedence over the original definition.
static NEEDS_INITIAL_GOAL_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT NOT EXISTS (
             SELECT 1 FROM session_events AS started
               JOIN runs ON runs.run_id = started.run_id
              WHERE started.session_id = @session_id AND started.type = '{running}'
                AND runs.parent_run_id IS NULL
                AND EXISTS (
                    SELECT 1 FROM queue_items AS opening
                     WHERE opening.session_id = started.session_id
                       AND opening.target_run_id = started.run_id
                       AND opening.child_handle IS NULL
                )
         ) AND NOT EXISTS (
             SELECT 1 FROM session_events
              WHERE session_id = @session_id AND type IN ('{updated}', '{cleared}')
                AND json_extract(payload, '$.agentId') = @agent_id
         ) AND NOT EXISTS (
             SELECT 1 FROM session_events
              WHERE session_id = @session_id AND type = '{created}'
                AND json_extract(payload, '$.parent') IS NOT NULL
         )",
        running = SessionEventType::AgentRunRunning.as_str(),
        updated = SessionEventType::SessionGoalUpdated.as_str(),
        cleared = SessionEventType::SessionGoalCleared.as_str(),
        created = SessionEventType::SessionCreated.as_str(),
    )
});

static SELECT_LEAD_AGENT_SQL: LazyLock<String> = LazyLock::new(|| {
    let session_created = SessionEventType::SessionCreated.as_str();
    format!(
        "
  SELECT json_extract(payload, '$.mainAgent.agentId') AS agent_id
   FROM session_events
  WHERE session_id = ?1 AND type = '{session_created}'"
    )
});

// The bindings the agent of the CTE `born` (its `sequence`, `agent_id` and `binding`) took, as the
// CTE `bindings` of its `sequence` and `binding`: its birth's, then each of its landed switches in
// the session's readable log, each switch's `to` with the account it pins, never the one it landed
// on, so an agent that follows the current account still follows it.
fn agent_bindings_cte(born: &str) -> String {
    let binding_changed = SessionEventType::AgentProviderBindingChanged.as_str();
    let readable_changed = readable_event_sql("changed");
    format!(
        "bindings AS (
    SELECT sequence, binding FROM {born}
    UNION ALL
    SELECT changed.sequence, json_extract(changed.payload, '$.to')
      FROM session_events AS changed JOIN {born}
     WHERE changed.session_id = @session_id AND changed.type = '{binding_changed}'
       AND json_extract(changed.payload, '$.agentId') = {born}.agent_id
       AND json_extract(changed.payload, '$.inheritedFromParent') IS NULL
       AND {readable_changed})"
    )
}

// The lead as the session's readable log leaves it: its agent, which `session.created` names; and
// its binding, from the newest of that event and the lead's landed switches, each switch's `to`
// with the account it pins, never the one it landed on, so a lead that follows the current account
// still follows it.
static SELECT_SESSION_LEAD_SQL: LazyLock<String> = LazyLock::new(|| {
    let session_created = SessionEventType::SessionCreated.as_str();
    let readable_born = readable_event_sql("born");
    let bindings = agent_bindings_cte("lead");
    format!(
        "WITH lead AS (
    SELECT born.sequence AS sequence,
           json_extract(born.payload, '$.mainAgent.agentId') AS agent_id,
           json_extract(born.payload, '$.mainAgent.binding') AS binding
      FROM session_events AS born
     WHERE born.session_id = @session_id AND born.type = '{session_created}'
       AND {readable_born}),
  {bindings}
SELECT lead.agent_id, bindings.binding, bindings.sequence AS sequence
  FROM lead CROSS JOIN bindings WHERE lead.agent_id IS NOT NULL
 ORDER BY bindings.sequence DESC LIMIT 1"
    )
});

static SELECT_ACTIVE_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id FROM sessions WHERE state = '{}' ORDER BY id",
        <&'static str>::from(SessionState::Active)
    )
});

// Whether the session's readable log names the agent: as its lead, or on a run queued for it.
static SELECT_AGENT_NAMED_SQL: LazyLock<String> = LazyLock::new(|| {
    let session_created = SessionEventType::SessionCreated.as_str();
    let run_queued = SessionEventType::AgentRunQueued.as_str();
    let readable_created = readable_event_sql("created");
    let readable_queued = readable_event_sql("queued");
    format!(
        "SELECT EXISTS (
    SELECT 1 FROM session_events AS created
     WHERE created.session_id = @session_id AND created.type = '{session_created}'
       AND json_extract(created.payload, '$.mainAgent.agentId') = @agent_id
       AND {readable_created}
    UNION ALL
    SELECT 1 FROM session_events AS queued
     WHERE queued.session_id = @session_id AND queued.type = '{run_queued}'
       AND COALESCE(json_extract(queued.payload, '$.agentId'),
                    json_extract(queued.payload, '$.resolvedAgent.agentId')) = @agent_id
       AND {readable_queued})"
    )
});

/// A session's lead as its log leaves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionLead {
    /// The lead's agent.
    pub agent_id: AgentId,
    /// The binding it runs on now; `provider_account_id` is the account it is pinned to, `None`
    /// for the provider's current account, which a run's admission resolves.
    pub binding: AgentProviderBinding,
}

/// The session's lead, read from the log's events before `read_bound` outside its skipped ranges;
/// `None` for a session whose readable log holds no `session.created`. Fails when SQLite refuses
/// the read or a stored id or binding does not read as its type.
pub fn read_session_lead(
    reader: &Connection,
    session_id: &SessionId,
    read_bound: i64,
) -> rusqlite::Result<Option<SessionLead>> {
    Ok(read_lead_revision(reader, session_id, read_bound)?.map(|(lead, _)| lead))
}

/// Includes the binding event's sequence so a return to an earlier payer or model
/// does not restore an old authorization. Fails as the lead read does.
pub(crate) fn read_lead_revision(
    reader: &Connection,
    session_id: &SessionId,
    read_bound: i64,
) -> rusqlite::Result<Option<(SessionLead, i64)>> {
    reader
        .prepare_cached(&SELECT_SESSION_LEAD_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@read_bound": read_bound,
            },
            |row| {
                Ok((
                    SessionLead {
                        agent_id: text_column(row, 0, |text| AgentId::new(&text))?,
                        binding: text_column(row, 1, |text| {
                            serde_json::from_str(&text).map_err(StoredJsonFault::from)
                        })?,
                    },
                    row.get(2)?,
                ))
            },
        )
        .optional()
}

/// Whether this lead's provider has yet to select its initial model. A helper or
/// a session without a draft request always uses its concrete binding.
/// Fails if the create record cannot be read.
pub fn uses_provider_model(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
) -> rusqlite::Result<bool> {
    Ok(lead_model_origin(reader, session_id, agent_id)? == Some(LeadModelOrigin::Preview))
}

/// How the session acquired its current lead model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeadModelOrigin {
    /// The model shown before the provider opens the conversation.
    Preview,
    /// The provider chose the model at first opening.
    Provider,
    /// A concrete selection, including a remembered or inherited model.
    Selected,
}

/// Read the origin alongside the session's initial lead identity. Returns none
/// for other agents. Fails if the create record cannot be read.
pub fn lead_model_origin(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
) -> rusqlite::Result<Option<LeadModelOrigin>> {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT (SELECT provider_model_pending FROM session_create_requests
                      WHERE session_id = ?1)
              WHERE ?2 = ({})",
            *SELECT_LEAD_AGENT_SQL
        )
    });
    reader
        .prepare_cached(&SQL)?
        .query_row(
            [session_id.text().as_str(), agent_id.text().as_str()],
            |row| {
                Ok(match row.get::<_, Option<bool>>(0)? {
                    Some(true) => LeadModelOrigin::Preview,
                    Some(false) => LeadModelOrigin::Provider,
                    None => LeadModelOrigin::Selected,
                })
            },
        )
        .optional()
}

/// Accept the provider's answer only once, in the first conversation's guarded write.
pub fn resolve_provider_model(session_id: &SessionId, agent_id: &AgentId) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "UPDATE session_create_requests SET provider_model_pending = 0
              WHERE session_id = ?1 AND provider_model_pending = 1 AND ?2 = ({})",
            *SELECT_LEAD_AGENT_SQL
        )
    });
    WriteStatement {
        sql: std::borrow::Cow::Borrowed(&SQL),
        bindings: StatementBindings::Positional(vec![
            session_id.to_string().into(),
            agent_id.to_string().into(),
        ]),
        expected_row_count: Some(1),
    }
}

/// A successful model choice supersedes either a preview or a provider-selected model.
/// The caller commits this with the binding change, never on a failed switch.
pub fn replace_provider_model(session_id: &SessionId, agent_id: &AgentId) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "UPDATE session_create_requests SET provider_model_pending = NULL
              WHERE session_id = ?1 AND provider_model_pending IS NOT NULL AND ?2 = ({})",
            *SELECT_LEAD_AGENT_SQL
        )
    });
    WriteStatement {
        sql: std::borrow::Cow::Borrowed(&SQL),
        bindings: StatementBindings::Positional(vec![
            session_id.to_string().into(),
            agent_id.to_string().into(),
        ]),
        expected_row_count: None,
    }
}

/// Requires the same binding event on the writer, including earlier appends still in flight.
pub fn lead_binding_guard(
    session_id: &SessionId,
    sequence: i64,
    read_bound: i64,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM ({}) WHERE sequence = @sequence",
            *SELECT_SESSION_LEAD_SQL
        )
    });
    WriteStatement {
        sql: std::borrow::Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@session_id", session_id.text().as_str()),
            ("@sequence".into(), sequence.into()),
            ("@read_bound".into(), read_bound.into()),
        ]),
        expected_row_count: Some(1),
    }
}

/// What relies on a draft's destination. Only edits need the session to be unused,
/// since enqueue can already have inserted its own run in the same transaction.
#[derive(Clone, Copy)]
pub enum FirstSendAction<'a> {
    /// Change the lead's binding.
    Switch(&'a AgentId),
    /// Change the session's access or mode.
    Controls,
    /// Accept the message.
    Enqueue,
}

/// A draft may spend time verifying its session and copying files. Require its lead, pending
/// move, access choice (including temporarily constrained Reviewed) and mode for each edit
/// and at enqueue. A conversion reserves this chat before changing its working folder.
pub fn first_send_guard(
    session_id: &SessionId,
    expected: &FirstSendDestination,
    action: FirstSendAction<'_>,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM ({}) AS lead
               JOIN agents AS agent ON agent.id = lead.agent_id AND agent.session_id = @session_id
               JOIN sessions AS session ON session.id = agent.session_id
               JOIN session_create_requests AS draft ON draft.session_id = session.id
               JOIN session_console_state AS controls ON controls.session_id = session.id
              WHERE lead.sequence = @sequence AND session.state = @active
                AND (@agent IS NULL OR lead.agent_id = @agent)
                AND (@enqueue OR NOT EXISTS (SELECT 1 FROM runs WHERE session_id = @session_id))
                AND NOT EXISTS (SELECT 1 FROM session_convert_requests WHERE session_id = @session_id)
                AND json_extract(agent.pending_switch, '$.switchId') IS @switch
                AND COALESCE(session.requested_permission_level, session.permission_level)
                    = COALESCE(@level, draft.permission_level)
                AND controls.session_mode = COALESCE(@mode, draft.session_mode)",
            *SELECT_SESSION_LEAD_SQL
        )
    });
    let bound = session_read_bound(|_| None, session_id, None);
    let agent = match action {
        FirstSendAction::Switch(id) => Some(id.text()),
        FirstSendAction::Controls | FirstSendAction::Enqueue => None,
    };
    WriteStatement {
        sql: std::borrow::Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@session_id", session_id.text().as_str()),
            ("@sequence".into(), i64::from(expected.lead_sequence).into()),
            ("@read_bound".into(), bound.into()),
            text_binding("@active", <&'static str>::from(SessionState::Active)),
            nullable_text_binding("@agent", agent.as_ref().map(UuidText::as_str)),
            (
                "@enqueue".into(),
                matches!(action, FirstSendAction::Enqueue).into(),
            ),
            nullable_text_binding(
                "@switch",
                expected.pending_switch_id.as_ref().map(|id| id.as_str()),
            ),
            nullable_text_binding(
                "@level",
                expected.permission_level.map(<&'static str>::from),
            ),
            nullable_text_binding("@mode", expected.session_mode.map(<&'static str>::from)),
        ]),
        expected_row_count: Some(1),
    }
}

/// An active session whose lead follows a provider's current account: its lead as its log leaves
/// it, and the binding of the lead's own newest conversation on its provider, `None` for a session
/// whose lead has not run there.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderSessionLead {
    /// The session.
    pub session_id: SessionId,
    /// Its lead.
    pub lead: SessionLead,
    /// The binding of its newest conversation, whose spawn account is the one it runs on.
    pub conversation: Option<RuntimeBinding>,
}

/// A session whose lead or newest conversation could not be read, which a read of every session
/// skips and names.
#[derive(Debug, thiserror::Error)]
#[error("the lead of session \"{session_id}\" could not be read")]
pub struct UnreadableSessionLead {
    /// The session.
    pub session_id: SessionId,
    /// Why its read failed.
    #[source]
    pub source: rusqlite::Error,
}

/// Every active session whose lead runs on `provider` and follows its current account, pinned to
/// none, in id order, each lead read from its log outside the skipped ranges
/// `read_damaged_from_sequence` answers; a session whose stored id or binding does not read
/// stands as an [`UnreadableSessionLead`] in its place, so the rest still read. Fails as
/// SQLite fails to list the sessions.
pub fn read_provider_session_leads(
    reader: &Connection,
    provider: &ProviderId,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
) -> rusqlite::Result<Vec<Result<ProviderSessionLead, UnreadableSessionLead>>> {
    let session_ids = reader
        .prepare_cached(&SELECT_ACTIVE_SESSIONS_SQL)?
        .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut leads = Vec::new();
    for session_id in session_ids {
        match read_following_lead(reader, session_id, provider, read_damaged_from_sequence) {
            Ok(Some(lead)) => leads.push(Ok(lead)),
            Ok(None) => {}
            Err(source) => leads.push(Err(UnreadableSessionLead { session_id, source })),
        }
    }
    Ok(leads)
}

// `session_id`'s lead with its own newest conversation on `provider` where it runs there and
// follows its current account; `None` where it does not, or its log names no lead.
fn read_following_lead(
    reader: &Connection,
    session_id: SessionId,
    provider: &ProviderId,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
) -> rusqlite::Result<Option<ProviderSessionLead>> {
    let read_bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    let Some(lead) = read_session_lead(reader, &session_id, read_bound)? else {
        return Ok(None);
    };
    if lead.binding.provider_name != *provider || lead.binding.provider_account_id.is_some() {
        return Ok(None);
    }
    let conversation = read_agent_runtime_binding(
        reader,
        &session_id,
        &lead.agent_id,
        read_bound,
        provider,
        true,
    )?;
    Ok(Some(ProviderSessionLead {
        session_id,
        lead,
        conversation,
    }))
}

/// Whether the session's log names `agent_id`, as its lead or on a run queued for it, in its
/// events before `read_bound` outside its skipped ranges. Fails when SQLite refuses the read.
pub(crate) fn is_agent_named(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
    read_bound: i64,
) -> rusqlite::Result<bool> {
    reader.prepare_cached(&SELECT_AGENT_NAMED_SQL)?.query_row(
        named_params! {
            "@session_id": session_id.text().as_str(),
            "@agent_id": agent_id.text().as_str(),
            "@read_bound": read_bound,
        },
        |row| row.get(0),
    )
}

/// Statements for the run's agent, its row and admitted account, the session's
/// lead, model origin, draft destination and whether its first turn should set the saved goal.
pub const RUN_AGENT_STATEMENT_CAPACITY: usize = 7;

/// Why the agent of a run, or a session's lead, could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RunAgentReadError {
    /// The log holds no `session.created` naming the session's lead.
    #[error("session \"{session_id}\" has no lead its log names")]
    NoLeadAgent {
        /// The session read.
        session_id: SessionId,
    },
    /// The log names no agent for the run: every run is queued with its agent, or is the lead's
    /// run of a session born with its lead, so this is a broken log.
    #[error(
        "run \"{}\" of session \"{}\" has no agent its log names",
        .run_id,
        .session_id
    )]
    NoRunAgent {
        /// The session read.
        session_id: SessionId,
        /// The run read.
        run_id: RunId,
    },
    /// The log names no account for the run, or one by text that is no account id: every run is
    /// admitted against one, so this is a broken log.
    #[error(
        "run \"{}\" of session \"{}\" has no account its log names",
        .run_id,
        .session_id
    )]
    NoRunAccount {
        /// The session read.
        session_id: SessionId,
        /// The run read.
        run_id: RunId,
    },
    /// The agent the log names for a run has no `agents` row: each agent's row is written in the
    /// append of the event that brings it in, so this is a broken store.
    #[error(
        "agent \"{}\" of session \"{}\" has no row",
        .agent_id,
        .session_id
    )]
    NoAgentBinding {
        /// The session read.
        session_id: SessionId,
        /// The agent read.
        agent_id: AgentId,
    },
    /// The log names an agent by text that is no agent id.
    #[error("the session's log names an agent by text that is no agent id")]
    MalformedAgentId(#[source] IdError),
    /// The read itself failed.
    #[error("reading the session's log for an agent failed")]
    Read(#[from] rusqlite::Error),
}

/// The session's lead agent, read through `pool`. Fails as `RunAgentReader::read_lead_agent`
/// does, and as the pool does.
pub async fn read_lead_agent_through<Failure>(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<AgentId, Failure>
where
    Failure: From<DatabaseReadError> + From<RunAgentReadError> + Send + 'static,
{
    pool.read(ReadLength::Short, move |reader| -> Result<_, Failure> {
        Ok(RunAgentReader::new(reader).read_lead_agent(&session_id)?)
    })
    .await
}

/// Reads the agent of a run, the binding it runs on, and a session's lead, on the reader the
/// caller passes.
pub struct RunAgentReader<'connection> {
    /// The daemon's read-only connection.
    reader: &'connection Connection,
}

impl<'connection> RunAgentReader<'connection> {
    /// A reader over `reader`, the daemon's read-only connection.
    pub fn new(reader: &'connection Connection) -> Self {
        Self { reader }
    }

    /// The session's lead agent. Fails with [`RunAgentReadError::NoLeadAgent`] when the log holds
    /// no `session.created` naming one.
    pub(crate) fn read_lead_agent(
        &self,
        session_id: &SessionId,
    ) -> Result<AgentId, RunAgentReadError> {
        let agent_id: Option<String> = self
            .reader
            .prepare_cached(&SELECT_LEAD_AGENT_SQL)?
            .query_row([session_id.text().as_str()], |row| row.get(0))
            .optional()?
            .flatten();
        let agent_id = agent_id.ok_or_else(|| RunAgentReadError::NoLeadAgent {
            session_id: *session_id,
        })?;
        AgentId::new(&agent_id).map_err(RunAgentReadError::MalformedAgentId)
    }

    /// The agent the run is for. Fails with [`RunAgentReadError::NoRunAgent`] when the log names
    /// none.
    pub fn read_agent(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<AgentId, RunAgentReadError> {
        self.read_conversation(session_id, run_id)
            .map(|(agent, _)| agent)
    }

    fn read_conversation(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<(AgentId, Option<ChildHandle>), RunAgentReadError> {
        let row: Option<(Option<String>, Option<ChildHandle>)> = self
            .reader
            .prepare_cached(&SELECT_RUN_AGENT_SQL)?
            .query_row(
                named_params! {
                    "@session_id": session_id.text().as_str(),
                    "@run_id": run_id.text().as_str(),
                },
                |row| {
                    Ok((
                        row.get(0)?,
                        optional_text_column(row, 1, read_child_handle)?,
                    ))
                },
            )
            .optional()?;
        let Some((Some(agent_id), helper)) = row else {
            return Err(RunAgentReadError::NoRunAgent {
                session_id: *session_id,
                run_id: *run_id,
            });
        };
        let agent = AgentId::new(&agent_id).map_err(RunAgentReadError::MalformedAgentId)?;
        Ok((agent, helper))
    }

    /// Whether two runs belong to one conversation. Native helpers inherit their parent's
    /// agent id, so only matching child handles identify the same helper across turns.
    pub fn same_conversation(
        &self,
        session: &SessionId,
        first: &RunId,
        second: &RunId,
    ) -> Result<bool, RunAgentReadError> {
        Ok(first == second
            || self.read_conversation(session, first)?
                == self.read_conversation(session, second)?)
    }

    /// The agent the run is for and the binding its `agents` row holds now. Fails as
    /// [`Self::read_agent`] does, and with [`RunAgentReadError::NoAgentBinding`] when the agent has
    /// no row.
    pub fn read_agent_binding(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<AgentRow, RunAgentReadError> {
        self.read_conversation_binding(session_id, run_id)
            .map(|(agent, _)| agent)
    }

    /// A run's binding and, for a native helper sharing it, the helper's own handle.
    /// Fails as [`Self::read_agent_binding`] does.
    pub fn read_conversation_binding(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<(AgentRow, Option<ChildHandle>), RunAgentReadError> {
        let (agent_id, helper) = self.read_conversation(session_id, run_id)?;
        let agent = read_agent_row(self.reader, &agent_id)?
            .filter(|row| row.session_id == *session_id)
            .ok_or(RunAgentReadError::NoAgentBinding {
                session_id: *session_id,
                agent_id,
            })?;
        Ok((agent, helper))
    }

    /// A saved lead's goal for the first actual turn. A start refused before running still
    /// leaves it for the next attempt. Fails if the session's history cannot be read.
    pub fn read_initial_goal(&self, lead: &AgentRow) -> rusqlite::Result<Option<String>> {
        let Some(goal) = lead
            .resolved_configuration
            .as_ref()
            .and_then(|saved| saved.goal.as_ref())
        else {
            return Ok(None);
        };
        let needed: bool = self
            .reader
            .prepare_cached(&NEEDS_INITIAL_GOAL_SQL)?
            .query_row(
                named_params! {
                    "@session_id": lead.session_id.text().as_str(),
                    "@agent_id": lead.agent_id.text().as_str(),
                },
                |row| row.get(0),
            )?;
        Ok(needed.then(|| goal.clone()))
    }

    /// The account the run was admitted against, as its `agent.run.queued` names it. Fails with
    /// [`RunAgentReadError::NoRunAccount`] when the log names none.
    pub fn read_admitted_account(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<ProviderAccountId, RunAgentReadError> {
        let account_id: Option<String> = self
            .reader
            .prepare_cached(&SELECT_RUN_ACCOUNT_SQL)?
            .query_row(
                named_params! {
                    "@session_id": session_id.text().as_str(),
                    "@run_id": run_id.text().as_str(),
                },
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        account_id
            .and_then(ProviderAccountId::new)
            .ok_or(RunAgentReadError::NoRunAccount {
                session_id: *session_id,
                run_id: *run_id,
            })
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use sidekicks_contracts::event::registry::SessionEventType;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
    use sidekicks_store::events::session::read::session_read_bound;

    use super::{SessionLead, read_session_lead};
    use crate::agents::projection::test_fixture::{binding, write_log_row};
    use crate::agents::schema::schema_parts;

    // One session's log, written row by row in sequence order.
    struct Log {
        _database: TestDatabase,
        connection: Connection,
        session_id: SessionId,
        sequence: i64,
    }

    impl Log {
        fn new() -> Self {
            let database = TestDatabase::new(schema_parts());
            let connection = database.opener()().expect("the test creates its database");
            Self {
                _database: database,
                connection,
                session_id: test_session_id(),
                sequence: 0,
            }
        }

        fn write(&mut self, event_type: SessionEventType, payload: &Value) {
            self.write_of_run(event_type, payload, None);
        }

        fn write_of_run(
            &mut self,
            event_type: SessionEventType,
            payload: &Value,
            run_id: Option<&RunId>,
        ) {
            write_log_row(
                &self.connection,
                self.session_id,
                self.sequence,
                (event_type, payload),
                run_id.copied(),
                "2026-10-28T09:00:00.000Z",
            );
            self.sequence += 1;
        }

        fn switch(&mut self, agent_id: &str, to: &Value, landed: &str) {
            self.write(
                SessionEventType::AgentProviderBindingChanged,
                &json!({
                    "agentId": agent_id,
                    "to": to,
                    "source": "selection",
                    "landedProviderAccountId": landed,
                }),
            );
        }

        fn lead(&self) -> SessionLead {
            let read_bound = session_read_bound(|_| None, &self.session_id, None);
            read_session_lead(&self.connection, &self.session_id, read_bound)
                .expect("the lead reads")
                .expect("the session has a lead")
        }
    }

    fn pinned_binding(provider: &str, model: &str, account: &str) -> Value {
        let mut binding = binding(provider, model);
        binding["providerAccountId"] = json!(account);
        binding
    }

    // Read after each row: (provider, account, model).
    fn standing(lead: &SessionLead) -> (String, Option<String>, String) {
        (
            lead.binding.provider_name.as_str().to_owned(),
            lead.binding
                .provider_account_id
                .as_ref()
                .map(|account| account.as_str().to_owned()),
            lead.binding.model_id.as_str().to_owned(),
        )
    }

    // Killed by the agent check dropped from the switch, and by the account a switch landed on
    // read as the account it pins.
    #[test]
    fn the_lead_moves_with_its_own_switches_only() {
        let (first, second) = (STAND_IN_PROVIDERS[0].id, STAND_IN_PROVIDERS[1].id);
        let lead = mint_uuid_v7().to_string();
        let other = mint_uuid_v7().to_string();
        let mut log = Log::new();
        log.write(
            SessionEventType::SessionCreated,
            &json!({ "mainAgent": { "agentId": lead, "binding": binding(first, "model-a") } }),
        );
        assert_eq!(log.lead().agent_id.text().as_str(), lead);
        let born = (first.to_owned(), None, "model-a".to_owned());
        assert_eq!(standing(&log.lead()), born);

        log.switch(&other, &binding(second, "model-x"), "account-x");
        assert_eq!(standing(&log.lead()), born, "another agent's move");

        log.switch(&lead, &binding(second, "model-b"), "account-1");
        let switched = (second.to_owned(), None, "model-b".to_owned());
        assert_eq!(standing(&log.lead()), switched, "a follower stays one");

        log.switch(
            &lead,
            &pinned_binding(first, "model-f", "account-p"),
            "account-2",
        );
        assert_eq!(
            standing(&log.lead()),
            (
                first.to_owned(),
                Some("account-p".to_owned()),
                "model-f".to_owned()
            ),
            "the newer switch's model and pin win"
        );
    }
}
