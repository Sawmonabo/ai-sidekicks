//! A helper of a session's agent tree found by what a tool call names, its id, its name or its
//! path in its provider's tree, with its newest own run's state and stop trigger, for the drivers'
//! hooks through [`StoredAgentTreeLookup`].

use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _, Row, ToSql, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::agent_tree_lookup::{AgentTreeHelper, AgentTreeLookup};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};

use crate::agent_tree::read::{held_stop_exists_sql, own_run_state_with_held_stop};
use crate::agent_tree::store::read_child_handle;

/// The statements the agent tree lookup keeps prepared: one per way a helper is named.
pub const AGENT_TREE_LOOKUP_STATEMENT_CAPACITY: usize = 3;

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
    {held_stop}
  FROM agent_tree_nodes AS n JOIN runs AS r ON r.run_id = n.own_run_id
  {filter}",
        category = stopped.category().as_str(),
        stopped_type = stopped.as_str(),
        held_stop = held_stop_exists_sql("n.session_id", "n.own_run_id"),
    )
}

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

fn read_helper_by_subagent_id(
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

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};
    use sidekicks_contracts::agent::tree::ChildHandle;
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::run::control::StopTrigger;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::run::state::RunState;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::instant::instant;
    use sidekicks_provider::port::agent_tree_lookup::AgentTreeHelper;
    use sidekicks_store::database::writer::test_file::test_run_id;

    use crate::agent_tree::store::NewAgentTreeNode;

    fn provider(name: &str) -> ProviderId {
        ProviderId::new(name.to_owned()).expect("a provider id")
    }

    fn handle(text: &str) -> ChildHandle {
        ChildHandle::new(text.to_owned()).expect("a child handle")
    }

    // Writes a run of `session_id` in `state`.
    fn insert_run(writer: &Connection, session_id: SessionId, state: &str) -> RunId {
        let run_id = test_run_id();
        writer
            .execute(
                "INSERT INTO runs (run_id, session_id, state, run_version) VALUES (?1, ?2, ?3, 2)",
                params![run_id.text().as_str(), session_id.text().as_str(), state],
            )
            .expect("the test writes the run");
        run_id
    }

    // A node of `subagent_id` under `provider_name` with `name` and `provider_path`, its first own
    // run `own_run_id` started at `started_at`.
    fn node(
        (session_id, provider_name): (SessionId, &str),
        (child_handle, subagent_id): (&str, &str),
        (name, provider_path): (Option<&str>, Option<&str>),
        own_run_id: RunId,
        started_at: &str,
    ) -> NewAgentTreeNode {
        NewAgentTreeNode {
            child_handle: handle(child_handle),
            session_id,
            provider_name: provider(provider_name),
            subagent_id: subagent_id.to_owned(),
            parent_subagent_id: None,
            parent_child_handle: None,
            name: name.map(str::to_owned),
            role: None,
            provider_path: provider_path.map(str::to_owned),
            ask: None,
            model_id: None,
            effort: None,
            start_call_id: None,
            own_run_id,
            started_at: instant(started_at),
        }
    }

    fn helper(
        (child_handle, subagent_id): (&str, &str),
        provider_path: Option<&str>,
        own_run_id: RunId,
        (own_run_state, own_run_stop_trigger): (RunState, Option<StopTrigger>),
    ) -> AgentTreeHelper {
        AgentTreeHelper {
            child_handle: handle(child_handle),
            subagent_id: subagent_id.to_owned(),
            provider_path: provider_path.map(str::to_owned),
            own_run_id,
            own_run_state,
            own_run_stop_trigger,
        }
    }
}
