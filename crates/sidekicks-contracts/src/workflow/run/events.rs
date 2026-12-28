//! The events a workflow run appends about the run as a whole: it started, joined a chain, was
//! gated, waited, began winding down on a cancel or a failure, failed, completed, was canceled,
//! resumed, kept or deleted, and its results were posted into a session.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::id::ProviderId;
use crate::repo::mount::RepoMountId;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::True;
use crate::wire::integer::SafeInt;
use crate::wire::record::Record;
use crate::wire::text::NonEmptyText;
use crate::workflow::definition::document::{
    WorkflowContentHash, WorkflowName, WorkflowNodeId, WorkflowVersionId,
};
use crate::workflow::definition::item::{WorkflowBinaryRef, WorkflowPinnedItem, WorkflowStepError};
use crate::workflow::run::control::{
    WorkflowCancelReason, WorkflowNodeExecuteScope, names_whole_repin,
};
use crate::workflow::run::id::WorkflowRunId;
use crate::workflow::run::snapshot::WorkflowRunEpoch;
use crate::workflow::run::status::WorkflowRunStatus;
use crate::workflow::run::step::events::{WorkflowReadiedStep, WorkflowReusedStep};
use crate::workflow::run::step::record::{WorkflowPayloadRef, WorkflowStepKey, workflow_step_key};
use crate::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowRunMode, WorkflowRunTrigger, WorkflowStartedBy,
};

/// Declares a run event's payload struct: the run it names (its session, its id, and the
/// definition and version it pins), then the payload's own members.
macro_rules! workflow_run_event {
    ($(#[$attribute:meta])+ pub struct $name:ident { $($members:tt)* }) => {
        $(#[$attribute])+
        pub struct $name {
            /// The session the run lives in.
            pub session_id: $crate::session::id::SessionId,
            /// The run.
            pub workflow_run_id: $crate::workflow::run::id::WorkflowRunId,
            /// The definition it came from.
            pub definition_id: $crate::workflow::definition::document::WorkflowDefinitionId,
            /// The version it pins.
            pub workflow_version_id: $crate::workflow::definition::document::WorkflowVersionId,
            $($members)*
        }
    };
}

pub(crate) use workflow_run_event;

/// The node a node run targets and what it covers, as its started event and its row name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowNodeRun {
    /// The target node.
    pub node_id: WorkflowNodeId,
    /// What the node run covers.
    pub scope: WorkflowNodeExecuteScope,
}

/// One earlier step a node run or a retry replays in place of running its node, as its start
/// stored it in the run's session: the node, the step whose data it carries, its input and output,
/// its output's item counts and, where that step recorded one, the hash of its pin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowStartedReusedStep {
    /// The node the step replays.
    pub node_id: WorkflowNodeId,
    /// The earlier step whose data it carries.
    #[garde(dive)]
    pub reused_from: WorkflowReusedStep,
    /// The earlier step's input.
    #[garde(dive)]
    pub input_ref: WorkflowPayloadRef,
    /// The earlier step's output.
    #[garde(dive)]
    pub output_ref: WorkflowPayloadRef,
    /// Assignments to replay in this run without writing the workflow's kept values again.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowPayloadRef")]
    #[garde(dive)]
    pub run_variables_ref: Option<WorkflowPayloadRef>,
    /// How many items each main output holds, in output order.
    pub output_item_counts: Vec<SafeInt<0>>,
    /// The hash of the pin the earlier step gave, where it gave one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowContentHash")]
    pub pin_hash: Option<WorkflowContentHash>,
}

