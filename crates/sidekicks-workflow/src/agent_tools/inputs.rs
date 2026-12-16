//! Tool arguments are `snake_case`. The document itself keeps its wire format. No tool accepts
//! a session, which always comes from the invoking turn.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::project::ProjectName;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowDocument, WorkflowDraftDocument, WorkflowNodeId,
    WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::control::{WorkflowCancelReason, WorkflowNodeExecuteScope};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::list::WorkflowRunListCursor;
use sidekicks_contracts::workflow::run::status::WorkflowRunStatus;
use sidekicks_contracts::workflow::run::step::methods::{
    WorkflowStepPayloadKind, WorkflowStepReadCursor,
};
use sidekicks_contracts::workflow::run::trigger::WorkflowTriggerKind;

/// The `workflow_read` input: one version of a workflow, and with `diff_from_version` its changes
/// since that version. It drives the definition read, the version read and the version diff, each
/// addressed by version number.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowReadToolInput {
    /// The workflow.
    #[schemars(description = "The workflow's id, from workflow_list.")]
    pub(crate) definition_id: WorkflowDefinitionId,
    /// The version read; the latest when absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(
        with = "SafeInt<1>",
        description = "The version number. Omitted, the latest."
    )]
    pub(crate) version: Option<SafeInt<1>>,
    /// The earlier version the result names the changes since.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(
        with = "SafeInt<1>",
        description = "An earlier version number; the result adds what changed since it."
    )]
    pub(crate) diff_from_version: Option<SafeInt<1>>,
}

/// The `workflow_validate` input: a document checked as a save would check it, unsaved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct WorkflowValidateToolInput {
    /// The document to check.
    #[schemars(
        description = "The document to check. The result lists every finding a save would refuse."
    )]
    #[garde(dive)]
    pub(crate) document: WorkflowDraftDocument,
}

/// The `workflow_schedule_set` input: a new schedule for a workflow's schedule trigger. The tool
/// reads the workflow and saves a new version, so it names the version it read and is refused when
/// another save came first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowScheduleSetToolInput {
    /// The workflow.
    #[schemars(description = "The workflow's id, from workflow_list.")]
    pub(crate) definition_id: WorkflowDefinitionId,
    /// The version the change was made over.
    #[schemars(
        description = "The version number read before this change; refused if a newer version \
                       exists."
    )]
    pub(crate) expected_version_number: SafeInt<1>,
    /// A cron expression, every followed by a number and m, h or d, or off.
    #[schemars(
        description = "A cron expression, such as 0 0 8 * * 1-5; every followed by a number and m, h or d, such as every 2h; or off, which stops the schedule."
    )]
    pub(crate) expression: NonEmptyText,
    /// The time zone for a cron expression.
    #[schemars(
        with = "NonEmptyText",
        description = "The IANA time zone a cron expression is read in, such as America/New_York. Required with a cron expression."
    )]
    #[serde(
        default,
        deserialize_with = "sidekicks_contracts::wire::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) time_zone: Option<NonEmptyText>,
}

/// One page of the machine's workflow runs.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowRunsToolInput {
    /// Only runs of this workflow, by its id from `workflow_list`.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WorkflowDefinitionId")]
    pub(crate) definition_id: Option<WorkflowDefinitionId>,
    /// Only runs pinned to this version of that workflow. Send it only with `definition_id`.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WorkflowVersionId")]
    pub(crate) workflow_version_id: Option<WorkflowVersionId>,
    /// Only runs in one of these statuses.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "BoundedVec<WorkflowRunStatus, 1, {usize::MAX}>")]
    pub(crate) status: Option<BoundedVec<WorkflowRunStatus, 1, { usize::MAX }>>,
    /// Only runs started by one of these triggers, such as trigger.schedule or trigger.chat.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "BoundedVec<WorkflowTriggerKind, 1, {usize::MAX}>")]
    pub(crate) trigger_kind: Option<BoundedVec<WorkflowTriggerKind, 1, { usize::MAX }>>,
    /// Only runs started after this instant.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub(crate) started_after: Option<WireInstant>,
    /// Only runs started before this instant.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub(crate) started_before: Option<WireInstant>,
    /// The most runs to return.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "SafeInt<1>")]
    pub(crate) limit: Option<SafeInt<1>>,
    /// The cursor a previous call returned, to read the next page.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WorkflowRunListCursor")]
    pub(crate) cursor: Option<WorkflowRunListCursor>,
}

