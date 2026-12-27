//! The model, effort and provider a child actually used, shared by session starts and child heads.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use super::head::run_ids_json;
use super::{AgentTreeReadError, LinkDraft, LinkSubject, SessionTree};
use crate::agents::projection::AgentRow;
use crate::queue_store::QueueItemReader;
use crate::run::agent::RunAgentReader;
use crate::run::read::read_run_provider;

// Each listed run's newest readable usage row that names a model, with its place in the log; the
// bare columns read from the row `MAX` picks.
static SELECT_NEWEST_MODELS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT recorded.run_id, MAX(recorded.sequence),
       json_extract(recorded.payload, '$.modelId')
  FROM session_events AS recorded
  WHERE recorded.session_id = @session_id
    AND recorded.type = '{usage}'
    AND recorded.run_id IN (SELECT value FROM json_each(@run_ids))
    AND json_extract(recorded.payload, '$.modelId') IS NOT NULL
    AND {readable}
  GROUP BY recorded.run_id",
        usage = SessionEventType::UsageTokenCountRecorded.as_str(),
        readable = readable_event_sql("recorded"),
    )
});

// Each listed run's newest readable effort its provider reported, with its place in the log; the
// bare columns read from the row `MAX` picks.
static SELECT_REPORTED_EFFORTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT reported.run_id, MAX(reported.sequence),
       json_extract(reported.payload, '$.effort')
  FROM session_events AS reported
  WHERE reported.session_id = @session_id
    AND reported.type = '{effort_reported}'
    AND reported.run_id IN (SELECT value FROM json_each(@run_ids))
    AND {readable}
  GROUP BY reported.run_id",
        effort_reported = SessionEventType::AgentRunEffortReported.as_str(),
        readable = readable_event_sql("reported"),
    )
});

// A new agent brings its binding with it. A later run of the same agent uses the binding
// after the last switch preceding that run. Read these in order once for all the heads.
static SELECT_INVOCATIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT CASE WHEN e.type = '{queued}' THEN e.run_id END,
                COALESCE(json_extract(e.payload, '$.agentId'),
                         json_extract(e.payload, '$.resolvedAgent.agentId'),
                         json_extract(e.payload, '$.mainAgent.agentId')),
                COALESCE(json_extract(e.payload, '$.resolvedAgent.binding'),
                         json_extract(e.payload, '$.mainAgent.binding'),
                         json_extract(e.payload, '$.to'))
           FROM session_events AS e
          WHERE e.session_id = @session_id
            AND ((e.type = '{queued}' AND e.run_id IN (SELECT value FROM json_each(@run_ids)))
                 OR (e.type = '{changed}'
                     AND json_extract(e.payload, '$.inheritedFromParent') IS NULL)
                 OR (e.type = '{created}' AND json_extract(e.payload, '$.mainAgent') IS NOT NULL))
            AND {readable}
          ORDER BY e.sequence",
        queued = SessionEventType::AgentRunQueued.as_str(),
        changed = SessionEventType::AgentProviderBindingChanged.as_str(),
        created = SessionEventType::SessionCreated.as_str(),
        readable = readable_event_sql("e"),
    )
});

/// Read the child calling a session tool on the same snapshot as its provider reports.
/// Returns none if the run no longer heads a child. Fails on a broken tree or unreadable log.
pub fn read_child_invocation(
    reader: &Connection,
    session_id: &SessionId,
    run_id: RunId,
    read_bound: i64,
) -> Result<Option<AgentProviderBinding>, AgentTreeReadError> {
    let tree = SessionTree::read(reader, session_id, read_bound)?;
    let drafts = tree.link_drafts()?;
    let Some(draft) = drafts.iter().find(|draft| draft.head_run == run_id) else {
        return Ok(None);
    };
    let agent = Invocations::read(reader, &tree, read_bound, &drafts)?.agent(
        reader,
        &tree,
        draft,
        &RunAgentReader::new(reader),
    )?;
    Ok(Some(agent.binding))
}

type Readings = HashMap<RunId, (i64, Option<ProviderToken>)>;

/// The session's child bindings at admission and the provider reports that supersede them.
pub(super) struct Invocations {
    /// Runs whose openings carry their own agent and ask.
    pub(super) admitted_runs: Vec<RunId>,
    bindings: HashMap<RunId, Option<AgentProviderBinding>>,
    newest_models: Readings,
    reported_efforts: Readings,
    node_reported_efforts: HashMap<usize, Option<ProviderToken>>,
}

