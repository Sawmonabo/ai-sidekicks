//! A helper of a session's agent tree found by what a tool call names, its id, its name or its
//! path in its provider's tree, with its newest own run's state and stop trigger, for the drivers'
//! hooks through [`StoredAgentTreeLookup`].

use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _, Row, ToSql, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::agent_tree_lookup::{
    AgentTreeHelper, AgentTreeLookup, HelperRecipient, RestingHelper,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};

use crate::agent_tree::can_steer_native;
use crate::agent_tree::read::{held_stop_exists_sql, own_run_state_with_held_stop};
use crate::agent_tree::store::{read_child_handle, read_node};
use crate::run::agent::{RunAgentReadError, RunAgentReader};
use crate::run::read::{RunStateReader, read_helper_lead, read_run_provider};
use crate::run::stored_leg::read_agent_runtime_binding;

/// One statement per way a helper is named and one to compare conversation origins.
pub const AGENT_TREE_LOOKUP_STATEMENT_CAPACITY: usize = 4;

// The provider's own key, which holds one node at most.
static SELECT_HELPER_BY_SUBAGENT_ID_SQL: LazyLock<String> = LazyLock::new(|| {
    select_helpers_sql(
        "WHERE n.session_id = @sessionId AND n.provider_name = @providerName
    AND n.subagent_id = @subagentId",
    )
});

// Several nodes may share a name; the newest-bound one wins.
static SELECT_HELPER_BY_NAME_SQL: LazyLock<String> = LazyLock::new(|| {
    select_helpers_sql(
        "WHERE n.session_id = @sessionId AND n.name = @name
  ORDER BY n.updated_at DESC, n.child_handle DESC LIMIT 1",
    )
});

// Several nodes may share a path; the newest-bound one wins.
static SELECT_HELPER_BY_PROVIDER_PATH_SQL: LazyLock<String> = LazyLock::new(|| {
    select_helpers_sql(
        "WHERE n.session_id = @sessionId AND n.provider_path = @providerPath
  ORDER BY n.updated_at DESC, n.child_handle DESC LIMIT 1",
    )
});

/// The session's agent tree as the drivers' hooks look a helper up in it, each lookup one short
/// read through the daemon's read pool.
pub struct StoredAgentTreeLookup {
    pool: Arc<DatabaseReadPool>,
}

impl StoredAgentTreeLookup {
    /// The lookups read through `pool`.
    pub fn new(pool: Arc<DatabaseReadPool>) -> Self {
        Self { pool }
    }
}

impl AgentTreeLookup for StoredAgentTreeLookup {
    fn resting_helper(
        &self,
        recipient: HelperRecipient,
    ) -> BoxFuture<'_, Result<Option<RestingHelper>, Box<dyn Error + Send + Sync>>> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                Ok(read_resting_helper(&snapshot, &recipient)?)
            })
            .boxed()
    }

    fn helper_by_subagent_id(
        &self,
        session_id: SessionId,
        provider_name: ProviderId,
        subagent_id: String,
    ) -> BoxFuture<'_, Result<Option<AgentTreeHelper>, Box<dyn Error + Send + Sync>>> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok(read_helper_by_subagent_id(
                    reader,
                    session_id,
                    &provider_name,
                    &subagent_id,
                )?)
            })
            .boxed()
    }

    fn helper_by_name(
        &self,
        session_id: SessionId,
        name: String,
    ) -> BoxFuture<'_, Result<Option<AgentTreeHelper>, Box<dyn Error + Send + Sync>>> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok(read_helper_by_name(reader, session_id, &name)?)
            })
            .boxed()
    }

    fn helper_by_provider_path(
        &self,
        session_id: SessionId,
        provider_path: String,
    ) -> BoxFuture<'_, Result<Option<AgentTreeHelper>, Box<dyn Error + Send + Sync>>> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok(read_helper_by_provider_path(
                    reader,
                    session_id,
                    &provider_path,
                )?)
            })
            .boxed()
    }
}

/// The agent whose next turn can still reach this helper, or none after a
/// handover. Fails if the run's owner or its selected conversation cannot be read.
pub fn helper_owner(
    reader: &Connection,
    session: SessionId,
    run: RunId,
    provider: &ProviderId,
    bound: i64,
) -> Result<Option<AgentId>, RunAgentReadError> {
    let agent = RunAgentReader::new(reader).read_agent_binding(&session, &run)?;
    if agent.binding.provider_name != *provider {
        return Ok(None);
    }
    let Some(selected) =
        read_agent_runtime_binding(reader, &session, &agent.agent_id, bound, provider, true)?
    else {
        return Ok(None);
    };
    Ok(helper_on_binding(reader, run, provider, &selected.id)?.then_some(agent.agent_id))
}

// A lead carries its origin across relaunches and account rotation. Each independent
// agent turn opens a separate binding even when it resumes the exact same native handle.
// Callers have already checked the owning agent, including for nested helpers.
fn helper_on_binding(
    reader: &Connection,
    run: RunId,
    provider: &ProviderId,
    binding: &RuntimeBindingId,
) -> rusqlite::Result<bool> {
    let Some(parent) = read_helper_lead(reader, &run)? else {
        return Ok(false);
    };
    let Some(owner) = read_run_provider(reader, &parent)? else {
        return Ok(false);
    };
    if owner.provider != *provider {
        return Ok(false);
    }
    reader
        .prepare_cached(
            "SELECT 1 FROM runtime_bindings original JOIN runtime_bindings selected
            ON selected.provider_name = original.provider_name
          WHERE original.id = ?1 AND selected.id = ?2
            AND (coalesce(original.conversation_origin, original.id) =
                 coalesce(selected.conversation_origin, selected.id)
              OR (?3 AND original.resume_handle = selected.resume_handle))",
        )?
        .exists(rusqlite::params![
            owner.binding_id.as_str(),
            binding.as_str(),
            owner.independent_owner.is_some()
        ])
}

