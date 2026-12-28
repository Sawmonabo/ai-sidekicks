//! The model, effort and provider a child actually used, shared by session starts and child heads.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use super::head::run_ids_json;
use super::{AgentTreeReadError, LinkDraft, LinkSubject, SessionTree};
use crate::agent_tree::lookup::{HelperCarrier, followup_provider};
use crate::agents::projection::AgentRow;
use crate::queue_store::QueueItemReader;
use crate::run::agent::{RunAgentReader, queued_run_agent_sql};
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
                CASE WHEN e.type = '{queued}' THEN {queued_agent}
                     ELSE COALESCE(json_extract(e.payload, '$.agentId'),
                                   json_extract(e.payload, '$.mainAgent.agentId')) END,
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
        queued_agent = queued_run_agent_sql("e"),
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
    let heads = HashSet::<RunId>::from([run_id]);
    Ok(read_child_invocations(reader, session_id, &heads, read_bound)?.remove(&run_id))
}

/// Resolve the requested child heads, including native helpers and independent agent
/// invocations, from one session tree and one set of provider reports. Older heads are
/// absent. Fails on a broken tree or an unreadable log.
pub fn read_child_invocations<Hasher: BuildHasher>(
    reader: &Connection,
    session_id: &SessionId,
    heads: &HashSet<RunId, Hasher>,
    read_bound: i64,
) -> Result<HashMap<RunId, AgentProviderBinding>, AgentTreeReadError> {
    let tree = SessionTree::read(reader, session_id, read_bound)?;
    let drafts = tree.link_drafts()?;
    if !drafts.iter().any(|draft| heads.contains(&draft.head_run)) {
        return Ok(HashMap::new());
    }
    let invocations = Invocations::read(reader, &tree, read_bound, &drafts)?;
    let agents = RunAgentReader::new(reader);
    drafts
        .iter()
        .filter(|draft| heads.contains(&draft.head_run))
        .map(|draft| {
            let invocation = invocations.agent(reader, &tree, draft, &agents)?;
            Ok((draft.head_run, invocation.agent.binding))
        })
        .collect()
}

type Readings = HashMap<RunId, (i64, Option<ProviderToken>)>;

/// Settings displayed for the run and the facts a follow-up must check independently.
pub(super) struct ChildInvocation {
    /// The agent with the settings this run used.
    pub(super) agent: AgentRow,
    /// The provider that can carry a follow-up, before applying display settings.
    pub(super) followup_provider: Option<ProviderId>,
    /// The actual turn that hosted this invocation.
    pub(super) carrier: HelperCarrier,
}

