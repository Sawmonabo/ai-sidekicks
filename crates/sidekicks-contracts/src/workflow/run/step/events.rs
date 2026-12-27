//! The step events a workflow run appends: a step started, finished, failed, skipped or canceled, a
//! phase admitted, started, progressed, canceling, retried, suspended, resumed, completed, failed
//! or held for memory, a join's siblings canceled, and a gate resolved, each naming its step by the
//! step record's key.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::approval::ApprovalDecision;
use crate::repo::git_reads::GitObjectId;
use crate::session::controls::methods::PermissionLevel;
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::text::{ComposedText, NonEmptyText};
use crate::workflow::definition::document::{
    WorkflowContentHash, WorkflowNodeId, WorkflowNotifyNotice, WorkflowVersionId,
};
use crate::workflow::definition::item::WorkflowStepError;
use crate::workflow::run::events::workflow_run_event;
use crate::workflow::run::gate_resolution::WorkflowGateResolutionId;
use crate::workflow::run::step::record::{
    WorkflowCost, WorkflowPayloadRef, WorkflowStepKey, WorkflowStepProcessExit, WorkflowStepSource,
    workflow_step_key,
};

use self::suspended::WorkflowPhaseSuspendedPayload;

pub mod suspended;

ts_constants! {
    /// Every reason a step is skipped.
    WORKFLOW_STEP_SKIP_REASONS = WorkflowStepSkipReason::VARIANTS;
}

/// Declares a step event's payload struct: the step it names, by its session and the members its
/// step record is keyed by, so an event and its step share one identity; then its own members.
macro_rules! workflow_step_event {
    ($(#[$attribute:meta])+ pub struct $name:ident { $($members:tt)* }) => {
        workflow_step_key! {
            $(#[$attribute])+
            pub struct $name {
                /// The session the run lives in.
                pub session_id: SessionId,
                $($members)*
            }
        }
    };
}

workflow_step_key! {
    position
    /// A step the event's write readied, by its node, its attempt and which execution of the node,
    /// with what its `pending` row stores, so a rebuild writes the same row; the run is the
    /// event's own.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowReadiedStep {
        /// The feed of each main input slot in slot order, `null` for a slot nothing fed.
        pub sources: Vec<Option<WorkflowStepSource>>,
        /// The input.
        #[garde(dive)]
        pub input_ref: WorkflowPayloadRef,
    }
}

workflow_step_event! {
    /// `workflow.step.canceled`: a step that was running or waiting when its run ended failed or
    /// canceled, or a branch a first-to-arrive merge canceled once another branch arrived.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowStepCanceledPayload {
        /// Why it was canceled: `siblingFailure`, `siblingStopped`, `runCanceled` or
        /// `mergeFirstToArrive`; `null` where no cause is recorded, as for a retry's attempt a
        /// stopping run never started.
        #[serde(deserialize_with = "crate::wire::nullable")]
        #[schemars(with = "crate::wire::NullableSchema<WorkflowPhaseCancellationReason>")]
        pub cancellation_reason: Option<WorkflowPhaseCancellationReason>,
        /// The steps this event's write readied, each with what its `pending` row stores; empty
        /// where it readied none.
        #[garde(dive)]
        pub readied: Vec<WorkflowReadiedStep>,
    }
}

workflow_step_event! {
    /// `workflow.step.stopped`: a step that was running when the daemon stopped, or waiting on a
    /// wait the restart could not take back, settled by the next start's sweep with no error and
    /// no log; its run parks and its Resume runs it again.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowStepStoppedPayload {}
}

workflow_step_event! {
    /// `workflow.step.started`: the input the step ran on, for an agent step whose account could
    /// not run the run's permission level the level it ran at instead, and for a step that gave
    /// its node's pinned items the hash of that pin.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowStepStartedPayload {
        /// The input.
        #[garde(dive)]
        pub input_ref: WorkflowPayloadRef,
        /// Present on an agent step whose account could not run the run's level: the level it ran
        /// at instead.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "PermissionLevel")]
        pub permission_level: Option<PermissionLevel>,
        /// Present on a step that gave its node's pinned items in place of running: the content
        /// hash of that pin, which tells a later run whether the pin changed.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowContentHash")]
        pub pin_hash: Option<WorkflowContentHash>,
    }
}

