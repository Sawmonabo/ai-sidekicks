//! The workflows screens share `workflow.subscribe` for the hold on new runs and changes to
//! runs, steps, webhooks, schedules and definitions.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::workflow::definition::document::{WorkflowDefinitionId, WorkflowNodeId};
use crate::workflow::definition::methods::WorkflowDefinitionSummary;
use crate::workflow::run::id::WorkflowRunId;
use crate::workflow::run::list::WorkflowRunSummary;
use crate::workflow::run::step::record::WorkflowStep;

/// The `workflow.subscribe` input: one subscription for the whole runs list and the canvas
/// overlay, never one per row. Without `sessionId` it covers every run this daemon ran.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowSubscribeRequest {
    /// Follow only this session's runs and the shared scheduler hold. Omit for machine-wide
    /// workflow changes, including definitions, webhooks and schedules.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub session_id: Option<SessionId>,
    /// The workflow whose runs and schedule it follows; absent for every workflow.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowDefinitionId")]
    pub definition_id: Option<WorkflowDefinitionId>,
}

/// What happened to a schedule. `armed` and `disarmed` are its state, which a later frame replaces;
/// `fired` and `skipped` (a fire the overlap policy skipped, never a run) are events never folded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowScheduleChange {
    /// Armed.
    Armed,
    /// Disarmed.
    Disarmed,
    /// Fired, starting a run.
    Fired,
    /// Skipped by the overlap policy.
    Skipped,
}

/// One `workflow.subscribe` frame: the hold first, then state frames (`newRunHold`, `run`, `step`,
/// `definition`, `webhookChanged`, a schedule `armed` or `disarmed`), each its key's newest value.
/// A removal and a schedule `fired` or `skipped` are events, each sent and never folded into a
/// later one. There is no cursor and no dropped mark.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum WorkflowSubscribeNotification {
    /// The hold on starting new runs, and how many starts wait behind it.
    NewRunHold {
        /// Whether the hold is on.
        held: bool,
        /// How many starts wait behind it.
        waiting_start_count: SafeInt<0>,
    },
    /// A run's newest summary.
    Run {
        /// The run.
        #[garde(dive)]
        run: WorkflowRunSummary,
    },
    /// Runs deleted.
    RunsRemoved {
        /// The runs.
        workflow_run_ids: BoundedVec<WorkflowRunId, 1, { usize::MAX }>,
    },
    /// A step's newest record.
    Step {
        /// The step's run.
        workflow_run_id: WorkflowRunId,
        /// The step.
        #[garde(dive)]
        step: Box<WorkflowStep>,
    },
    /// A schedule armed, disarmed, fired or skipped.
    Schedule {
        /// The workflow.
        definition_id: WorkflowDefinitionId,
        /// The schedule's trigger node.
        node_id: WorkflowNodeId,
        /// What happened.
        event: WorkflowScheduleChange,
        /// The occurrence it happened for.
        #[garde(dive)]
        scheduled_at: WireInstant,
        /// The next fire, while the schedule stays armed.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WireInstant")]
        #[garde(dive)]
        next_fire_at: Option<WireInstant>,
    },
    /// Refresh the webhook inspector. Only feeds without a session filter receive this signal.
    WebhookChanged {
        /// Present for that workflow's activity, absent for a change of the shared listener.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowDefinitionId")]
        definition_id: Option<WorkflowDefinitionId>,
    },
    /// A workflow's newest summary.
    Definition {
        /// The workflow.
        #[garde(dive)]
        definition: WorkflowDefinitionSummary,
    },
    /// A workflow deleted.
    DefinitionRemoved {
        /// The workflow.
        definition_id: WorkflowDefinitionId,
    },
}

methods! {
    /// The `workflow.subscribe` method's table.
    pub const WORKFLOW_SUBSCRIPTION_METHOD_DESCRIPTORS = [
        /// Follows the runs, steps, webhooks, schedules and definitions on the workflow screens.
        /// The hold on starting new runs comes first.
        WorkflowSubscribe = subscription "workflow.subscribe" {
            mutating: false,
            params: WorkflowSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: WorkflowSubscribeNotification,
            refusals: [SessionNotFound, WorkflowDefinitionNotFound],
        },
    ];
}

/// The TypeScript module of `workflow.subscribe`.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/subscription",
    doc: "The workflows screens share `workflow.subscribe` for the hold on new runs and changes \
          to runs, steps, webhooks, schedules and definitions.",
    definitions: &[
        Definition::read::<WorkflowSubscribeRequest>(),
        Definition::read::<WorkflowScheduleChange>(),
        Definition::read::<WorkflowSubscribeNotification>(),
    ],
    constants: &[],
    method_tables: &[&WORKFLOW_SUBSCRIPTION_METHOD_DESCRIPTORS],
};