// A message can arrive before or after its recipient's first frame. Resolve only the
// exact ended thread on the active sender's committed conversation, never a reused path.
fn read_resting_helper(
    reader: &Connection,
    recipient: &HelperRecipient,
) -> Result<Option<RestingHelper>, RunAgentReadError> {
    let session = recipient.session_id;
    let Some(helper) =
        read_helper_by_subagent_id(reader, session, &recipient.provider, &recipient.subagent_id)?
    else {
        return Ok(None);
    };
    let agents = RunAgentReader::new(reader);
    if !helper.own_run_state.is_terminal()
        || !can_steer_native(helper.own_run_state, helper.own_run_stop_trigger)
        || RunStateReader::new(reader)
            .read_run(&recipient.sender)?
            .is_none_or(|sender| sender.session_id != session || sender.state.is_terminal())
        || read_run_provider(reader, &recipient.sender)?
            .is_none_or(|sender| sender.binding_id != recipient.binding)
        || agents.read_agent(&session, &helper.own_run_id)?
            != agents.read_agent(&session, &recipient.sender)?
        || !helper_on_binding(
            reader,
            helper.own_run_id,
            &recipient.provider,
            &recipient.binding,
        )?
    {
        return Ok(None);
    }
    Ok(
        read_node(reader, &helper.child_handle)?.map(|node| RestingHelper {
            subagent_id: node.subagent_id,
            provider_path: helper.provider_path,
            role: node.role,
            model: node.model_id,
        }),
    )
}

// A node with its own run's state, the trigger of that run's newest stop, and whether a helper
// stop of the session names that run as the helper's own, in the order `helper_of_row` reads them,
// filtered by `filter`. The unary `+` drops the node's run id column's affinity, which would keep
// the log's run index from serving.
fn select_helpers_sql(filter: &str) -> String {
    let stopped = SessionEventType::AgentRunStopped;
    format!(
        "SELECT n.child_handle, n.subagent_id, n.provider_path, n.own_run_id, r.state,
    (SELECT json_extract(e.payload, '$.trigger') FROM session_events AS e
      WHERE e.session_id = n.session_id AND e.run_id = +n.own_run_id
        AND e.category = '{category}' AND e.type = '{stopped_type}'
      ORDER BY e.sequence DESC LIMIT 1),
    {held_stop}, n.role
  FROM agent_tree_nodes AS n JOIN runs AS r ON r.run_id = n.own_run_id
  {filter}",
        category = stopped.category().as_str(),
        stopped_type = stopped.as_str(),
        held_stop = held_stop_exists_sql("n.session_id", "n.own_run_id"),
    )
}
// A helper whose own run a held stop folds to stopped reads as stopped by a stop of every agent.
fn helper_of_row(row: &Row<'_>) -> rusqlite::Result<AgentTreeHelper> {
    let stored_state = text_column(row, 4, closed_word::<RunState>)?;
    let own_run_state = own_run_state_with_held_stop(stored_state, row.get(6)?);
    let own_run_stop_trigger = if own_run_state == stored_state {
        optional_text_column(row, 5, closed_word::<StopTrigger>)?
    } else {
        Some(StopTrigger::StopAll)
    };
    Ok(AgentTreeHelper {
        child_handle: text_column(row, 0, read_child_handle)?,
        subagent_id: row.get(1)?,
        role: row.get(7)?,
        provider_path: row.get(2)?,
        own_run_id: text_column(row, 3, |text| RunId::new(&text))?,
        own_run_state,
        own_run_stop_trigger,
    })
}

// The one helper `sql` finds with `params`, or `None`. Fails when SQLite refuses the read or a
// stored column does not read as its type, an unknown stop trigger among them.
fn read_helper(
    reader: &Connection,
    sql: &str,
    params: &[(&str, &dyn ToSql)],
) -> rusqlite::Result<Option<AgentTreeHelper>> {
    reader
        .prepare_cached(sql)?
        .query_row(params, helper_of_row)
        .optional()
}

/// Reads the newest standing and stop trigger for the provider's helper in this session.
pub fn read_helper_by_subagent_id(
    reader: &Connection,
    session_id: SessionId,
    provider_name: &ProviderId,
    subagent_id: &str,
) -> rusqlite::Result<Option<AgentTreeHelper>> {
    read_helper(
        reader,
        &SELECT_HELPER_BY_SUBAGENT_ID_SQL,
        named_params! {
            "@sessionId": session_id.text().as_str(),
            "@providerName": provider_name.as_str(),
            "@subagentId": subagent_id,
        },
    )
}

fn read_helper_by_name(
    reader: &Connection,
    session_id: SessionId,
    name: &str,
) -> rusqlite::Result<Option<AgentTreeHelper>> {
    read_helper(
        reader,
        &SELECT_HELPER_BY_NAME_SQL,
        named_params! { "@sessionId": session_id.text().as_str(), "@name": name },
    )
}

fn read_helper_by_provider_path(
    reader: &Connection,
    session_id: SessionId,
    provider_path: &str,
) -> rusqlite::Result<Option<AgentTreeHelper>> {
    read_helper(
        reader,
        &SELECT_HELPER_BY_PROVIDER_PATH_SQL,
        named_params! {
            "@sessionId": session_id.text().as_str(),
            "@providerPath": provider_path,
        },
    )
}
