//! The `workflow.*` reads over a definition's saved versions: one version, every version of the
//! workflow a run's pinned version belongs to, and the difference between two versions, with the
//! refusal a diff of two workflows answers with. The definition methods' table lists these methods.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::{AgentId, ToolName};
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::Never;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::{BoundedVec, UniqueList};
use crate::wire::record::JsonRecord;
use crate::wire::text::NonEmptyText;
use crate::workflow::definition::document::{
    WorkflowContentHash, WorkflowDefinitionId, WorkflowDocument, WorkflowEdge,
    WorkflowExpressionBindings, WorkflowNode, WorkflowNodeId, WorkflowNodeKindId,
    WorkflowNodeOnError, WorkflowNodeRetry, WorkflowTriggerInput, WorkflowTriggerNode,
    WorkflowVersionId,
};

// workflow.version.read and workflow.version.list

/// A full Code step whose packages could not be locked. The version was saved and cannot run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowCodePackageWarning {
    /// The step to mark in the editor.
    pub node_id: WorkflowNodeId,
    /// The package tool's explanation.
    pub detail: NonEmptyText,
}

/// The `workflow.version.read` input: a version is addressed by its definition and number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowVersionReadRequest {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// The version's number, counted from 1.
    pub version_number: SafeInt<1>,
}

/// The `workflow.version.read` result: one saved version, which never changes. A soft-deleted
/// definition's versions still read, because a run pins its version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowVersionReadResponse {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// The version's number.
    pub version_number: SafeInt<1>,
    /// The version's id, the one a run start takes.
    pub workflow_version_id: WorkflowVersionId,
    /// The hash of its hashed body.
    pub content_hash: WorkflowContentHash,
    /// The document.
    #[garde(dive)]
    pub document: WorkflowDocument,
    /// Each Code step without a package lock and why. Empty when all packages are locked.
    pub package_warnings: Vec<WorkflowCodePackageWarning>,
    /// When it was saved.
    #[garde(dive)]
    pub created_at: WireInstant,
}

/// The `workflow.version.list` input, keyed by a version id alone. A run holds only its pinned
/// version id, and a run whose definition was deleted still opens, so this read works from that
/// one handle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowVersionListRequest {
    /// Any version of the workflow.
    pub workflow_version_id: WorkflowVersionId,
}

/// Who saved a version: the person, or the agent that did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowVersionSavedBy {
    /// The person.
    User {
        /// Never present: the person is no agent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        agent_id: Option<Never>,
        /// A person's save has no agent name.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        name: Option<Never>,
    },
    /// An agent.
    Agent {
        /// The agent.
        agent_id: AgentId,
        /// The agent's name at save time, even if the session is later purged.
        name: ToolName,
    },
}

/// How many nodes and edges one version changed over another, counted over the hashed body only,
/// so a moved node never counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowVersionChangeCounts {
    /// Nodes added.
    pub nodes_added: SafeInt<0>,
    /// Nodes removed.
    pub nodes_removed: SafeInt<0>,
    /// Nodes changed.
    pub nodes_changed: SafeInt<0>,
    /// Edges added.
    pub edges_added: SafeInt<0>,
    /// Edges removed.
    pub edges_removed: SafeInt<0>,
}

/// One version in the list: the id a re-pin carries, the number a person reads, when it was saved
/// and by whom, and what it changed over the version before it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowVersionListEntry {
    /// The version's id.
    pub workflow_version_id: WorkflowVersionId,
    /// The version's number.
    pub version_number: SafeInt<1>,
    /// The hash of its hashed body.
    pub content_hash: WorkflowContentHash,
    /// When it was saved.
    #[garde(dive)]
    pub created_at: WireInstant,
    /// Who saved it.
    pub saved_by: WorkflowVersionSavedBy,
    /// What it changed over the version before it; absent on the first version.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowVersionChangeCounts")]
    pub changes_from_previous: Option<WorkflowVersionChangeCounts>,
}

/// The `workflow.version.list` result: every version of the pinned version's definition, oldest
/// first, never empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowVersionListResponse {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// Its versions, oldest first.
    #[garde(dive)]
    pub versions: BoundedVec<WorkflowVersionListEntry, 1, { usize::MAX }>,
}

// workflow.version.diff.read

/// The `workflow.version.diff.read` input: two versions of one workflow. Two versions of different
/// workflows are refused with `workflow.version.diffCrossWorkflow`, and nothing is compared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowVersionDiffReadRequest {
    /// The version compared from.
    pub from_workflow_version_id: WorkflowVersionId,
    /// The version compared to.
    pub to_workflow_version_id: WorkflowVersionId,
}

/// One node of a version difference, whole: the trigger travels with its inputs, every other node
/// as itself. A trigger with no inputs reads back as a plain node, losing nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum WorkflowVersionNode {
    /// A node other than the trigger, or a trigger that declares no inputs.
    Node(WorkflowNode),
    /// The trigger with the inputs it declares.
    Trigger(WorkflowTriggerNode),
}