workflow_run_event! {
    /// `workflow.run.started`: how the run was started and by whom, the trigger node that started
    /// it, its place in its chain, the node a node run targets, the run a retry retries, the pins
    /// it honors, inline or past the inline cap as a stored payload, the earlier steps it replays
    /// and the input its trigger step starts on, so the run row and its walk rebuild from events.
    /// `inputRef` is absent exactly on a node run or a retry that reuses its trigger's step, which
    /// writes no trigger row, `retriedWorkflowRunId` is present exactly on a retry, and `pinData`
    /// and `pinDataRef` are never both present.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[garde(custom(|payload: &Self, (): &()| validate_start(payload)))]
    #[schemars(extend(
        "anyOf" = [
            { "required": ["inputRef"], "properties": { "inputRef": true } },
            { "required": ["nodeRun"], "properties": { "nodeRun": true } },
            {
                "required": ["retriedWorkflowRunId"],
                "properties": { "retriedWorkflowRunId": true }
            },
        ],
        "if" = { "properties": { "mode": { "const": "retry" } }, "required": ["mode"] },
        "then" = {
            "properties": {
                "retriedWorkflowRunId": true,
                "retriedMode": { "not": { "const": "retry" } }
            },
            "required": ["retriedWorkflowRunId"]
        },
        "else" = { "properties": { "retriedWorkflowRunId": false, "retriedMode": false } },
        "not" = {
            "anyOf": [
                {
                    "properties": { "pinData": true, "pinDataRef": true },
                    "required": ["pinData", "pinDataRef"]
                },
                {
                    "properties": { "folderRunId": true, "chatMountId": true },
                    "required": ["folderRunId", "chatMountId"]
                }
            ]
        },
    ))]
    pub struct WorkflowRunStartedPayload {
        /// How it was started.
        pub mode: WorkflowRunMode,
        /// Who or what started it.
        pub started_by: WorkflowStartedBy,
        /// The exact execution that asked for this child run.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepKey")]
        #[garde(dive)]
        pub parent_step: Option<WorkflowStepKey>,
        /// The run whose private folder this run works in, absent for chat and repo folders.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowRunId")]
        pub folder_run_id: Option<WorkflowRunId>,
        /// The managed chat folder this run keeps if its session converts to a project.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RepoMountId")]
        pub chat_mount_id: Option<RepoMountId>,
        /// The trigger node that started it.
        #[garde(dive)]
        pub trigger: WorkflowRunTrigger,
        /// Its place in its chain.
        pub chain: WorkflowRunChainPlace,
        /// The provider the run's command steps use; absent when the workflow names none.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderId")]
        pub provider: Option<ProviderId>,
        /// The resolved background-browser setting, retained for the lifetime of the run.
        pub sandbox_background_browser: bool,
        /// The node a node run targets; absent on a whole run.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowNodeRun")]
        pub node_run: Option<WorkflowNodeRun>,
        /// The run a retry retries; present exactly on a retry.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowRunId")]
        pub retried_workflow_run_id: Option<WorkflowRunId>,
        /// How the first run in this retry chain started. A missing origin never grants a
        /// retry permission to post results into a conversation.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowRunMode")]
        pub retried_mode: Option<WorkflowRunMode>,
        /// The test data pinned onto its nodes by node id as the run started, which it gives in
        /// place of running them for its whole life; absent where it honors no pin.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Record<String, Vec<WorkflowPinnedItem>>")]
        pub pin_data: Option<Record<String, Vec<WorkflowPinnedItem>>>,
        /// The pins `pinData` would hold, stored as one payload where their JSON passes the
        /// inline cap: an artifact holding that record, its item count the nodes it pins; absent
        /// where `pinData` holds them or the run honors no pin.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowPayloadRef")]
        #[garde(dive)]
        pub pin_data_ref: Option<WorkflowPayloadRef>,
        /// The earlier steps a node run or a retry replays in place of running their nodes, each
        /// node's in its earlier run's execution order; absent on a run that replays none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[garde(dive)]
        pub reused_steps: Vec<WorkflowStartedReusedStep>,
        /// The input its trigger step starts on; absent on a node run or a retry that reuses its
        /// trigger's step.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowPayloadRef")]
        #[garde(dive)]
        pub input_ref: Option<WorkflowPayloadRef>,
    }
}

/// Checks the folder owner, pin storage, trigger input and retry references together.
fn validate_start(payload: &WorkflowRunStartedPayload) -> garde::Result {
    if payload.folder_run_id.is_some() && payload.chat_mount_id.is_some() {
        return Err(garde::Error::new(
            "a run cannot use both a private folder and a managed chat folder",
        ));
    }
    if payload.pin_data.is_some() && payload.pin_data_ref.is_some() {
        return Err(garde::Error::new(
            "a run's start carries its pins inline or as a stored payload, never both",
        ));
    }
    let is_retry = payload.mode == WorkflowRunMode::Retry;
    if is_retry != payload.retried_workflow_run_id.is_some() {
        return Err(garde::Error::new(
            "a retry's start names the run it retries, and no other run's start names one",
        ));
    }
    if let Some(mode) = payload.retried_mode
        && (!is_retry || mode == WorkflowRunMode::Retry)
    {
        return Err(garde::Error::new(
            "only a retry can record the original run's non-retry mode",
        ));
    }
    if payload.input_ref.is_some() || payload.node_run.is_some() || is_retry {
        Ok(())
    } else {
        Err(garde::Error::new(
            "a run's start names its trigger's input unless a node run or a retry reuses its \
             trigger's step",
        ))
    }
}

