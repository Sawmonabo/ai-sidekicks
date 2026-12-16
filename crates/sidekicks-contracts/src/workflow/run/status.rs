//! The statuses every workflow run method and event shares: the run's, each step's, and what a
//! waiting step waits on.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::typescript::{Definition, TypeScriptModule, ts_constants};

/// A run's status; no screen shows any other. `waiting` covers a run held by a person, a chain's
/// question or a spent provider account; it is never swept to `crashed` when the daemon starts and
/// never pruned, so a waiting run survives a restart. `stopped` is a run parked on a step the
/// daemon's stop cut, with no failure and no end instant, until it is resumed or canceled.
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
pub enum WorkflowRunStatus {
    /// Started, with no step run yet.
    New,
    /// A step is running.
    Running,
    /// Held by a person, a chain's question or a spent provider account.
    Waiting,
    /// Ended with every step done.
    Succeeded,
    /// Ended by a step's failure, or parked on a failed step with no end instant.
    Failed,
    /// Parked on a step that was running when the daemon stopped, with no failed park beside it
    /// and no end instant; its Resume runs that step again.
    Stopped,
    /// Ended by a cancel.
    Canceled,
    /// Ended at the restart after the daemon stopped with no step of it left to run, or with a
    /// version or log that no longer reads.
    Crashed,
}

/// The status of one step, meaning one execution of one node. `waiting` is a step held for a
/// person, a chain's question or a spent account; `waitingMemory` is a step the memory gate has
/// not started yet, which needs nobody. `canceled` is a step that was running or waiting when its
/// run ended failed or canceled, or a branch a first-to-arrive merge stopped. `stopped` is a step
/// that was running when the daemon stopped: it carries no error, is never retried by itself, its
/// node's `onError` does not apply, and its run's Resume runs it again.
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
pub enum WorkflowStepStatus {
    /// Not started.
    Pending,
    /// Running.
    Running,
    /// Held for a person, a chain's question or a spent account.
    Waiting,
    /// Held by the memory gate before it starts.
    WaitingMemory,
    /// Done.
    Succeeded,
    /// Failed.
    Failed,
    /// Cut by the daemon's stop while it ran, or waiting on a wait the restart could not take
    /// back; its run's Resume runs it again.
    Stopped,
    /// Passed over by its branch.
    Skipped,
    /// Ended by its run's end or by a first-to-arrive merge.
    Canceled,
}

/// What a waiting step waits on: a person's approval, form or chat reply, its chain's question, or
/// a spent provider account or a timer.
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
pub enum WorkflowWaitCause {
    /// A person's approval.
    Approval,
    /// A person's form.
    Form,
    /// A person's chat reply.
    Reply,
    /// A spent provider account.
    Account,
    /// The chain's question.
    Chain,
    /// A timer armed by a Wait step.
    Timer,
}

ts_constants! {
    /// Every run status, in the order a screen lists them.
    WORKFLOW_RUN_STATUSES = WorkflowRunStatus::VARIANTS;
    /// The statuses of a run that is still going: new, running or waiting.
    pub const GOING_RUN_STATUSES: [WorkflowRunStatus; 3] = [
        WorkflowRunStatus::New,
        WorkflowRunStatus::Running,
        WorkflowRunStatus::Waiting,
    ];
    /// Every step status.
    WORKFLOW_STEP_STATUSES = WorkflowStepStatus::VARIANTS;
    /// Every wait cause.
    WORKFLOW_WAIT_CAUSES = WorkflowWaitCause::VARIANTS;
}

/// The TypeScript module of the workflow statuses.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/run/status",
    doc: "The statuses every workflow run method and event shares: the run's, each step's, and \
          what a waiting step waits on.",
    definitions: &[
        Definition::read::<WorkflowRunStatus>(),
        Definition::read::<WorkflowStepStatus>(),
        Definition::read::<WorkflowWaitCause>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
