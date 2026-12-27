//! How a workflow run was started and by whom: the run mode, the trigger node's kind, the trigger
//! node that started it, the run's place in its chain, and the person, device, message or parent
//! run that started it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::agent::definition::AgentId;
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::workflow::definition::document::WorkflowNodeId;
use crate::workflow::run::id::WorkflowRunId;

ts_constants! {
    /// Every way a run is started.
    WORKFLOW_RUN_MODES = WorkflowRunMode::VARIANTS;
    /// Every trigger kind a run can be started by, in the order the runs table's filter lists
    /// them.
    WORKFLOW_TRIGGER_KINDS = WorkflowTriggerKind::VARIANTS;
}

/// How a run was started, which is a different question from who started it.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum WorkflowRunMode {
    /// From Run now.
    Manual,
    /// By a trigger firing.
    Trigger,
    /// By a webhook call.
    Webhook,
    /// From a chat.
    Chat,
    /// By an agent.
    Agent,
    /// As a retry of another run.
    Retry,
    /// By another workflow's Execute workflow step.
    SubWorkflow,
}

/// The kind of trigger node that started a run, which the runs table's trigger column and filter
/// read. A retry keeps its source run's kind; a mode cannot carry this, because `trigger` covers a
/// schedule, a file event, a session event and another workflow failing alike.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
pub enum WorkflowTriggerKind {
    /// Run manually.
    #[serde(rename = "trigger.manual")]
    Manual,
    /// On a schedule.
    #[serde(rename = "trigger.schedule")]
    Schedule,
    /// On a file change.
    #[serde(rename = "trigger.fileWatch")]
    FileWatch,
    /// On a webhook.
    #[serde(rename = "trigger.webhook")]
    Webhook,
    /// On a session event.
    #[serde(rename = "trigger.sessionEvent")]
    SessionEvent,
    /// From chat.
    #[serde(rename = "trigger.chat")]
    Chat,
    /// Called by a workflow.
    #[serde(rename = "trigger.subWorkflow")]
    SubWorkflow,
    /// When a workflow fails.
    #[serde(rename = "trigger.error")]
    Error,
}

/// What a schedule does when the service was down at the scheduled time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowMissedFirePolicy {
    /// Advance directly to the next regular occurrence.
    #[default]
    Skip,
    /// Deliver one overdue occurrence through the normal overlap policy.
    CatchUpOnce,
}

/// A missed schedule occurrence, independent of any overlapping run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowMissedFire {
    /// The first scheduled time missed during this outage.
    #[garde(dive)]
    pub scheduled_at: WireInstant,
    /// The schedule's decision when the service resumed.
    pub disposition: WorkflowMissedFirePolicy,
}

/// Which trigger node started a run, as its row's trigger record and its started event carry it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowRunTrigger {
    /// The trigger node's kind.
    pub kind: WorkflowTriggerKind,
    /// The trigger node.
    pub node_id: WorkflowNodeId,
    /// The missed time this fire catches up or the earlier time skipped before this fire.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowMissedFire")]
    #[garde(dive)]
    pub missed_fire: Option<WorkflowMissedFire>,
}

/// A run's place in its chain: it starts a chain of its own, or it joins the chain whose first run
/// is `chain_root_run_id`, through an error trigger when `is_from_error`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowRunChainPlace {
    /// The run is its chain's first run.
    Starts {},
    /// The run joins another run's chain.
    Joins {
        /// The chain's first run.
        chain_root_run_id: WorkflowRunId,
        /// Whether an error trigger started it.
        is_from_error: bool,
    },
}

/// Who or what started a run, as its row and its header name it. A person's start records the
/// device of the connection that made it, never a person; a chat start carries the message it came
/// from, so the run links back to that message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowStartedBy {
    /// A person, by the device of the connection that started the run.
    User {
        /// The device.
        device_id: DeviceId,
    },
    /// A schedule.
    Schedule {},
    /// A chat message.
    Chat {
        /// The session the message is in.
        session_id: SessionId,
        /// The message's place in the session's log.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "EventCursor")]
        message_anchor_cursor: Option<EventCursor>,
    },
    /// An agent.
    Agent {
        /// The agent.
        agent_id: AgentId,
    },
    /// A webhook call.
    Webhook {},
    /// A file event.
    FileEvent {},
    /// An event in a session.
    SessionEvent {
        /// The session whose log supplied the event.
        session_id: SessionId,
    },
    /// Another workflow's run.
    ParentWorkflow {
        /// The parent run.
        parent_workflow_run_id: WorkflowRunId,
    },
}

/// The TypeScript module of a run's start.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/run/trigger",
    doc: "How a workflow run was started and by whom: the run mode, the trigger node's kind, the \
          trigger node that started it, the run's place in its chain, and the person, device, \
          message or parent run that started it.",
    definitions: &[
        Definition::read::<WorkflowRunMode>(),
        Definition::read::<WorkflowTriggerKind>(),
        Definition::read::<WorkflowMissedFirePolicy>(),
        Definition::read::<WorkflowMissedFire>(),
        Definition::read::<WorkflowRunTrigger>(),
        Definition::read::<WorkflowRunChainPlace>(),
        Definition::read::<WorkflowStartedBy>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
