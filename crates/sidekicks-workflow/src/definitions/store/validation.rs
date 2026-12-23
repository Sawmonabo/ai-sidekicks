//! Checks shared by saved workflows, imports and the agent's validation tool.

use std::collections::HashMap;

use sidekicks_contracts::jsonrpc::issue::{ISSUES_MAX, IssuePathSegment};
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowEdge, WorkflowName, WorkflowNode, WorkflowNodeId,
    WorkflowTriggerNode,
};
use sidekicks_contracts::workflow::definition::item::WorkflowPinnedItem;
use sidekicks_contracts::workflow::definition::refusals::{
    WorkflowDefinitionFinding, check_workflow_graph,
};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::params::check_node_params;
use super::{WorkflowDefinitionStore, WorkflowDefinitionStoreError};
use crate::definitions::errors::{DefinitionRefusal, name_taken_finding, refuse_unless_empty};
use crate::definitions::library::WorkflowLibrary;
use crate::expressions::save_check::{DocumentReferences, check_expressions};

impl WorkflowDefinitionStore {
    /// Checks a document as a save does, without writing or resolving packages. Pass the
    /// workflow being edited to allow its own name.
    pub(crate) async fn refuse_findings(
        &self,
        name: &WorkflowName,
        trigger: Option<&WorkflowTriggerNode>,
        nodes: &[WorkflowNode],
        edges: &[WorkflowEdge],
        pins: Option<&Record<String, Vec<WorkflowPinnedItem>>>,
        saved_definition_id: Option<WorkflowDefinitionId>,
    ) -> Result<DocumentReferences, WorkflowDefinitionStoreError> {
        let (mut findings, references) =
            self.document_findings(trigger, nodes, edges, pins).await?;
        let name = name.as_str().to_owned();
        let is_name_held = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, WorkflowDefinitionStoreError>(
                    WorkflowLibrary::new(connection)
                        .name_holder(&name, saved_definition_id)?
                        .is_some(),
                )
            })
            .await?;
        if is_name_held {
            findings.push(name_taken_finding());
        }
        refuse_unless_empty(findings)?;
        Ok(references)
    }

    /// Check the graph, pins, parameters and expressions against the configured kinds. An
    /// unreadable tool binding refuses the document before reporting individual findings.
    pub(super) async fn document_findings(
        &self,
        trigger: Option<&WorkflowTriggerNode>,
        nodes: &[WorkflowNode],
        edges: &[WorkflowEdge],
        pins: Option<&Record<String, Vec<WorkflowPinnedItem>>>,
    ) -> Result<(Vec<WorkflowDefinitionFinding>, DocumentReferences), WorkflowDefinitionStoreError>
    {
        let trigger = trigger.map(WorkflowNode::from);
        let mut node_handles = HashMap::new();
        let mut shell_line_params = HashMap::new();
        let mut param_findings = Vec::new();
        let mut unreadable = Vec::new();
        let document_place = || IssuePathSegment::Member("document".to_owned());
        let node_places = trigger
            .iter()
            .map(|_| {
                vec![
                    document_place(),
                    IssuePathSegment::Member("trigger".to_owned()),
                ]
            })
            .chain((0..nodes.len()).map(|index| {
                vec![
                    document_place(),
                    IssuePathSegment::Member("nodes".to_owned()),
                    IssuePathSegment::index(index),
                ]
            }));
        for (node, node_place) in trigger.iter().chain(nodes).zip(node_places) {
            if let Some(rules) = self.node_kinds.kind_rules(node) {
                node_handles.insert(node.id.clone(), rules.handles);
                if let Some(param) = rules.shell_line_param {
                    shell_line_params.insert(node.id.clone(), param);
                }
            }
            if let Some(kind) = self.node_kinds.kind_of(node) {
                let faults = check_node_params(
                    node,
                    &node_place,
                    &kind.spec.params,
                    self.offers_callback.as_ref(),
                )?;
                param_findings.extend(faults.findings);
                unreadable.extend(faults.unreadable);
            }
        }
        if !unreadable.is_empty() {
            unreadable.truncate(ISSUES_MAX);
            return Err(DefinitionRefusal::Unreadable { issues: unreadable }.into());
        }
        let mut findings = check_workflow_graph(trigger.as_ref(), nodes, edges, &node_handles);
        if let Some(pins) = pins {
            for key in pins.as_map().keys() {
                let id = WorkflowNodeId::new(key.clone());
                if !id
                    .as_ref()
                    .and_then(|id| node_handles.get(id))
                    .is_some_and(|handles| handles.can_pin)
                {
                    findings.push(WorkflowDefinitionFinding::PinRequiresSingleOutput {
                        node_ids: id.into_iter().collect(),
                    });
                }
            }
        }
        findings.extend(param_findings);
        let (expression_findings, references) = check_expressions(
            trigger.as_ref(),
            nodes,
            |node| shell_line_params.get(&node.id).copied(),
            &self.shell_line_bound,
        )
        .await?;
        findings.extend(expression_findings);
        Ok((findings, references))
    }
}
