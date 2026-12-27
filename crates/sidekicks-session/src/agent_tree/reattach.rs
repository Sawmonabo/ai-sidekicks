//! The helpers a session's driver re-attaches after a restart: each helper whose own run was live
//! before the restart, with every ancestor it hangs under, parents first, as the tree holds them.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::ReattachedHelper;

use crate::agent_tree::read::{AgentTreeReadError, SessionTree, own_run_parent};

/// The statements [`read_helpers_to_reattach`] prepares on a connection: the session's runs, its
/// nodes, and its helpers' starts, stops and moves.
pub const HELPER_REATTACH_STATEMENT_CAPACITY: usize = 3;

/// The helpers of `session_id` to re-attach: each node whose newest own run is in
/// `live_helper_runs`, marked live, and each ancestor of one along its parent nodes, once and not
/// live; by depth below the lead, then oldest first, each with whether the log holds it moved to
/// the background. An empty `live_helper_runs` reads nothing. Fails with
/// [`AgentTreeReadError::RunMissing`] when a kept node's own run has no row, and as SQLite or a
/// stored column does, a stored text the wire refuses included.
pub fn read_helpers_to_reattach(
    connection: &Connection,
    session_id: SessionId,
    live_helper_runs: &[RunId],
) -> Result<Vec<ReattachedHelper>, AgentTreeReadError> {
    if live_helper_runs.is_empty() {
        return Ok(Vec::new());
    }
    let live_helper_runs: HashSet<&RunId> = live_helper_runs.iter().collect();
    // A restart reads the whole log.
    let tree = SessionTree::read(connection, &session_id, i64::MAX)?;
    let nodes = &tree.nodes;
    let place_of_handle: HashMap<&ChildHandle, usize> = nodes
        .iter()
        .enumerate()
        .map(|(place, node)| (&node.child_handle, place))
        .collect();
    let parent_place = |place: usize| {
        nodes[place]
            .parent_child_handle
            .as_ref()
            .and_then(|handle| place_of_handle.get(handle).copied())
    };

    // Each node's liveness where it is kept: live first, so an ancestor walk never marks a live
    // node, and a walk stops at the first ancestor another walk already kept.
    let mut was_live: Vec<Option<bool>> = nodes
        .iter()
        .map(|node| live_helper_runs.contains(&node.own_run_id).then_some(true))
        .collect();
    for place in 0..nodes.len() {
        if was_live[place] != Some(true) {
            continue;
        }
        let mut ancestor = parent_place(place);
        while let Some(ancestor_place) = ancestor {
            if was_live[ancestor_place].is_some() {
                break;
            }
            was_live[ancestor_place] = Some(false);
            ancestor = parent_place(ancestor_place);
        }
    }

    // Kept places in the store's order, then a stable sort by depth: parents first, oldest first
    // within a depth.
    let mut kept: Vec<(usize, usize)> = (0..nodes.len())
        .filter(|&place| was_live[place].is_some())
        .map(|place| {
            let depth =
                std::iter::successors(parent_place(place), |&above| parent_place(above)).count();
            (depth, place)
        })
        .collect();
    kept.sort_by_key(|&(depth, _)| depth);

    kept.into_iter()
        .map(
            |(_, place)| -> Result<ReattachedHelper, AgentTreeReadError> {
                let node = &nodes[place];
                Ok(ReattachedHelper {
                    run_id: node.own_run_id,
                    parent_run_id: own_run_parent(tree.run(node.own_run_id)?.parent_run_id)?,
                    subagent_id: node.subagent_id.clone(),
                    parent_subagent_id: node.parent_subagent_id.clone(),
                    start_call_id: node.start_call_id.clone(),
                    role: node.role.clone(),
                    provider_path: node.provider_path.clone(),
                    model_id: node.model_id.clone(),
                    was_live: was_live[place] == Some(true),
                    is_in_background: tree.is_in_background(node.own_run_id),
                })
            },
        )
        .collect()
}

#[cfg(test)]
mod tests;
