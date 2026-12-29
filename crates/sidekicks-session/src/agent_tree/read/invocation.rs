//! A child's own invocation, keeping admitted settings separate from request observations.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::{ChildRunProvenance, RunSettingSource, RunSettingSources};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, closed_word, optional_text_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use super::head::run_ids_json;
use super::{AgentTreeReadError, LinkDraft, LinkSubject, SessionTree};
use crate::agent_tree::lookup::{HelperCarrier, followup_provider};
use crate::agent_tree::store::AgentTreeNode;
use crate::agents::projection::AgentRow;
use crate::queue_store::QueueItemReader;
use crate::run::agent::{RunAgentReader, queued_run_agent_sql};
use crate::run::read::read_run_provider;

// A model for pricing alone is not execution evidence. Each field follows its
// own newest actual reading, independently of the order in which helpers finish.
static SELECT_NEWEST_MODELS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT recorded.run_id, MAX(recorded.sequence),
                CASE WHEN recorded.type = '{rerouted}'
                     THEN json_extract(recorded.payload, '$.toModel')
                     ELSE json_extract(recorded.payload, '$.modelId') END,
                CASE WHEN recorded.type = '{rerouted}' THEN 'rerouted'
                     ELSE COALESCE(json_extract(recorded.payload, '$.modelSource'),
                                   json_extract(recorded.payload, '$.settingSources.model')) END
           FROM session_events AS recorded
          WHERE recorded.session_id = @session_id
            AND recorded.type IN ('{usage}', '{report}', '{rerouted}')
            AND recorded.run_id IN (SELECT value FROM json_each(@run_ids))
            AND (recorded.type = '{rerouted}'
                 OR (json_extract(recorded.payload, '$.modelId') IS NOT NULL
                     AND (json_extract(recorded.payload, '$.modelSource') IS NOT NULL
                          OR json_extract(recorded.payload, '$.settingSources.model') IS NOT NULL)))
            AND {readable}
          GROUP BY recorded.run_id, recorded.type = '{rerouted}'",
        rerouted = SessionEventType::AgentTurnRerouted.as_str(),
        usage = SessionEventType::UsageTokenCountRecorded.as_str(),
        report = SessionEventType::AgentRunEffortReported.as_str(),
        readable = readable_event_sql("recorded"),
    )
});

// A model-only report leaves effort untouched. A hook setting is a fallback
// when there is no request reporting the actual effort for this invocation.
static SELECT_REPORTED_EFFORTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT reported.run_id, MAX(reported.sequence),
                json_extract(reported.payload, '$.effort'),
                json_extract(reported.payload, '$.settingSources.effort')
           FROM session_events AS reported
          WHERE reported.session_id = @session_id
            AND reported.type = '{effort_reported}'
            AND reported.run_id IN (SELECT value FROM json_each(@run_ids))
            AND (json_extract(reported.payload, '$.settingSources.effort') IS NOT NULL
                 OR json_extract(reported.payload, '$.modelId') IS NULL)
            AND {readable}
          GROUP BY reported.run_id, json_extract(reported.payload, '$.settingSources.effort')",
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
                         json_extract(e.payload, '$.to')),
                json_extract(e.payload, '$.providerChild.modelId'),
                json_extract(e.payload, '$.providerChild.effort'),
                json_extract(e.payload, '$.providerChild.settingSources'),
                json_type(e.payload, '$.providerChild')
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

struct Reading {
    value: Option<ProviderToken>,
    source: RunSettingSource,
}

type Readings = HashMap<RunId, Reading>;

