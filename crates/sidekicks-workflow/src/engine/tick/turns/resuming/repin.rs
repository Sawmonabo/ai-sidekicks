//! Checks whether a parked run can resume on a different workflow version before writing
//! anything. Builds the target graph and identifies which completed steps the run can keep.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::{Map, Value};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDocumentHashedBody, WorkflowName, WorkflowNode, WorkflowNodeId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::WorkflowStepStatus;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, text_column};

use super::RunResumeRefusal;
use crate::definitions::errors::DefinitionRefusal;
use crate::definitions::store::read_latest_version;
use crate::definitions::stored_document::{StoredDocumentError, parse_stored_workflow_body};
use crate::definitions::versions::history::{WorkflowVersions, WorkflowVersionsError};
use crate::engine::partial_run::{PartialRunPlanError, ReplayTarget, plan_repin};
use crate::engine::ports::StepPayloadArtifacts;
use crate::engine::start::reload::{RunReloadError, read_run_events};
use crate::engine::start::{ReplayedEvent, check_run_graph, package_refusal};
use crate::engine::tick::RunGraph;
use crate::engine::tick::commit::RunLiveStep;
use crate::engine::tick::live_runs::LiveRun;
use crate::engine::tick::turns::EngineTick;
use crate::engine::tick::walk::KeptStep;
use crate::kinds::records::apply_run_variables;
use crate::not_found::{WorkflowNotFound, WorkflowVersionAddress};
use crate::runs::step_payload::{StepPayloadReadError, read_run_variables};

/// The statements a re-pin prepares on the tick's read connection: the target version's read,
/// which also reads each version that computed a kept step's data, the nodes whose outputs the run
/// holds, the run's steps of one node, the latest publication, package locks and the run's
/// event stream when a kept step assigned variables.
pub(crate) const REPIN_STATEMENT_CAPACITY: usize = 6;

// The nodes of a run with a step that succeeded or was skipped, whose outputs the run holds.
const HELD_NODES_SQL: &str = "SELECT DISTINCT node_id FROM workflow_steps
  WHERE workflow_run_id = ?1 AND is_active AND status IN ('succeeded', 'skipped')";

/// A run's move to another version of its workflow as its Resume takes it: the version, its name,
/// its nodes, the trigger's among them, its run graph, and the run's steps its rebuilt walk
/// keeps.
pub(in crate::engine::tick::turns) struct RepinTarget {
    /// The version the run joins.
    pub(in crate::engine::tick::turns) workflow_version_id: WorkflowVersionId,
    /// The workflow's name in that version.
    pub(in crate::engine::tick::turns) workflow_name: WorkflowName,
    /// The version's nodes by id, the trigger included.
    pub(in crate::engine::tick::turns) nodes: HashMap<WorkflowNodeId, WorkflowNode>,
    /// The version's run graph.
    pub(in crate::engine::tick::turns) graph: Arc<RunGraph>,
    /// The places of the graph the rebuilt walk covers, by place.
    pub(in crate::engine::tick::turns) covered: Arc<[bool]>,
    /// The original node target's place in the new graph, absent only on whole runs.
    pub(in crate::engine::tick::turns) sealed: Option<usize>,
    /// The kept steps' assignments in settlement order, independent of execution order.
    pub(in crate::engine::tick::turns) variables: Arc<Map<String, Value>>,
    /// The run's steps the rebuilt walk settles again under their own keys, in execution order.
    pub(in crate::engine::tick::turns) kept: Vec<KeptStep>,
}