/// What an output step publishes in the same write that completes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum WorkflowStepPublication {
    /// One informational entry for this execution of Notify.
    Notify {
        /// The title and optional body as displayed together.
        notice: WorkflowNotifyNotice,
    },
    /// Replaces the run's summary.
    Summary {
        /// The summary line.
        text: NonEmptyText,
    },
}

workflow_step_event! {
    /// `workflow.step.completed`: the output, log and run variables the step produced, and its
    /// cost if billed.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowStepCompletedPayload {
        /// The output.
        #[garde(dive)]
        pub output_ref: WorkflowPayloadRef,
        /// The log.
        #[garde(dive)]
        pub log_ref: WorkflowPayloadRef,
        /// The receipt at completion. Later prices appear on the step read.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowCost")]
        pub cost: Option<WorkflowCost>,
        /// How many items each main output holds, in output order, the error output last where
        /// the node has one: the boundaries of the output lists `outputRef` stores joined.
        pub output_item_counts: Vec<SafeInt<0>>,
        /// The run variables the step set, one item each, which the run's later steps read;
        /// absent where it set none.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowPayloadRef")]
        #[garde(dive)]
        pub run_variables_ref: Option<WorkflowPayloadRef>,
        /// The evaluated, scrubbed message, when this completion publishes one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepPublication")]
        pub publication: Option<WorkflowStepPublication>,
        /// Non-fatal observations the step records with its output.
        #[serde(default,skip_serializing_if="Option::is_none",deserialize_with="crate::wire::present")]
        #[schemars(with="Vec<ComposedText>")]
        pub advisories:Option<Vec<ComposedText>>,
        /// The steps this event's write readied, each with what its `pending` row stores; empty
        /// where it readied none.
        #[garde(dive)]
        pub readied: Vec<WorkflowReadiedStep>,
    }
}

/// The output a failed step passed on where its node's `onError` passed its input on: one member
/// holding the ref and its counts, so neither is written without the other.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowPassedOnOutput {
    /// The output.
    #[garde(dive)]
    pub output_ref: WorkflowPayloadRef,
    /// How many items each main output holds, in output order: the boundaries of the output
    /// lists `outputRef` stores joined.
    pub output_item_counts: Vec<SafeInt<0>>,
}

workflow_step_event! {
    /// `workflow.step.failed`: the error, its failure code if one names it, the failed item, the
    /// words a person typed with the Decline that failed it, the step's log, and the output it
    /// passed on where its node's `onError` passed its input on.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowStepFailedPayload {
        /// The error.
        #[garde(dive)]
        pub error: WorkflowStepError,
        /// The item that failed, by its index.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<0>")]
        pub failed_item_index: Option<SafeInt<0>>,
        /// Present where the person's Decline on the command step's own approval card failed it
        /// and they typed words on its `why not` line: those words.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "NonEmptyText")]
        pub decline_reason: Option<NonEmptyText>,
        /// When the person declined this action, with or without a reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "crate::wire::instant::WireInstant")]
        pub declined_at: Option<crate::wire::instant::WireInstant>,
        /// The exit of a process that failed on its own, with its scrubbed output tail.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepProcessExit")]
        pub process_exit: Option<WorkflowStepProcessExit>,
        /// The log.
        #[garde(dive)]
        pub log_ref: WorkflowPayloadRef,
        /// Present only where the node's `onError` passed its input on: that output and its
        /// counts.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowPassedOnOutput")]
        #[garde(dive)]
        pub passed_on: Option<WorkflowPassedOnOutput>,
        /// The steps this event's write readied, each with what its `pending` row stores; empty
        /// where it readied none.
        #[garde(dive)]
        pub readied: Vec<WorkflowReadiedStep>,
    }
}

/// Why a step was canceled rather than failing on its own work: a sibling branch's failure ended
/// the run, a person canceled the run, or a `firstToArrive` merge took another branch's input.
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
pub enum WorkflowPhaseCancellationReason {
    /// A sibling branch failed and ended the run.
    SiblingFailure,
    /// A sibling step the daemon's stop cut parked the run; nothing failed, and the run's Resume
    /// runs the step again.
    SiblingStopped,
    /// A person canceled the run.
    RunCanceled,
    /// A `firstToArrive` merge took another branch's input first; the run goes on, and the step's
    /// branch passed nothing on.
    MergeFirstToArrive,
}

