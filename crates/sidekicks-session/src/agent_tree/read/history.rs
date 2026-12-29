//! Imported helpers belong to the transcript. Only the list read builds their tree entries.
//! No handle here resolves through the live agent index or binds a provider conversation.

use std::collections::HashMap;

use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::subagent::SubagentLifecyclePayload;

use super::SessionTree;
use super::head::HelperHead;
use crate::agent_tree::store::AgentTreeNode;

/// Scope the imported turn to its own record even if a live process reuses the native id.
pub(crate) fn handle(run_id: RunId) -> ChildHandle {
    ChildHandle::new(format!("history:{run_id}")).expect("a prefixed run id fits a child handle")
}

/// Starts paired to a historical creation without a live node.
#[derive(Default)]
pub(super) struct ImportedChildren {
    starts: HashMap<RunId, SubagentLifecyclePayload>,
}

impl ImportedChildren {
    /// The first matched start owns the task and the optional launch.
    pub(super) fn record(&mut self, run_id: RunId, start: SubagentLifecyclePayload) {
        self.starts.entry(run_id).or_insert(start);
    }

    /// Add terminal children only to the tree used to list the transcript.
    pub(super) fn add_to(
        self,
        tree: &mut SessionTree,
        helpers: &mut HashMap<ChildHandle, HelperHead>,
    ) {
        for (run_id, start) in self.starts {
            let Some(run) = tree.runs.get(&run_id) else {
                continue;
            };
            if start.session_id != tree.session_id
                || run.reached_by != Some(ChildRunProvenance::ProviderSubagent)
                || run.parent_run_id != Some(start.run_id)
                || !run.state.is_terminal()
                || tree.node_of_run.contains_key(&run_id)
                || !tree.runs.contains_key(&start.run_id)
            {
                continue;
            }
            let Some(started_at) = run.queued_at.clone() else {
                continue;
            };
            let child_handle = handle(run_id);
            let place = tree.nodes.len();
            tree.node_of_handle.insert(child_handle.clone(), place);
            tree.node_of_run.insert(run_id, place);
            // AncestryWalk follows the recorded parent run even for nested imports. There
            // is no persistent parent handle and no permission to address this helper.
            tree.nodes.push(AgentTreeNode {
                child_handle: child_handle.clone(),
                session_id: tree.session_id,
                provider_name: start.provider.clone(),
                subagent_id: start.subagent_id.clone(),
                parent_subagent_id: None,
                parent_child_handle: None,
                name: None,
                role: None,
                provider_path: None,
                ask: None,
                model_id: None,
                effort: None,
                start_call_id: start.parent_tool_call_id.clone(),
                own_run_id: run_id,
                started_at: started_at.clone(),
                updated_at: started_at,
            });
            helpers
                .entry(child_handle)
                .or_default()
                .started(run_id, start);
        }
    }
}