impl Invocations {
    /// Read openings and reports once for all listed children, up to the same log bound.
    pub(super) fn read(
        reader: &Connection,
        tree: &SessionTree,
        read_bound: i64,
        drafts: &[LinkDraft],
    ) -> rusqlite::Result<Self> {
        let session_id = &tree.session_id;
        let own_runs: Vec<RunId> = drafts
            .iter()
            .flat_map(|draft| draft.own_runs.iter().copied())
            .collect();
        let read_newest =
            |sql: &str| read_newest_readings(reader, sql, session_id, read_bound, &own_runs);
        let newest_models = read_newest(SELECT_NEWEST_MODELS_SQL.as_str())?;
        let reported_efforts = read_newest(SELECT_REPORTED_EFFORTS_SQL.as_str())?;
        // Each node's newest reported effort by its place, a report of none included.
        let node_reported_efforts: HashMap<usize, Option<ProviderToken>> = drafts
            .iter()
            .filter_map(|draft| match draft.subject {
                LinkSubject::Node { place, .. } => {
                    let (_, effort) = newest_of(&draft.own_runs, &reported_efforts)?;
                    Some((place, effort.clone()))
                }
                LinkSubject::Run { .. } => None,
            })
            .collect();
        let admitted_runs: Vec<RunId> = drafts
            .iter()
            .filter(|draft| matches!(draft.subject, LinkSubject::Run { .. }))
            .map(|draft| draft.head_run)
            .collect();
        let mut bindings = HashMap::with_capacity(admitted_runs.len());
        if !admitted_runs.is_empty() {
            let mut agents = HashMap::new();
            let mut statement = reader.prepare_cached(&SELECT_INVOCATIONS_SQL)?;
            let mut rows = statement.query(named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_ids": run_ids_json(&admitted_runs),
                "@read_bound": read_bound,
            })?;
            while let Some(row) = rows.next()? {
                let agent = text_column(row, 1, |text| AgentId::new(&text))?;
                if let Some(binding) = optional_text_column(row, 2, |text| {
                    serde_json::from_str::<AgentProviderBinding>(&text)
                        .map_err(StoredJsonFault::from)
                })? {
                    agents.insert(agent, binding);
                }
                if let Some(run) = optional_text_column(row, 0, |text| RunId::new(&text))? {
                    bindings.insert(run, agents.get(&agent).cloned());
                }
            }
        }
        Ok(Self {
            admitted_runs,
            bindings,
            newest_models,
            reported_efforts,
            node_reported_efforts,
        })
    }

    /// Resolve this child's effective settings without reading its messages or tool history.
    pub(super) fn agent(
        &mut self,
        reader: &Connection,
        tree: &SessionTree,
        draft: &LinkDraft,
        agents: &RunAgentReader<'_>,
    ) -> Result<AgentRow, AgentTreeReadError> {
        let session_id = &tree.session_id;
        let mut run_agent = agents.read_agent_binding(session_id, &draft.head_run)?;
        // A provider helper runs under its parent's agent, so the model and effort its own start
        // named, else the ones the nearest helper above it started on, which it inherited, come
        // before that agent's binding; the model it ran on comes first, and each helper's
        // reported effort, a report of none included, before the effort its start named.
        let place = match &draft.subject {
            LinkSubject::Node { place, .. } => {
                run_agent
                    .binding
                    .provider_name
                    .clone_from(&tree.nodes[*place].provider_name);
                Some(*place)
            }
            LinkSubject::Run { .. } => {
                self.apply_invocation(reader, session_id, draft.head_run, &mut run_agent.binding)?;
                if let Some((_, effort)) = self.reported_efforts.get(&draft.head_run) {
                    run_agent.binding.effort.clone_from(effort);
                }
                None
            }
        };
        run_agent.binding.model_id = newest_of(&draft.own_runs, &self.newest_models)
            .and_then(|(_, model)| model.clone())
            .or_else(|| tree.lineage(place).find_map(|node| node.model_id.clone()))
            .unwrap_or(run_agent.binding.model_id);
        run_agent.binding.effort = tree
            .lineage_places(place)
            .find_map(|ancestor| {
                self.node_reported_efforts
                    .get(&ancestor)
                    .cloned()
                    .or_else(|| tree.nodes[ancestor].effort.clone().map(Some))
            })
            .unwrap_or(run_agent.binding.effort);
        Ok(run_agent)
    }

    /// Restores one readable run's opening and its overrides. A runtime binding names the
    /// provider that actually took the run. Fails on an unreadable queue item or runtime row.
    fn apply_invocation(
        &mut self,
        reader: &Connection,
        session_id: &SessionId,
        run_id: RunId,
        binding: &mut AgentProviderBinding,
    ) -> rusqlite::Result<()> {
        if let Some(admitted) = self.bindings.remove(&run_id) {
            if let Some(admitted) = admitted {
                *binding = admitted;
            }
            if let Some(task) = QueueItemReader::new(reader).bridge_task(session_id, &run_id)? {
                task.apply_to(binding);
            }
        }
        if let Some(owner) = read_run_provider(reader, &run_id)? {
            binding.provider_name = owner.provider;
        }
        Ok(())
    }
}

// Each of `run_ids` with the newest readable row `sql` picks for it, the newest model or the
// newest reported effort: the row's place in the log and the value it names, `None` where it
// names none, which fails the read when longer than a binding's value holds.
fn read_newest_readings(
    reader: &Connection,
    sql: &str,
    session_id: &SessionId,
    read_bound: i64,
    run_ids: &[RunId],
) -> rusqlite::Result<Readings> {
    reader
        .prepare_cached(sql)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_ids": run_ids_json(run_ids),
                "@read_bound": read_bound,
            },
            |row| {
                Ok((
                    text_column(row, 0, |text| RunId::new(&text))?,
                    (
                        row.get(1)?,
                        optional_text_column(row, 2, ProviderToken::new)?,
                    ),
                ))
            },
        )?
        .collect()
}

// The newest reading among `runs` that `newest` holds, a reading of none included;
// `None` where it holds no reading of them.
fn newest_of<'readings>(
    runs: &[RunId],
    newest: &'readings Readings,
) -> Option<&'readings (i64, Option<ProviderToken>)> {
    runs.iter()
        .filter_map(|run_id| newest.get(run_id))
        .max_by_key(|(sequence, _)| *sequence)
}