/// Settings displayed for the run and the facts a follow-up must check independently.
pub(super) struct ChildInvocation {
    /// The agent with the settings this run used.
    pub(super) agent: AgentRow,
    /// The agent's current provider, even when the displayed run used another.
    pub(super) command_provider: ProviderId,
    /// Only settings attributable to this specific run are displayed.
    pub(super) sources: RunSettingSources,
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
        let mut newest_models = read_newest(SELECT_NEWEST_MODELS_SQL.as_str())?;
        let mut reported_efforts = read_newest(SELECT_REPORTED_EFFORTS_SQL.as_str())?;
        let mut bindings = HashMap::with_capacity(carriers.len());
        if !own_runs.is_empty() {
            let mut agents = HashMap::new();
            let mut statement = reader.prepare_cached(&SELECT_INVOCATIONS_SQL)?;
            let mut rows = statement.query(named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_ids": run_ids_json(&own_runs),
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
                    if let Some(&place) = tree.node_of_run.get(&run) {
                        let node = &tree.nodes[place];
                        let initial = tree
                            .runs
                            .get(&run)
                            .and_then(|run| run.queued_at.as_ref())
                            .filter(|start| **start == node.started_at)
                            .map(|_| node);
                        admit_launch(row, run, initial, &mut newest_models, &mut reported_efforts)?;
                    } else {
                        bindings.insert(run, agents.get(&agent).cloned());
                    }
                }
            }
        }
        Ok(Self {
            admitted_runs,
            bindings,
            newest_models,
            reported_efforts,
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
        let mut resolved_model = None;
        let mut resolved_effort = None;
        let mut sources = RunSettingSources::default();
        loop {
            let run = tree.run(carrier)?;
            resolved_model = resolved_model.or_else(|| self.newest_models.get(&carrier));
            resolved_effort = resolved_effort.or_else(|| self.reported_efforts.get(&carrier));
            // Invocation defaults may come from the actual parent. Its own
            // reported execution never describes the child on screen.
            if carrier == draft.head_run {
                sources.model = resolved_model.map(|reading| reading.source);
                sources.effort = resolved_effort.map(|reading| reading.source);
            }
            if run.reached_by != Some(ChildRunProvenance::ProviderSubagent) {
                break;
            }
            carrier = super::own_run_parent(run.parent_run_id)?;
        }
        let followup_provider = followup_provider(&run_agent).cloned();
        let command_provider = run_agent.binding.provider_name.clone();
        let binding = &mut run_agent.binding;
        if let Some(admitted) = self.bindings.get(&carrier) {
            if let Some(admitted) = admitted {
                binding.clone_from(admitted);
                if carrier == draft.head_run {
                    sources.model.get_or_insert(RunSettingSource::SavedDefault);
                    if binding.effort.is_some() {
                        sources.effort.get_or_insert(RunSettingSource::SavedDefault);
                    }
                }
            }
            if tree.run(carrier)?.reached_by == Some(ChildRunProvenance::BridgeRun)
                && let Some(task) =
                    QueueItemReader::new(reader).bridge_task(session_id, &carrier)?
            {
                task.apply_to(binding);
                if carrier == draft.head_run {
                    if resolved_model.is_none() && task.model.is_some() {
                        sources.model = Some(RunSettingSource::Requested);
                    }
                    if resolved_effort.is_none() && task.effort.is_some() {
                        sources.effort = Some(RunSettingSource::Requested);
                    }
                }
            }
        }
        if let Some(model) = resolved_model.and_then(|reading| reading.value.as_ref()) {
            binding.model_id.clone_from(model);
        }
        if let Some(effort) = resolved_effort {
            binding.effort.clone_from(&effort.value);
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
            }
        }
        Ok(ChildInvocation {
            agent: run_agent,
            command_provider,
            sources,
            followup_provider,
            carrier: HelperCarrier::new(carrier, tree.run(carrier)?.parent_run_id),
        })
    }
}

// The node records the first opening only. A later run gets its own queued
// values, even if the same helper has already produced a different reading.
fn admit_launch(
    row: &rusqlite::Row<'_>,
    run: RunId,
    initial: Option<&AgentTreeNode>,
    models: &mut Readings,
    efforts: &mut Readings,
) -> rusqlite::Result<()> {
    let sources = optional_text_column(row, 5, |text| {
        serde_json::from_str::<RunSettingSources>(&text).map_err(StoredJsonFault::from)
    })?
    .unwrap_or_default();
    let initial = if row.get::<_, Option<String>>(6)?.is_none() {
        initial
    } else {
        None
    };
    for (field, readings, source, fallback) in [
        (
            3,
            models,
            sources.model,
            initial.and_then(|node| node.model_id.as_ref()),
        ),
        (
            4,
            efforts,
            sources.effort,
            initial.and_then(|node| node.effort.as_ref()),
        ),
    ] {
        if let Some(value) =
            optional_text_column(row, field, ProviderToken::new)?.or_else(|| fallback.cloned())
        {
            readings.entry(run).or_insert(Reading {
                value: Some(value),
                source: source.unwrap_or(RunSettingSource::Requested),
            });
        }
    }
    Ok(())
}

// One reading per source and run. The provider's report of no level
// carries more information than a missing report.
fn read_newest_readings(
    reader: &Connection,
    sql: &str,
    session_id: &SessionId,
    read_bound: i64,
    run_ids: &[RunId],
) -> rusqlite::Result<Readings> {
    let mut statement = reader.prepare_cached(sql)?;
    let mut rows = statement.query(named_params! {
        "@session_id": session_id.text().as_str(),
        "@run_ids": run_ids_json(run_ids),
        "@read_bound": read_bound,
    })?;
    let mut readings = Readings::new();
    while let Some(row) = rows.next()? {
        let run = text_column(row, 0, |text| RunId::new(&text))?;
        let source =
            optional_text_column(row, 3, closed_word)?.unwrap_or(RunSettingSource::Configured);
        if source == RunSettingSource::Execution || !readings.contains_key(&run) {
            readings.insert(
                run,
                Reading {
                    value: optional_text_column(row, 2, ProviderToken::new)?,
                    source,
                },
            );
        }
    }
    Ok(readings)
}