/// A run to read or post into this conversation.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowRunIdToolInput {
    /// The run's id, from `workflow_runs`.
    pub(crate) workflow_run_id: WorkflowRunId,
}

/// The payload of one execution, one page at a time.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowStepReadToolInput {
    /// The run's id, from `workflow_runs`.
    pub(crate) workflow_run_id: WorkflowRunId,
    /// The node's id, from `workflow_read`.
    pub(crate) node_id: WorkflowNodeId,
    /// Which attempt at the step, counted from 1.
    pub(crate) attempt: SafeInt<1>,
    /// Which execution of the node, counted from 0 and increasing through the run.
    pub(crate) execution_index: SafeInt<0>,
    /// Input is what it ran on, output what it produced, log its log.
    pub(crate) which: WorkflowStepPayloadKind,
    /// The most items to return.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "SafeInt<1>")]
    pub(crate) limit: Option<SafeInt<1>>,
    /// The `next_cursor` from the previous page.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WorkflowStepReadCursor")]
    pub(crate) cursor: Option<WorkflowStepReadCursor>,
}

/// A save over a known version of a workflow.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowUpdateToolInput {
    /// The workflow's id, from `workflow_list`.
    pub(crate) definition_id: WorkflowDefinitionId,
    /// The version number read before this change. Refused if a newer version exists.
    pub(crate) expected_version_number: SafeInt<1>,
    /// The document to save.
    #[garde(dive)]
    pub(crate) document: WorkflowDocument,
    /// On a restore, the older version the document repeats.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "SafeInt<1>")]
    pub(crate) restored_version_number: Option<SafeInt<1>>,
}

/// The switch controlling a workflow’s triggers.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowEnableToolInput {
    /// The workflow's id, from `workflow_list`.
    pub(crate) definition_id: WorkflowDefinitionId,
    /// true turns every trigger on, false turns them all off.
    pub(crate) enabled: bool,
}

/// A run to cancel.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowCancelToolInput {
    /// The run's id, from `workflow_runs`.
    pub(crate) workflow_run_id: WorkflowRunId,
    /// Why, in a sentence. It is recorded on the run. No step and no agent reads it.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WorkflowCancelReason")]
    #[garde(dive)]
    pub(crate) reason: Option<WorkflowCancelReason>,
}

/// A parked run to resume.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowResumeToolInput {
    /// The run's id, from `workflow_runs`.
    pub(crate) workflow_run_id: WorkflowRunId,
    /// Move the run to another version of its workflow. Omit to continue on its own version.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "WorkflowRepinToolInput")]
    pub(crate) version_repin: Option<WorkflowRepinToolInput>,
}

/// The version to use when resuming a run.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowRepinToolInput {
    /// The version id to move to, from `workflow_list` or `workflow_read`.
    pub(crate) target_workflow_version_id: WorkflowVersionId,
}

/// A partial run in the asking session.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowNodeExecuteToolInput {
    /// The workflow's name, at least one character.
    pub(crate) definition_name: NonEmptyText,
    /// The saved version number to run. Omitted, the latest.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "SafeInt<1>")]
    pub(crate) version: Option<SafeInt<1>>,
    /// The node's id, from `workflow_read`.
    pub(crate) node_id: WorkflowNodeId,
    /// node runs the node alone. fromHere runs it and every node before it.
    pub(crate) scope: WorkflowNodeExecuteScope,
    /// The project whose repository the run works in, named from `session_options`. Leave it out to run in this session’s folder.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "ProjectName")]
    pub(crate) project: Option<ProjectName>,
}