workflow_run_event! {
    /// `workflow.run.canceled`, written with the status in one step, so rebuilding the run from the
    /// log cannot bring a canceled run back. `reason` is the person's, when one was given; a
    /// chain's `Stop them all` cancels with none. `error` is the run's error the cancel stored,
    /// carrying the reason as its message.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowRunCanceledPayload {
        /// The person's reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowCancelReason")]
        #[garde(dive)]
        pub reason: Option<WorkflowCancelReason>,
        /// The run's error, where the cancel stored one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepError")]
        #[garde(dive)]
        pub error: Option<WorkflowStepError>,
    }
}

workflow_run_event! {
    /// `workflow.run.canceling`: a person's cancel of the run was taken and its steps wind down,
    /// written in the write that takes it, before any step has settled, so a restart finishes the
    /// cancel; `reason` and `error` are the ones its `workflow.run.canceled` repeats.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowRunCancelingPayload {
        /// The person's reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowCancelReason")]
        #[garde(dive)]
        pub reason: Option<WorkflowCancelReason>,
        /// The run's error, where the cancel stores one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepError")]
        #[garde(dive)]
        pub error: Option<WorkflowStepError>,
    }
}

workflow_run_event! {
    /// `workflow.run.crashed`: the daemon stopped while the run went on, and its next start's sweep
    /// found nothing of it left to run, or a version or log that no longer reads: a run whose
    /// version holds a kind this daemon lacks, or a state the restart cannot decide. Written with
    /// the status in one step, so a rebuild ends it too. `error` says why, where the sweep knows.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowRunCrashedPayload {
        /// Why the sweep ended it, where it knows.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepError")]
        #[garde(dive)]
        pub error: Option<WorkflowStepError>,
    }
}

workflow_run_event! {
    /// `workflow.run.deleted`, written with the delete of the run's rows in one step, so rebuilding
    /// the runs from the log leaves out a run the person deleted, whose earlier events the log
    /// keeps.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowRunDeletedPayload {}
}

workflow_run_event! {
    /// `workflow.run.keepChanged`, written with the run's Keep mark in one step, so rebuilding the
    /// runs from the log keeps the mark the person left.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowRunKeepChangedPayload {
        /// Whether the run is kept now.
        pub kept: bool,
    }
}

/// `workflow.chain.runJoined`: a run joined the chain whose first run is `chainRootRunId` and was
/// counted on that first run's row. It is appended in the first run's session, in the joining
/// run's start write, so rebuilding that session's runs counts every run the chain started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowChainRunJoinedPayload {
    /// The session of the chain's first run, whose log keeps the count.
    pub session_id: SessionId,
    /// The chain's first run.
    pub chain_root_run_id: WorkflowRunId,
    /// The run that joined.
    pub workflow_run_id: WorkflowRunId,
}

workflow_run_event! {
    /// `workflow.gate.reached`: the run reached a gate that must be answered before it goes on.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowGateReachedPayload {}
}

/// Whether a failed run is parked, waiting for a person to resume it, or ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowRunFailedOutcome {
    /// A step failed under `onError: stop`: the run holds where it stopped, with no end instant,
    /// until it is resumed, canceled or deleted.
    Parked,
    /// The run ended on its failure, with its end instant, and takes no resume.
    Ended,
}

workflow_step_key! {
    position
    /// The step whose failure ended a run, by its node, its attempt and which execution of the
    /// node; the run is the event's own.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowRunEndingStep {}
}

workflow_run_event! {
    /// `workflow.run.failing`: a failure decided the run's end, a step's failure routed to its end
    /// or the run cap, and its other steps wind down; written in the write that decides it, so a
    /// restart ends the run on the same step and error, which its `workflow.run.failed` repeats.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowRunFailingPayload {
        /// The step the run's ending sits on.
        pub ending_step: WorkflowRunEndingStep,
        /// The run's error.
        #[garde(dive)]
        pub error: WorkflowStepError,
    }
}

workflow_run_event! {
    /// `workflow.run.failed`: the run failed on a step and either parked or ended. A parked run
    /// leaves the cause to that step's own event; an ended run names the step its ending sits on
    /// and the run's error, which a run cap makes the cap's own.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[garde(custom(|payload: &Self, (): &()| names_its_ending_only_when_ended(payload)))]
    #[schemars(extend(
        "if" = { "properties": { "outcome": { "const": "ended" } }, "required": ["outcome"] },
        "then" = {
            "properties": { "endingStep": true, "error": true },
            "required": ["endingStep", "error"]
        },
        "else" = {
            "not": { "anyOf": [{ "required": ["endingStep"] }, { "required": ["error"] }] }
        },
    ))]
    pub struct WorkflowRunFailedPayload {
        /// Whether the run parked or ended.
        pub outcome: WorkflowRunFailedOutcome,
        /// The step the run's ending sits on; present exactly when the run ended.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowRunEndingStep")]
        pub ending_step: Option<WorkflowRunEndingStep>,
        /// The run's error; present exactly when the run ended.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepError")]
        #[garde(dive)]
        pub error: Option<WorkflowStepError>,
    }
}