workflow_step_event! {
    /// `workflow.phase.failed`: a phase failed, on its own work or because a sibling branch's
    /// failure ended the run or a person canceled the run, and so canceled it.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseFailedPayload {
        /// `siblingFailure` where a sibling branch's failure canceled the phase, `runCanceled`
        /// where a person's cancel of the run did; `null` where the phase failed on its own work.
        /// Never `mergeFirstToArrive`: a merge's cancel fails no phase.
        #[serde(deserialize_with = "crate::wire::nullable")]
        #[schemars(with = "crate::wire::NullableSchema<WorkflowPhaseCancellationReason>")]
        pub cancellation_reason: Option<WorkflowPhaseCancellationReason>,
    }
}

workflow_step_event! {
    /// `workflow.phase.waitingOnMemory`: the memory gate holds the step before it starts, written
    /// on entry to the hold and every 30 seconds while it lasts; the gate weighs memory alone, so
    /// the payload names nothing else.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseWaitingOnMemoryPayload {
        /// The envelope sequence the hold began at, which ties each repeat back to one hold.
        pub waiting_since_seq: SafeInt<0>,
    }
}

workflow_step_event! {
    /// `workflow.phase.admitted`: the memory gate admitted the step, which may start.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseAdmittedPayload {}
}

workflow_step_event! {
    /// `workflow.phase.started`: an admitted phase began.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseStartedPayload {}
}

workflow_step_event! {
    /// `workflow.phase.progressed`: a phase reported progress, at its phase type's own cadence.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseProgressedPayload {}
}

workflow_step_key! {
    position
    /// The step whose turn decided a wave of canceled branches, by its node, its attempt and which
    /// execution of the node: a merge's first to arrive, the failure that stopped the run, or the
    /// earliest running step a person's cancel stopped; the run is the event's own.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowWaveDecidingStep {}
}

workflow_step_event! {
    /// `workflow.phase.canceling`: a phase was asked to stop and is winding down, as one member of
    /// the wave its deciding step's turn canceled, so a restart settles the wave as it was decided.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseCancelingPayload {
        /// The step whose turn decided the wave, which its `branchesCanceled` names.
        pub deciding_step: WorkflowWaveDecidingStep,
        /// Why the wave was canceled, which each member's `workflow.step.canceled` records.
        pub cancellation_reason: WorkflowPhaseCancellationReason,
    }
}

workflow_step_event! {
    /// `workflow.phase.retried`: a failed phase was retried; the step named is the new attempt.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    pub struct WorkflowPhaseRetriedPayload {
        /// The steps this event's write readied, each with what its `pending` row stores; empty
        /// where it readied none.
        #[garde(dive)]
        pub readied: Vec<WorkflowReadiedStep>,
    }
}

workflow_step_event! {
    /// `workflow.phase.resumed`: a waiting step resumed.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseResumedPayload {}
}

workflow_step_event! {
    /// `workflow.phase.completed`: a phase finished, and its gate may be answered.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowPhaseCompletedPayload {}
}

workflow_step_event! {
    /// `workflow.parallelJoin.branchesCanceled`: one wave of running sibling branches was canceled
    /// at the join, because the run ended failed or canceled or a first-to-arrive merge took its
    /// first input; each sibling's own `workflow.step.canceled` follows.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowParallelJoinBranchesCanceledPayload {
        /// The checkout after the final branch stopped. Absent without a checkout or on a fault.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitObjectId")]
        pub tree: Option<GitObjectId>,
    }
}

/// Why a step was skipped: its input carried no items, its node is disabled, or a partial run
/// reused an earlier step's data in its place.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowStepSkipReason {
    /// Its input carried no items.
    NoItems,
    /// Its node is disabled.
    Disabled,
    /// A partial run reused the data of an earlier step of its node.
    Reused,
}

/// The step whose data a reused skip carries, and the version that step's run executed, which
/// computed that data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowReusedStep {
    /// The step that computed the data, in an earlier run.
    #[garde(dive)]
    pub step: WorkflowStepKey,
    /// The version that step's run executed.
    pub workflow_version_id: WorkflowVersionId,
}