/// The members of a node that decide what it runs, so a change to one dirties it; a rename, a notes
/// edit or an `order` change leaves them as they were. Each is read as it behaves, so an absent
/// member and its default compare equal.
#[derive(PartialEq)]
pub struct RunMembers<'node> {
    /// Its kind.
    kind: &'node WorkflowNodeKindId,
    /// Its kind's version.
    kind_version: SafeInt<1>,
    /// Its params, an agent node's provider binding among them.
    params: &'node JsonRecord,
    /// The targets of the node references in those parameters.
    expression_bindings: Option<&'node WorkflowExpressionBindings>,
    /// Whether it is switched off.
    pub is_disabled: bool,
    /// What its failure does, `stop` where it names none.
    on_error: WorkflowNodeOnError,
    /// Its retries; `None` for one try, whether named or not.
    retry: Option<WorkflowNodeRetry>,
    /// Whether it runs once, over its first item only.
    is_executed_once: bool,
    /// Whether it outputs one empty item where it would output none.
    always_outputs_data: bool,
    /// The inputs a trigger declares, empty where it names none; `None` for another node.
    inputs: Option<&'node [WorkflowTriggerInput]>,
}

/// The effective settings that determine whether a step can reuse its output.
pub fn run_members(node: &WorkflowVersionNode) -> RunMembers<'_> {
    macro_rules! run_members_of {
        ($node:expr, $inputs:expr) => {
            RunMembers {
                kind: &$node.kind,
                kind_version: $node.kind_version,
                params: &$node.params,
                expression_bindings: $node.expression_bindings.as_ref(),
                is_disabled: $node.disabled == Some(true),
                on_error: $node.on_error.unwrap_or(WorkflowNodeOnError::Stop),
                retry: $node.retry.filter(|retry| retry.max_tries.get() > 1),
                is_executed_once: $node.execute_once == Some(true),
                always_outputs_data: $node.always_output_data == Some(true),
                inputs: $inputs,
            }
        };
    }
    match node {
        WorkflowVersionNode::Node(node) => run_members_of!(node, None),
        WorkflowVersionNode::Trigger(trigger) => {
            run_members_of!(
                trigger,
                Some(
                    trigger
                        .inputs
                        .as_ref()
                        .map_or(&[][..], UniqueList::as_slice)
                )
            )
        }
    }
}

/// One node a version changed, whole, before and after.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowVersionNodeChange {
    /// The node in the version compared from.
    pub before: WorkflowVersionNode,
    /// The node in the version compared to.
    pub after: WorkflowVersionNode,
}

/// The `workflow.version.diff.read` result: the structural difference, computed in the daemon over
/// the hashed body only, so a moved node is never a change. The trigger counts as a node, and a
/// version that changed only the trigger's inputs names the trigger changed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowVersionDiffReadResponse {
    /// Nodes added.
    pub nodes_added: Vec<WorkflowVersionNode>,
    /// Nodes removed.
    pub nodes_removed: Vec<WorkflowVersionNode>,
    /// Nodes changed.
    pub nodes_changed: Vec<WorkflowVersionNodeChange>,
    /// Edges added.
    pub edges_added: Vec<WorkflowEdge>,
    /// Edges removed.
    pub edges_removed: Vec<WorkflowEdge>,
}

/// The details of `workflow.version.diffCrossWorkflow`: the two versions, of different
/// workflows, a diff named.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowVersionDiffCrossWorkflowDetails {
    /// The version compared from.
    pub from_workflow_version_id: WorkflowVersionId,
    /// The version compared to.
    pub to_workflow_version_id: WorkflowVersionId,
}

/// The TypeScript module of the version reads.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/definition/versions",
    doc: "The reads over a definition's saved versions: one version, every version of the \
          workflow a run's pinned version belongs to, and the difference between two versions, \
          with the refusal a diff of two workflows answers with.",
    definitions: &[
        Definition::read::<WorkflowCodePackageWarning>(),
        Definition::read::<WorkflowVersionReadRequest>(),
        Definition::read::<WorkflowVersionReadResponse>(),
        Definition::read::<WorkflowVersionListRequest>(),
        Definition::read::<WorkflowVersionSavedBy>(),
        Definition::read::<WorkflowVersionChangeCounts>(),
        Definition::read::<WorkflowVersionListEntry>(),
        Definition::read::<WorkflowVersionListResponse>(),
        Definition::read::<WorkflowVersionDiffReadRequest>(),
        Definition::read::<WorkflowVersionNode>(),
        Definition::read::<WorkflowVersionNodeChange>(),
        Definition::read::<WorkflowVersionDiffReadResponse>(),
        Definition::read::<WorkflowVersionDiffCrossWorkflowDetails>(),
    ],
    constants: &[],
    method_tables: &[],
};
