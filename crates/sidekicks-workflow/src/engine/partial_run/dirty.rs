//! Which nodes a partial run cannot reuse because the workflow changed: each settled step's data
//! compared, by the version that computed it, with the target version, a node whose run members
//! changed dirtied with what an insert, a delete, a switch or a connection change reaches.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::iter;

use fixedbitset::FixedBitSet;
use rusqlite::Connection;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDocumentHashedBody, WorkflowNodeId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::versions::run_members;

use super::{PartialRunPlanError, SettledStep};
use crate::definitions::stored_document::parse_stored_workflow_body;
use crate::definitions::versions::difference::{diff_workflow_bodies, version_node_id};
use crate::definitions::versions::history::{VersionRow, WorkflowVersions};
use crate::engine::tick::RunGraph;

/// The nodes of `graph`, the run graph of `target_version`, whose steps in `settled` a change since
/// the version that computed their data keeps a run from reusing, as [`dirty_nodes`] marks them.
/// Reads the target version's body and each version that computed those steps' data, and fails as
/// [`PartialRunPlanError`] says.
pub(super) fn read_dirty_nodes(
    connection: &Connection,
    target_version: &VersionRow,
    graph: &RunGraph,
    settled: &HashMap<WorkflowNodeId, Vec<SettledStep>>,
) -> Result<BTreeSet<WorkflowNodeId>, PartialRunPlanError> {
    let target_body = parse_stored_workflow_body(&target_version.definition_body)?;
    let mut node_ids_by_version: BTreeMap<WorkflowVersionId, BTreeSet<WorkflowNodeId>> =
        BTreeMap::new();
    for (node_id, steps) in settled {
        for step in steps {
            node_ids_by_version
                .entry(step.workflow_version_id)
                .or_default()
                .insert(node_id.clone());
        }
    }
    let versions = WorkflowVersions::new(connection);
    let sources = node_ids_by_version
        .into_iter()
        .map(|(workflow_version_id, node_ids)| {
            let version = versions.read_version(workflow_version_id)?;
            Ok(SourceVersion {
                body: parse_stored_workflow_body(&version.definition_body)?,
                node_ids,
            })
        })
        .collect::<Result<Vec<_>, PartialRunPlanError>>()?;
    Ok(dirty_nodes(&target_body, graph, &sources))
}

// A version that settled steps ran: its body, and the covered nodes whose settled step it ran.
pub(super) struct SourceVersion {
    pub(super) body: WorkflowDocumentHashedBody,
    pub(super) node_ids: BTreeSet<WorkflowNodeId>,
}

/// The nodes of `target_body`, whose run graph is `graph`, that a reused step cannot stand for,
/// each version of `sources` compared with the target and its marks kept only on the nodes whose
/// step it ran. A node whose [`run_members`] changed is dirty, and one switched on or off also marks
/// the nodes it feeds; a node inserted marks the nodes it feeds, and one deleted the nodes it fed
/// that remain; an added connection marks its destination, and a removed one its destination where
/// the target still holds it. Tool changes also mark the agents that can call them.
pub(super) fn dirty_nodes(
    target_body: &WorkflowDocumentHashedBody,
    graph: &RunGraph,
    sources: &[SourceVersion],
) -> BTreeSet<WorkflowNodeId> {
    let mut fed_places: Vec<Vec<usize>> = vec![Vec::new(); graph.node_count()];
    for place in 0..graph.node_count() {
        for &feeder in graph.forward_feeders(place) {
            fed_places[feeder].push(place);
        }
    }
    // Include disabled sources so switching a tool off also invalidates the caller's output.
    let mut callers = HashMap::<usize, Vec<usize>>::new();
    for edge in target_body.edges.iter().filter(|edge| edge.is_tool()) {
        callers
            .entry(graph.place(&edge.source))
            .or_default()
            .push(graph.place(&edge.target));
    }
    let target_node_ids: HashSet<&WorkflowNodeId> = iter::once(&target_body.trigger.id)
        .chain(target_body.nodes.iter().map(|node| &node.id))
        .collect();
    let mut dirty = BTreeSet::new();
    for source in sources {
        let difference = diff_workflow_bodies(&source.body, target_body);
        let mut marked: Vec<usize> = Vec::new();
        for change in &difference.nodes_changed {
            let (before, after) = (run_members(&change.before), run_members(&change.after));
            if before == after {
                continue;
            }
            let place = graph.place(version_node_id(&change.after));
            marked.push(place);
            if before.is_disabled != after.is_disabled {
                marked.extend(&fed_places[place]);
                if after.is_disabled
                    && let Some(agents) = callers.get(&place)
                {
                    marked.extend(agents);
                }
            }
        }
        for added in &difference.nodes_added {
            marked.extend(&fed_places[graph.place(version_node_id(added))]);
        }
        for removed in &difference.nodes_removed {
            let removed_id = version_node_id(removed);
            marked.extend(
                source
                    .body
                    .edges
                    .iter()
                    .filter(|edge| &edge.source == removed_id)
                    .filter(|edge| target_node_ids.contains(&edge.target))
                    .map(|edge| graph.place(&edge.target)),
            );
        }
        marked.extend(
            difference
                .edges_added
                .iter()
                .map(|edge| graph.place(&edge.target)),
        );
        marked.extend(
            difference
                .edges_removed
                .iter()
                .filter(|edge| target_node_ids.contains(&edge.target))
                .map(|edge| graph.place(&edge.target)),
        );
        // Attached nodes have no step of their own. Follow their callers through nested peers
        // before filtering to the steps computed by this version.
        let mut visited = FixedBitSet::with_capacity(graph.node_count());
        while let Some(place) = marked.pop() {
            if visited.put(place) {
                continue;
            }
            let node = graph.node(place);
            if !node.is_disabled()
                && let Some(agents) = callers.get(&place)
            {
                marked.extend(agents);
            }
            if source.node_ids.contains(&node.id) {
                dirty.insert(node.id.clone());
            }
        }
    }
    dirty
}