workflow_step_event! {
    /// `workflow.step.skipped`: why the step was skipped, what fed it, the input it skipped and
    /// the output it passed on; a reused skip also names the step whose data it carries and, where
    /// that step recorded one, the hash of its pin.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[garde(custom(names_its_reused_step_only_when_reused))]
    #[schemars(extend(
        "if" = { "properties": { "reason": { "const": "reused" } }, "required": ["reason"] },
        "then" = { "properties": { "reusedFrom": true }, "required": ["reusedFrom"] },
        "else" = { "not": { "required": ["reusedFrom"] } },
        "dependentRequired" = { "pinHash": ["reusedFrom"], "runVariablesRef": ["reusedFrom"] },
    ))]
    pub struct WorkflowStepSkippedPayload {
        /// Why.
        pub reason: WorkflowStepSkipReason,
        /// The feed of each main input slot in slot order, `null` for a slot nothing fed.
        pub sources: Vec<Option<WorkflowStepSource>>,
        /// The input.
        #[garde(dive)]
        pub input_ref: WorkflowPayloadRef,
        /// The output it passed on.
        #[garde(dive)]
        pub output_ref: WorkflowPayloadRef,
        /// How many items each main output carries on, in output order: the boundaries of the
        /// output lists `outputRef` stores joined.
        pub output_item_counts: Vec<SafeInt<0>>,
        /// The steps this event's write readied, each with what its `pending` row stores; empty
        /// where it readied none.
        #[garde(dive)]
        pub readied: Vec<WorkflowReadiedStep>,
        /// Present exactly on a reused skip: the step of the same node, in another run, whose data
        /// it carries.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowReusedStep")]
        #[garde(dive)]
        pub reused_from: Option<WorkflowReusedStep>,
        /// The assignments this run replayed from the reused step, where it set any.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowPayloadRef")]
        #[garde(dive)]
        pub run_variables_ref: Option<WorkflowPayloadRef>,
        /// Present only on a reused skip whose source step recorded one: the hash of the pin that
        /// step ran on.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowContentHash")]
        pub pin_hash: Option<WorkflowContentHash>,
    }
}

/// Refuses a skip that names a reused step unless it is a reused skip, a reused skip naming none,
/// one naming a step of another node or of its own run, and reused data with no reused step.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "garde passes a check's context by reference"
)]
fn names_its_reused_step_only_when_reused(
    payload: &WorkflowStepSkippedPayload,
    (): &(),
) -> garde::Result {
    let is_reused = payload.reason == WorkflowStepSkipReason::Reused;
    let Some(source) = &payload.reused_from else {
        return if is_reused {
            Err(garde::Error::new("a reused skip names the step it reused"))
        } else if payload.pin_hash.is_some() {
            Err(garde::Error::new("only a reused skip carries a pin hash"))
        } else if payload.run_variables_ref.is_some() {
            Err(garde::Error::new(
                "only a reused skip carries run variables",
            ))
        } else {
            Ok(())
        };
    };
    if !is_reused {
        Err(garde::Error::new(
            "only a reused skip names a step it reused",
        ))
    } else if source.step.node_id != payload.node_id {
        Err(garde::Error::new(
            "a reused skip reuses a step of its own node",
        ))
    } else if source.step.workflow_run_id == payload.workflow_run_id {
        Err(garde::Error::new(
            "a reused skip reuses a step of another run, never its own",
        ))
    } else {
        Ok(())
    }
}

workflow_run_event! {
    /// `workflow.gate.resolved`: the answer, written with the approval record's entry in one step.
    /// `nodeId` names the approval step; a chain's question names none. `deviceId` is the device
    /// that answered.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct WorkflowGateResolvedPayload {
        /// The approval step answered; absent for a chain's question.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowNodeId")]
        pub node_id: Option<WorkflowNodeId>,
        /// The answer.
        pub outcome: ApprovalDecision,
        /// The answer's row in the gate resolutions.
        pub gate_resolution_id: WorkflowGateResolutionId,
        /// The device that answered.
        pub device_id: DeviceId,
    }
}