/// Refuses a failed run's payload that names an ending step or an error unless the run ended, or
/// that leaves either out when it did.
fn names_its_ending_only_when_ended(payload: &WorkflowRunFailedPayload) -> garde::Result {
    let is_ended = payload.outcome == WorkflowRunFailedOutcome::Ended;
    if payload.ending_step.is_some() == is_ended && payload.error.is_some() == is_ended {
        Ok(())
    } else {
        Err(garde::Error::new(
            "an ended run names its ending step and its error, and a parked run neither",
        ))
    }
}

workflow_run_event! {
    /// `workflow.run.stopped`: the run parked on a step the daemon's stop cut, with no failed step
    /// beside it; it holds with no end instant until it is resumed, canceled or deleted, and the
    /// stopped step's own `workflow.step.stopped` names it.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowRunStoppedPayload {}
}

workflow_run_event! {
    /// `workflow.run.completed`: the run reached its last steps and succeeded.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowRunCompletedPayload {}
}

workflow_run_event! {
    /// `workflow.run.waiting`: the run started waiting, on a person, on its chain's question or on
    /// a spent provider account; the waiting step's own `workflow.phase.suspended` says which.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowRunWaitingPayload {}
}

workflow_step_key! {
    position
    /// One step a resumed run picks up, by its node, its attempt and which execution of the node;
    /// the run is the event's own.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowResumedStep {}
}

/// Where a resumed run picks up, so a reader rebuilds it without replaying the run's whole history:
/// the steps going on and the approval steps still waiting for an answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowResumptionPoint {
    /// The steps going on.
    pub active_steps: Vec<WorkflowResumedStep>,
    /// The approval steps still waiting for an answer.
    pub pending_gates: Vec<WorkflowNodeId>,
}

workflow_run_event! {
    /// `workflow.run.resumed`: a person or an armed schedule resumed a waiting or failed run, with
    /// where it picks up and, only on an accepted re-pin, the version it left and the one it
    /// joined, both or neither, with the steps the joined version keeps.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[garde(custom(|payload: &Self, (): &()| names_whole_repin(
        payload.repinned_from_workflow_version_id.as_ref(),
        payload.repinned_to_workflow_version_id.as_ref(),
    )))]
    #[schemars(extend("type" = "object", "dependentRequired" = {
        "repinnedFromWorkflowVersionId": ["repinnedToWorkflowVersionId"],
        "repinnedToWorkflowVersionId": ["repinnedFromWorkflowVersionId"],
    }))]
    pub struct WorkflowRunResumedPayload {
        /// The run's execution from this resume on: the next one where the resume runs steps
        /// again, the one under way otherwise.
        pub epoch: WorkflowRunEpoch,
        /// Where it picks up.
        pub resumption_point: WorkflowResumptionPoint,
        /// The version the run left, on an accepted re-pin.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowVersionId")]
        pub repinned_from_workflow_version_id: Option<WorkflowVersionId>,
        /// The version the run joined, on an accepted re-pin.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowVersionId")]
        pub repinned_to_workflow_version_id: Option<WorkflowVersionId>,
        /// On an accepted re-pin, the run's settled steps the joined version keeps, whose outputs
        /// its walk replays, in execution order; absent otherwise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub kept_steps: Vec<WorkflowResumedStep>,
        /// The steps this event's write readied, each with what its `pending` row stores; empty
        /// where it readied none.
        #[garde(dive)]
        pub readied: Vec<WorkflowReadiedStep>,
    }
}

/// `workflow.results.posted`: a finished run's results landed as the results row in `sessionId`,
/// the session that asked. It follows the run's final status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowResultsPostedPayload {
    /// The session that asked.
    pub session_id: SessionId,
    /// The run.
    pub workflow_run_id: WorkflowRunId,
    /// Name from the version the run used, kept even if the run is deleted.
    pub name: WorkflowName,
    /// The outcome at the end of the run.
    pub status: WorkflowRunStatus,
    /// Elapsed time from start to finish in milliseconds.
    pub duration_ms: SafeInt<0>,
    /// Whether this completes a run in the conversation that asked for it.
    pub automatic: bool,
    /// A copied result carries its files without a local workflow run to open.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub historical: Option<True>,
    /// Files saved by the run for the person, in creation order.
    pub files: Vec<WorkflowBinaryRef>,
    /// The run's summary, falling back to the cause of a failure.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub summary: Option<NonEmptyText>,
}