/// Why a re-pin's reads did not finish; the run is left as it was.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RepinReadError {
    /// The read pool is closed, a connection did not open, or the read's task did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The run's steps did not read.
    #[error("the run's steps did not read")]
    Rows(#[from] rusqlite::Error),
    /// The settlement order for the kept assignments did not read.
    #[error(transparent)]
    Events(#[from] RunReloadError),
    /// A kept assignment did not read.
    #[error(transparent)]
    Assignments(#[from] StepPayloadReadError),
    /// The target version did not read.
    #[error(transparent)]
    Version(#[from] WorkflowVersionsError),
    /// The target version's stored body does not read.
    #[error(transparent)]
    Body(#[from] StoredDocumentError),
    /// The plan of the steps the run keeps did not read.
    #[error(transparent)]
    Plan(#[from] PartialRunPlanError),
}

/// Why a Resume may not move a run to another version.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RepinRefusal {
    /// The named attempt is still in flight: running, held, pending or waiting, or it settled in
    /// the Resume's turn ahead of the Resume, so its row is not yet written.
    AttemptInFlight(WorkflowStepKey),
    /// The target lacks a node whose outputs the run holds, or cannot reach a step it completed.
    VersionUnaccountable,
    /// The target lacks nodes that Resume needs to rerun failed or stopped steps.
    ResumeNodesMissing(Vec<WorkflowNodeId>),
}

impl EngineTick {
    /// The move of the run of `live`, which a Resume lifts, to `target`, or why it is refused with
    /// nothing written: `workflow.version.notFound` for a version no saved version of the run's
    /// workflow answers to, then each refusal of [`repin_refusal`] in its order, `settled_in_turn`
    /// the first step the Resume's turn settled ahead of it, then a start's checks of the target's
    /// graph for the run's repository and provider. The steps the run keeps are planned by
    /// [`plan_repin`]; their outputs are the run's own, already held.
    pub(super) async fn repin_target(
        &self,
        live: &LiveRun,
        settled_in_turn: Option<&WorkflowStepKey>,
        target: WorkflowVersionId,
    ) -> Result<RepinTarget, RunResumeRefusal> {
        let run_id = live.scope.run_id;
        let definition_id = live.scope.workflow_id;
        let (version, latest, held_nodes) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let version = WorkflowVersions::new(connection).read_version(target);
                Ok::<_, RepinReadError>((
                    version,
                    read_latest_version(connection, definition_id)?,
                    read_held_nodes(connection, run_id)?,
                ))
            })
            .await
            .map_err(RunResumeRefusal::Unread)?;
        let version = match version {
            Ok(version) if version.definition_id == live.scope.workflow_id => version,
            // Another workflow's version is none of this run's.
            Ok(_) => {
                let not_found = WorkflowNotFound::Version(WorkflowVersionAddress::Id {
                    workflow_version_id: target,
                });
                return Err(RunResumeRefusal::Target(not_found.into()));
            }
            Err(WorkflowVersionsError::NotFound(not_found)) => {
                return Err(RunResumeRefusal::Target(not_found.into()));
            }
            Err(error) => return Err(RunResumeRefusal::Unread(error.into())),
        };
        let Some(latest_version_number) = latest else {
            let missing = WorkflowNotFound::Definition { definition_id };
            return Err(RunResumeRefusal::Target(missing.into()));
        };
        if version.version_number != latest_version_number {
            return Err(RunResumeRefusal::Target(
                DefinitionRefusal::VersionStale {
                    definition_id,
                    expected_version_number: version.version_number,
                    latest_version_number,
                }
                .into(),
            ));
        }
        let body = parse_stored_workflow_body(&version.definition_body)
            .map_err(|error| RunResumeRefusal::Unread(error.into()))?;
        if let Some(refusal) = repin_refusal(live.live_steps(), settled_in_turn, &held_nodes, &body)
        {
            return Err(RunResumeRefusal::Repin(refusal));
        }
        let (nodes, graph) = check_run_graph(
            &self.kinds,
            &body,
            live.scope.project.is_some(),
            live.scope.provider.is_some(),
        )
        .map_err(RunResumeRefusal::Target)?;
        let sealed = live.walk.repin_target(&graph).map_err(|node_id| {
            RunResumeRefusal::Repin(RepinRefusal::ResumeNodesMissing(vec![node_id]))
        })?;
        if let Some(refusal) = package_refusal(&self.pool, target, &body.nodes)
            .await
            .map_err(|error| RunResumeRefusal::Unread(error.into()))?
        {
            return Err(RunResumeRefusal::Target(refusal));
        }
        let graph = Arc::new(graph);
        let planned = Arc::clone(&graph);
        let session_id = live.scope.session_id;
        let (covered, replayed, events) = self
            .pool
            .read(ReadLength::Long, move |connection| {
                let plan = plan_repin(connection, &version, &planned, run_id, sealed)?;
                let (covered, replayed) = plan.replayed(&planned, ReplayTarget::Repair);
                let events = if replayed
                    .iter()
                    .any(|step| step.settled.run_variables_ref.is_some())
                {
                    read_run_events(connection, &session_id, &[run_id])?
                        .remove(&run_id)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                Ok::<_, RepinReadError>((covered, replayed, events))
            })
            .await
            .map_err(RunResumeRefusal::Unread)?;
        let mut kept: Vec<KeptStep> = replayed
            .into_iter()
            .map(|replayed| KeptStep {
                step: replayed.settled.step,
                output_lengths: replayed.output_lengths,
            })
            .collect();
        kept.sort_by_key(|kept| kept.step.execution_index.get());
        let variables = kept_variables(&events, &kept, &*self.payloads)
            .await
            .map_err(|error| RunResumeRefusal::Unread(error.into()))?;
        Ok(RepinTarget {
            workflow_version_id: target,
            workflow_name: body.name,
            nodes,
            graph,
            covered,
            sealed,
            variables,
            kept,
        })
    }
}

/// Parallel steps can finish out of order. Replay only the kept assignments in log order,
/// without publishing any of their values again. Both paths supply sorted execution indices.
pub(in crate::engine::tick::turns) async fn kept_variables(
    events: &[ReplayedEvent],
    kept: &[KeptStep],
    payloads: &dyn StepPayloadArtifacts,
) -> Result<Arc<Map<String, Value>>, StepPayloadReadError> {
    let mut variables = Arc::new(Map::new());
    for (index, reference) in events.iter().filter_map(ReplayedEvent::assignments) {
        if kept
            .binary_search_by_key(&index, |step| step.step.execution_index.get())
            .is_ok()
        {
            let assignments = read_run_variables(payloads, Some(reference)).await?;
            apply_run_variables(&mut variables, assignments);
        }
    }
    Ok(variables)
}

/// The nodes of `run_id` whose outputs the run holds, each with a step that succeeded or was
/// skipped, read on `connection`.
fn read_held_nodes(
    connection: &Connection,
    run_id: WorkflowRunId,
) -> rusqlite::Result<HashSet<WorkflowNodeId>> {
    connection
        .prepare_cached(HELD_NODES_SQL)?
        .query_map([run_id.text().as_str()], |row| {
            text_column(row, 0, closed_word)
        })?
        .collect()
}

/// Refuses a move while an attempt is in flight or its settlement is still pending in this turn.
/// The target must reach every node whose outputs the run holds and include each failed or
/// stopped step's node.
pub(crate) fn repin_refusal<'tick>(
    live_steps: impl IntoIterator<Item = RunLiveStep<'tick>>,
    settled_in_turn: Option<&WorkflowStepKey>,
    held_nodes: &HashSet<WorkflowNodeId>,
    target: &WorkflowDocumentHashedBody,
) -> Option<RepinRefusal> {
    let live_steps: Vec<RunLiveStep<'tick>> = live_steps.into_iter().collect();
    if let Some(in_flight) = live_steps
        .iter()
        .filter(|live| is_in_flight(live))
        .min_by_key(|live| live.step.execution_index)
    {
        return Some(RepinRefusal::AttemptInFlight(in_flight.step.clone()));
    }
    if let Some(settled) = settled_in_turn {
        return Some(RepinRefusal::AttemptInFlight(settled.clone()));
    }
    let reached = reached_nodes(target);
    if !held_nodes.iter().all(|node_id| reached.contains(node_id)) {
        return Some(RepinRefusal::VersionUnaccountable);
    }
    let mut missing: Vec<WorkflowNodeId> = live_steps
        .iter()
        .filter(|live| {
            matches!(
                live.status,
                WorkflowStepStatus::Failed | WorkflowStepStatus::Stopped
            )
        })
        .map(|live| &live.step.node_id)
        .filter(|node_id| {
            target.trigger.id != **node_id && !target.nodes.iter().any(|node| node.id == **node_id)
        })
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    (!missing.is_empty()).then_some(RepinRefusal::ResumeNodesMissing(missing))
}

/// Whether `live` is an attempt still in flight: running, held for memory, pending, or waiting on
/// anything at all.
fn is_in_flight(live: &RunLiveStep<'_>) -> bool {
    match live.status {
        WorkflowStepStatus::Running
        | WorkflowStepStatus::WaitingMemory
        | WorkflowStepStatus::Pending
        | WorkflowStepStatus::Waiting => true,
        WorkflowStepStatus::Succeeded
        | WorkflowStepStatus::Failed
        | WorkflowStepStatus::Stopped
        | WorkflowStepStatus::Skipped
        | WorkflowStepStatus::Canceled => false,
    }
}

/// The nodes of `body` its trigger reaches along its connections, the trigger included.
fn reached_nodes(body: &WorkflowDocumentHashedBody) -> HashSet<&WorkflowNodeId> {
    let mut reached = HashSet::from([&body.trigger.id]);
    let mut next = VecDeque::from([&body.trigger.id]);
    while let Some(node_id) = next.pop_front() {
        for edge in body.edges.iter().filter(|edge| &edge.source == node_id) {
            if reached.insert(&edge.target) {
                next.push_back(&edge.target);
            }
        }
    }
    reached
}