/// The TypeScript module of the step events.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/run/step/events",
    doc: "The step events a workflow run appends: a step started, finished, failed, skipped, \
          canceled or stopped by the daemon's stop, a phase admitted, started, progressed, \
          canceling, retried, suspended, resumed, completed, failed or held for memory, a join's \
          siblings canceled, and a gate resolved, each naming its step by the step record's key.",
    definitions: &[
        Definition::read::<WorkflowReadiedStep>(),
        Definition::read::<WorkflowStepCanceledPayload>(),
        Definition::read::<WorkflowStepStoppedPayload>(),
        Definition::read::<WorkflowStepStartedPayload>(),
        Definition::read::<WorkflowStepPublication>(),
        Definition::read::<WorkflowStepCompletedPayload>(),
        Definition::read::<WorkflowPassedOnOutput>(),
        Definition::read::<WorkflowStepFailedPayload>(),
        Definition::read::<WorkflowPhaseSuspendedPayload>(),
        Definition::read::<WorkflowPhaseCancellationReason>(),
        Definition::read::<WorkflowPhaseFailedPayload>(),
        Definition::read::<WorkflowPhaseWaitingOnMemoryPayload>(),
        Definition::read::<WorkflowPhaseAdmittedPayload>(),
        Definition::read::<WorkflowPhaseStartedPayload>(),
        Definition::read::<WorkflowPhaseProgressedPayload>(),
        Definition::read::<WorkflowWaveDecidingStep>(),
        Definition::read::<WorkflowPhaseCancelingPayload>(),
        Definition::read::<WorkflowPhaseRetriedPayload>(),
        Definition::read::<WorkflowPhaseResumedPayload>(),
        Definition::read::<WorkflowPhaseCompletedPayload>(),
        Definition::read::<WorkflowParallelJoinBranchesCanceledPayload>(),
        Definition::read::<WorkflowStepSkipReason>(),
        Definition::read::<WorkflowReusedStep>(),
        Definition::read::<WorkflowStepSkippedPayload>(),
        Definition::read::<WorkflowGateResolvedPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::{Value, json};

    use super::WorkflowStepSkippedPayload;

    const SESSION: &str = "018f0000-0000-7000-8000-000000000001";
    const WORKFLOW_RUN: &str = "018f0000-0000-7000-8000-000000000004";
    const EARLIER_RUN: &str = "018f0000-0000-7000-8000-000000000005";
    const EARLIER_VERSION: &str = "018f0000-0000-7000-8000-00000000000e";

    /// An empty inline log, the one a person's wait carries.
    pub(super) fn empty_log() -> Value {
        json!({"kind": "inline", "items": []})
    }

    /// A step event's payload: the step it names, then `members`.
    pub(super) fn step_payload(members: Value) -> Value {
        let mut payload = json!({
            "sessionId": SESSION, "workflowRunId": WORKFLOW_RUN, "nodeId": "ask",
            "attempt": 1, "executionIndex": 0,
        });
        if let (Some(payload), Value::Object(members)) = (payload.as_object_mut(), members) {
            payload.extend(members);
        }
        payload
    }

    /// The step a reused skip names, of node `node_id` in run `run`.
    fn reused_from(run: &str, node_id: &str) -> Value {
        json!({
            "step": {
                "workflowRunId": run, "nodeId": node_id, "attempt": 1, "executionIndex": 2,
            },
            "workflowVersionId": EARLIER_VERSION,
        })
    }

    /// A skip names the step it reused exactly when it is a reused skip, that step is its own
    /// node's in another run, and a pin hash rides only beside it. Mutation: drop the garde check
    /// on `WorkflowStepSkippedPayload`, which lets every refused case through.
    #[rstest]
    #[case::reused_naming_none("reused", None, None, false)]
    #[case::another_node("reused", Some(reused_from(EARLIER_RUN, "other")), None, false)]
    #[case::its_own_run("reused", Some(reused_from(WORKFLOW_RUN, "ask")), None, false)]
    #[case::a_pin_alone("noItems", None, Some("b3:pin"), false)]
    #[case::reused_with_its_pin(
        "reused",
        Some(reused_from(EARLIER_RUN, "ask")),
        Some("b3:pin"),
        true
    )]
    fn a_skip_names_its_reused_step_only_when_reused(
        #[case] reason: &str,
        #[case] reused_from: Option<Value>,
        #[case] pin_hash: Option<&str>,
        #[case] is_accepted: bool,
    ) {
        let mut members = json!({
            "reason": reason, "sources": [], "inputRef": empty_log(), "outputRef": empty_log(),
            "outputItemCounts": [], "readied": [],
        });
        if let Some(members) = members.as_object_mut() {
            if let Some(reused_from) = reused_from {
                members.insert("reusedFrom".into(), reused_from);
            }
            if let Some(pin_hash) = pin_hash {
                members.insert("pinHash".into(), json!(pin_hash));
            }
        }
        let payload = serde_json::from_value::<WorkflowStepSkippedPayload>(step_payload(members))
            .expect("the skip reads");
        assert_eq!(garde::Validate::validate(&payload).is_ok(), is_accepted);
    }
}