/// The TypeScript module of the run events.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/run/events",
    doc: "The events a workflow run appends about the run as a whole: it started, joined a chain, \
          was gated, waited, began winding down on a cancel or a failure, failed, parked on a step \
          the daemon's stop cut, completed, was canceled, resumed, kept or deleted, and its \
          results were posted into a session.",
    definitions: &[
        Definition::read::<WorkflowNodeRun>(),
        Definition::read::<WorkflowStartedReusedStep>(),
        Definition::read::<WorkflowRunStartedPayload>(),
        Definition::read::<WorkflowRunCancelingPayload>(),
        Definition::read::<WorkflowRunCanceledPayload>(),
        Definition::read::<WorkflowRunCrashedPayload>(),
        Definition::read::<WorkflowRunDeletedPayload>(),
        Definition::read::<WorkflowRunKeepChangedPayload>(),
        Definition::read::<WorkflowChainRunJoinedPayload>(),
        Definition::read::<WorkflowGateReachedPayload>(),
        Definition::read::<WorkflowRunFailedOutcome>(),
        Definition::read::<WorkflowRunEndingStep>(),
        Definition::read::<WorkflowRunFailingPayload>(),
        Definition::read::<WorkflowRunFailedPayload>(),
        Definition::read::<WorkflowRunStoppedPayload>(),
        Definition::read::<WorkflowRunCompletedPayload>(),
        Definition::read::<WorkflowRunWaitingPayload>(),
        Definition::read::<WorkflowResumedStep>(),
        Definition::read::<WorkflowResumptionPoint>(),
        Definition::read::<WorkflowRunResumedPayload>(),
        Definition::read::<WorkflowResultsPostedPayload>(),
    ],
    constants: &[],
    method_tables: &[],
};

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::WorkflowRunStartedPayload;

    /// A run's start names its trigger's input unless it is a node run or a retry, which may reuse
    /// its trigger's step, and a retry's start, and only a retry's, names the run it retries.
    /// Mutations: drop the garde check on `WorkflowRunStartedPayload`, which lets the start naming
    /// neither through; drop its retried-run comparison, which lets a manual start naming a
    /// retried run and a retry naming none through; drop `is_retry` from the input check, which
    /// refuses the retry reusing its trigger.
    #[rstest]
    #[case::whole_run("manual", true, false, false, true)]
    #[case::node_run_reusing_its_trigger("manual", false, true, false, true)]
    #[case::neither("manual", false, false, false, false)]
    #[case::retry_reusing_its_trigger("retry", false, false, true, true)]
    #[case::retry_naming_no_retried_run("retry", true, false, false, false)]
    #[case::manual_naming_a_retried_run("manual", true, false, true, false)]
    fn a_runs_start_leaves_its_input_out_only_on_a_node_run_or_a_retry(
        #[case] mode: &str,
        #[case] has_input: bool,
        #[case] is_node_run: bool,
        #[case] names_retried_run: bool,
        #[case] is_accepted: bool,
    ) {
        let mut wire = json!({
            "sessionId": "018f0000-0000-7000-8000-000000000001",
            "workflowRunId": "018f0000-0000-7000-8000-000000000004",
            "definitionId": "018f0000-0000-7000-8000-000000000005",
            "workflowVersionId": "018f0000-0000-7000-8000-000000000006",
            "mode": mode,
            "sandboxBackgroundBrowser": false,
            "startedBy": {"kind": "schedule"},
            "trigger": {"kind": "trigger.manual", "nodeId": "start"},
            "chain": {"kind": "starts"},
        });
        if let Some(members) = wire.as_object_mut() {
            if has_input {
                members.insert("inputRef".into(), json!({"kind": "inline", "items": []}));
            }
            if is_node_run {
                members.insert(
                    "nodeRun".into(),
                    json!({"nodeId": "ask", "scope": "fromHere"}),
                );
            }
            if names_retried_run {
                members.insert(
                    "retriedWorkflowRunId".into(),
                    json!("018f0000-0000-7000-8000-000000000007"),
                );
            }
        }
        let payload =
            serde_json::from_value::<WorkflowRunStartedPayload>(wire).expect("the payload reads");
        assert_eq!(garde::Validate::validate(&payload).is_ok(), is_accepted);
    }
}
