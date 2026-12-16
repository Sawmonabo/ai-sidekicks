//! Every saved agent referenced from a workflow, counted once per current workflow.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::kind::{
    WorkflowNodeKindSpec, WorkflowParamSpec, WorkflowParamType,
};

use super::stored_document::parse_stored_workflow_body;

/// Counts references in parameters typed as agents by the node's recorded kind and version.
/// Unreadable definitions fail the whole reading.
pub fn agent_usage(
    reader: &Connection,
    kinds: &[WorkflowNodeKindSpec],
) -> Result<Record<AgentDefinitionId, SafeInt<0>>, Box<dyn Error + Send + Sync>> {
    let mut statement = reader
        .prepare("SELECT definition_body FROM workflow_definitions WHERE deleted_at IS NULL")?;
    let mut counts = BTreeMap::new();
    for body in statement.query_map([], |row| row.get::<_, String>(0))? {
        let mut used = BTreeSet::new();
        for node in parse_stored_workflow_body(&body?)?.nodes {
            let Some(kind) = kinds
                .iter()
                .find(|kind| kind.kind == node.kind && kind.version == node.kind_version)
            else {
                continue;
            };
            for param in &kind.params {
                if let WorkflowParamSpec::Leaf(leaf) = param
                    && leaf.param_type == WorkflowParamType::Agent
                    && let Some(value) = node.params.as_map().get(leaf.id.0.as_str())
                    && let Some(text) = value.0.as_str()
                    && let Ok(id) = AgentDefinitionId::new(text)
                {
                    used.insert(id);
                }
            }
        }
        for id in used {
            *counts.entry(id).or_insert(0u64) += 1;
        }
    }
    Ok(Record::new(
        counts
            .into_iter()
            .map(|(id, count)| {
                (
                    id,
                    SafeInt::new(count).expect("the number of workflows fits"),
                )
            })
            .collect(),
    )
    .expect("agent ids are record keys"))
}