/// The session's child bindings at admission and the provider reports that supersede them.
pub(super) struct Invocations {
    /// Runs whose openings carry their own agent and ask.
    pub(super) admitted_runs: Vec<RunId>,
    bindings: HashMap<RunId, Option<AgentProviderBinding>>,
    newest_models: Readings,
    reported_efforts: Readings,
    node_models: HashMap<usize, Option<ProviderToken>>,
    node_efforts: HashMap<usize, Option<ProviderToken>>,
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
        let admitted_runs: Vec<RunId> = drafts
            .iter()
            .filter(|draft| matches!(draft.subject, LinkSubject::Run { .. }))
            .map(|draft| draft.head_run)
            .collect();
        let mut carriers = admitted_runs.clone();
        // Include lead turns carrying helpers, even when the lead has since switched.
        let lead_runs: HashSet<_> = tree
            .runs
            .values()
            .filter(|run| run.reached_by == Some(ChildRunProvenance::ProviderSubagent))
            .filter_map(|run| run.parent_run_id)
            .filter(|id| {
                tree.runs
                    .get(id)
                    .is_some_and(|run| run.parent_run_id.is_none())
            })
            .collect();
        carriers.extend(lead_runs);
        let own_runs: Vec<_> = carriers
            .iter()
            .chain(tree.node_of_run.keys())
            .copied()
            .collect();
        let read_newest =
            |sql: &str| read_newest_readings(reader, sql, session_id, read_bound, &own_runs);
        let newest_models = read_newest(SELECT_NEWEST_MODELS_SQL.as_str())?;
        let reported_efforts = read_newest(SELECT_REPORTED_EFFORTS_SQL.as_str())?;
        let node_readings = |readings: &Readings| {
            drafts
                .iter()
                .filter_map(|draft| match draft.subject {
                    LinkSubject::Node { place, .. } => {
                        let (_, value) = newest_of(&draft.own_runs, readings)?;
                        Some((place, value.clone()))
                    }
                    LinkSubject::Run { .. } => None,
                })
                .collect()
        };
        let node_models = node_readings(&newest_models);
        let node_efforts = node_readings(&reported_efforts);
        let mut bindings = HashMap::with_capacity(carriers.len());
        if !carriers.is_empty() {
            let mut agents = HashMap::new();
            let mut statement = reader.prepare_cached(&SELECT_INVOCATIONS_SQL)?;
            let mut rows = statement.query(named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_ids": run_ids_json(&carriers),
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
            node_models,
            node_efforts,
        })
    }

    /// Resolve this child's effective settings without reading its messages or tool history.
    pub(super) fn agent(
        &self,
        reader: &Connection,
        tree: &SessionTree,
        draft: &LinkDraft,
        agents: &RunAgentReader<'_>,
    ) -> Result<ChildInvocation, AgentTreeReadError> {
        let session_id = &tree.session_id;
        let mut run_agent = agents.read_agent_binding(session_id, &draft.head_run)?;
        // Follow the actual run chain to the process that carried this turn. A parent
        // helper can have moved to a newer turn since dispatch.
        let mut carrier = draft.head_run;
        while tree.run(carrier)?.reached_by == Some(ChildRunProvenance::ProviderSubagent) {
            carrier = super::own_run_parent(tree.run(carrier)?.parent_run_id)?;
        }
        let followup_provider = followup_provider(&run_agent).cloned();
        let binding = &mut run_agent.binding;
        if let Some(admitted) = self.bindings.get(&carrier) {
            if let Some(admitted) = admitted {
                binding.clone_from(admitted);
            }
            if tree.run(carrier)?.reached_by == Some(ChildRunProvenance::BridgeRun)
                && let Some(task) =
                    QueueItemReader::new(reader).bridge_task(session_id, &carrier)?
            {
                task.apply_to(binding);
            }
        }
        if let Some((_, Some(model))) = self.newest_models.get(&carrier) {
            binding.model_id.clone_from(model);
        }
        if let Some((_, effort)) = self.reported_efforts.get(&carrier) {
            binding.effort.clone_from(effort);
        }
        match draft.subject {
            LinkSubject::Run { .. } => {
                if let Some(owner) = read_run_provider(reader, &carrier)? {
                    binding.provider_name = owner.provider;
                }
            }
            LinkSubject::Node { place, .. } => {
                binding
                    .provider_name
                    .clone_from(&tree.nodes[place].provider_name);
                // Resolve each axis separately. A provider report of no effort is final.
                if let Some(model) = tree.lineage_places(Some(place)).find_map(|ancestor| {
                    self.node_models
                        .get(&ancestor)
                        .cloned()
                        .flatten()
                        .or_else(|| tree.nodes[ancestor].model_id.clone())
                }) {
                    binding.model_id = model;
                }
                if let Some(effort) = tree.lineage_places(Some(place)).find_map(|ancestor| {
                    self.node_efforts
                        .get(&ancestor)
                        .cloned()
                        .or_else(|| tree.nodes[ancestor].effort.clone().map(Some))
                }) {
                    binding.effort = effort;
                }
            }
        }
        Ok(ChildInvocation {
            agent: run_agent,
            followup_provider,
            carrier: HelperCarrier::new(carrier, tree.run(carrier)?.parent_run_id),
        })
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
