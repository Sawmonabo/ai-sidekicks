//! The stored payloads of a run's state changes, of the markers its provider reports, of its turns'
//! starts and ends, and of its interventions, one per event type.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::tree::AgentTreeMember;
use crate::event::envelope::SourcePosition;
use crate::orchestration::InterruptReason;
use crate::provider::driver::capabilities::ExecutionPosture;
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::driver::methods::{PROVIDER_WIRE_HANDLE_MAX_LEN, PROVIDER_WIRE_TOKEN_MAX_LEN};
use crate::provider::driver::recovery::RecoveryCondition;
use crate::provider::id::ProviderId;
use crate::run::children::ChildStoppedState;
use crate::run::control::{ProcessExit, RunFailureCategory, StopTrigger};
use crate::run::failure_cause::RunFailureCause;
use crate::run::id::RunId;
use crate::run::intervention::{InterventionId, InterventionType};
use crate::run::queue::QueueItemId;
use crate::run::queued::RunSettingSources;
use crate::run::state::RunState;
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::turn::ProviderTurnId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;
use crate::wire::{True, literal};

/// A run state with a state-change event of its own: every state but `queued`, the run's birth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RunStateChangeState {
    /// Its provider is starting.
    Starting,
    /// A turn is in flight.
    Running,
    /// Held on a person's approval.
    WaitingForApproval,
    /// Held on a person's answer.
    WaitingForInput,
    /// The step in flight is finishing after a pause was asked for.
    Pausing,
    /// Paused, with nothing running.
    Paused,
    /// Ended with its work done.
    Completed,
    /// Its turn cut by an interrupt, resting until a send continues it.
    Interrupted,
    /// Ended by a stop: a child ended by a stop that reached several agents, or a run at its token
    /// limit.
    Stopped,
    /// Ended by a failure.
    Failed,
}

/// The run state a change enters; a state change never enters `queued`.
impl From<RunStateChangeState> for RunState {
    fn from(state: RunStateChangeState) -> Self {
        match state {
            RunStateChangeState::Starting => Self::Starting,
            RunStateChangeState::Running => Self::Running,
            RunStateChangeState::WaitingForApproval => Self::WaitingForApproval,
            RunStateChangeState::WaitingForInput => Self::WaitingForInput,
            RunStateChangeState::Pausing => Self::Pausing,
            RunStateChangeState::Paused => Self::Paused,
            RunStateChangeState::Completed => Self::Completed,
            RunStateChangeState::Interrupted => Self::Interrupted,
            RunStateChangeState::Stopped => Self::Stopped,
            RunStateChangeState::Failed => Self::Failed,
        }
    }
}

literal! {
    /// The `newState` of an `agent.run.starting` payload.
    pub enum AgentRunStartingNewState = "starting";
    /// The `newState` of an `agent.run.running` payload.
    pub enum AgentRunRunningNewState = "running";
    /// The `newState` of an `agent.run.waitingForApproval` payload.
    pub enum AgentRunWaitingForApprovalNewState = "waitingForApproval";
    /// The `newState` of an `agent.run.waitingForInput` payload.
    pub enum AgentRunWaitingForInputNewState = "waitingForInput";
    /// The `newState` of an `agent.run.pausing` payload.
    pub enum AgentRunPausingNewState = "pausing";
    /// The `newState` of an `agent.run.paused` payload.
    pub enum AgentRunPausedNewState = "paused";
    /// The `newState` of an `agent.run.completed` payload.
    pub enum AgentRunCompletedNewState = "completed";
    /// The `newState` of an `agent.run.interrupted` payload.
    pub enum AgentRunInterruptedNewState = "interrupted";
    /// The `newState` of an `agent.run.stopped` payload.
    pub enum AgentRunStoppedNewState = "stopped";
    /// The `newState` of an `agent.run.failed` payload.
    pub enum AgentRunFailedNewState = "failed";
}

/// Declares the stored payload of each `agent.run.<state>`: the transition with its new run
/// version, `failureCategory` and `recoveryCondition`, which any change may carry, and the members
/// its own state carries, with its own doc and any rule it holds between its members. Each refuses
/// another state's `newState` and every member only another state carries.
macro_rules! run_state_change_payloads {
    (@declare [content] $($definition:tt)*) => {
        crate::event::declared_variants::with_machine_content_descriptor! { $($definition)* }
    };
    (@declare [] $($definition:tt)*) => { $($definition)* };
    ($(
        $(#[$attribute:meta])+
        pub struct $name:ident: $new_state:ty $(, $body:ident)? { $($extra:tt)* }
    )+) => {$(
        run_state_change_payloads! { @declare [$($body)?]
            #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            #[garde(allow_unvalidated)]
            $(#[$attribute])+
            pub struct $name {
                /// The session.
                pub session_id: SessionId,
                /// The run.
                pub run_id: RunId,
                /// The run version after the transition.
                pub run_version: SafeInt<0>,
                /// The state it left.
                pub previous_state: RunState,
                /// The state it entered.
                pub new_state: $new_state,
                /// Why the run failed.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "RunFailureCategory")]
                pub failure_category: Option<RunFailureCategory>,
                /// Why the run needs recovery.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "RecoveryCondition")]
                pub recovery_condition: Option<RecoveryCondition>,
                $($extra)*
            }
        }
    )+};
}

run_state_change_payloads! {
    /// The `agent.run.starting` payload.
    pub struct AgentRunStartingPayload: AgentRunStartingNewState {}

    /// The `agent.run.running` payload, which stamps the effective posture, final only once
    /// running.
    pub struct AgentRunRunningPayload: AgentRunRunningNewState {
        /// The effective posture, with the workspace root resolved.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ExecutionPosture")]
        pub execution_posture: Option<ExecutionPosture>,
    }

    /// The `agent.run.waitingForApproval` payload.
    pub struct AgentRunWaitingForApprovalPayload: AgentRunWaitingForApprovalNewState {}

    /// The `agent.run.waitingForInput` payload.
    pub struct AgentRunWaitingForInputPayload: AgentRunWaitingForInputNewState {}

    /// The `agent.run.pausing` payload.
    pub struct AgentRunPausingPayload: AgentRunPausingNewState {}

    /// The `agent.run.paused` payload.
    pub struct AgentRunPausedPayload: AgentRunPausedNewState {}

    /// The `agent.run.completed` payload. A structured JSON answer stays in its local body.
    pub struct AgentRunCompletedPayload: AgentRunCompletedNewState, content {
        /// Present only on a terminal the daemon itself closed, which is never a crash.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        pub intended_close: Option<True>,
    }

    /// The `agent.run.interrupted` payload, with why the daemon interrupted the run where it did so
    /// itself; the person's own interrupt carries none. A step-limit report may have a local JSON body.
    pub struct AgentRunInterruptedPayload: AgentRunInterruptedNewState, content {
        /// Present only on a terminal the daemon itself closed, which is never a crash.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        pub intended_close: Option<True>,
        /// The provider limit a workflow run waits on before it takes its turn again.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "crate::provider::driver::usage_limit::ProviderUsageLimitSignal")]
        #[garde(dive)]
        pub usage_limit: Option<crate::provider::driver::usage_limit::ProviderUsageLimitSignal>,
        /// Why the daemon itself interrupted the run.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "InterruptReason")]
        pub trigger: Option<InterruptReason>,
    }

    /// The `agent.run.stopped` payload, with why the daemon stopped the run where it did so
    /// itself.
    pub struct AgentRunStoppedPayload: AgentRunStoppedNewState {
        /// Present only on a terminal the daemon itself closed, which is never a crash.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        pub intended_close: Option<True>,
        /// Why the daemon itself stopped the run.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "StopTrigger")]
        pub trigger: Option<StopTrigger>,
    }

    /// The `agent.run.failed` payload, with its typed cause, the provider's own words, and its
    /// process's own exit with the provider whose process it was, which a `processExit` always
    /// names.
    #[garde(custom(|payload: &Self, (): &()| payload.names_provider_of_exit()))]
    #[schemars(extend("dependentRequired" = { "processExit": ["provider"] }))]
    pub struct AgentRunFailedPayload: AgentRunFailedNewState {
        /// Present only on a terminal the daemon itself closed, which is never a crash.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        pub intended_close: Option<True>,
        /// The run's typed failure cause.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RunFailureCause")]
        #[garde(dive)]
        pub failure_cause: Option<RunFailureCause>,
        /// The provider's own words on why it failed the run, shown whole and never parsed.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        pub provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        /// How the provider process ended under the turn, where it ended on its own and how it
        /// ended was read.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProcessExit")]
        pub process_exit: Option<ProcessExit>,
        /// The provider whose process ended under the turn, beside every `processExit`; a helper
        /// whose lead's process ended carries neither.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderId")]
        pub provider: Option<ProviderId>,
    }
}

impl AgentRunFailedPayload {
    // `provider` is present whenever `processExit` is.
    fn names_provider_of_exit(&self) -> garde::Result {
        if self.process_exit.is_some() && self.provider.is_none() {
            return Err(garde::Error::new(
                "a failed run's processExit names the provider whose process it was",
            ));
        }
        Ok(())
    }
}

/// Who reported a turn's end, not who cut the turn: the provider, whose own end frame arrived, or
/// the daemon, which wrote the end with no provider frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TurnEndOrigin {
    /// The provider's own end frame arrived.
    Provider,
    /// The daemon wrote the end with no provider frame.
    Daemon,
}

/// Where a group of the person's messages the provider's conversation cut takes together begins,
/// tagged on `kind`: at the turn's opening, as a provider whose cut lands only at turns has it, or
/// at the first message, in send order, of a command the provider made of several.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum CutGroupStart {
    /// The group begins at whatever opened the turn the message joined.
    TurnOpening,
    /// The group begins at this queue item's message.
    #[serde(rename_all = "camelCase")]
    Message {
        /// The queue item of the group's first message.
        message_id: QueueItemId,
    },
}

/// Why an interrupted or failed turn ended, when the daemon knows the cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TurnEndCause {
    /// The provider stopped the turn to pause the run.
    Pause,
    /// The driver stopped the turn for a faster-model retry.
    ModelRetry,
    /// The daemon saw the provider process exit under the turn.
    ProcessExit,
    /// A restart settled the open turn.
    DaemonRestart,
    /// The person stopped the service while the run was live.
    DaemonStop,
    /// The step limit cut the turn.
    StepLimit,
    /// The spend limit cut the turn.
    SpendLimit,
    /// The token limit cut the turn.
    TokenLimit,
}

/// Declares the payload of each forward run event, a provider's marker or a turn's start, steer or
/// end: the run and its version when the event was recorded, which the event leaves as it is,
/// since it changes no state, and the event's own members.
macro_rules! run_event_payloads {
    ($(
        $(#[doc = $doc:literal])+
        pub struct $name:ident { $($extra:tt)* }
    )+) => {$(
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub struct $name {
            /// The session.
            pub session_id: SessionId,
            /// The run.
            pub run_id: RunId,
            /// The run version when the event was recorded.
            pub run_version: SafeInt<0>,
            $($extra)*
        }
    )+};
}

run_event_payloads! {
    /// The `agent.run.providerInitialized` payload: the provider process reported its start for the
    /// run, with the model it runs where it named one.
    pub struct AgentRunProviderInitializedPayload {
        /// The provider.
        pub provider: ProviderId,
        /// The model it runs.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
        pub model: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    }

    /// The `agent.run.effortReported` payload: the reasoning effort the provider reported the run
    /// working at, in the provider's own word, after any change the provider made for its model.
    pub struct AgentRunEffortReportedPayload {
        /// Each observed value has its own source. A missing effort with an effort
        /// source states that the provider reported no level.
        #[serde(default)]
        pub setting_sources: RunSettingSources,
        /// The model when identified on the same request.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
        pub model_id: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
        /// The effort in the provider's own words.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
        pub effort: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    }

    /// The `agent.turn.started` payload: a turn opened within the run, at the run position its
    /// opening message takes and under the provider's own turn id where the provider named them.
    pub struct AgentTurnStartedPayload {
        /// The turn's number within its run, from 1.
        pub turn_number: SafeInt<1>,
        /// The run position the turn's opening message takes.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SourcePosition")]
        pub position: Option<SourcePosition>,
        /// The provider's own id of the turn, so what the provider reports against that id joins
        /// the turn it opened in.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderTurnId")]
        pub provider_turn_id: Option<ProviderTurnId>,
    }

    /// The `agent.turn.steered` payload: the provider took one of the person's waiting messages
    /// into a running turn, and that message opens a run position of its own.
    pub struct AgentTurnSteeredPayload {
        /// The number of the turn the message joined, within its run.
        pub turn_number: SafeInt<1>,
        /// The run position the steer opens.
        pub position: SourcePosition,
        /// The queue item whose message the turn took.
        pub message_id: QueueItemId,
        /// Where the group of messages the provider's conversation cut takes together with this one
        /// begins, so an undo aimed at any member goes back to before the group's first message;
        /// absent where the cut finds this message alone.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "CutGroupStart")]
        pub cut_group_start: Option<CutGroupStart>,
    }

    /// The `agent.turn.completed` payload: the turn ended normally, as the provider reported it.
    pub struct AgentTurnCompletedPayload {
        /// The turn's number within its run.
        pub turn_number: SafeInt<1>,
        /// The child whose completion notification alone prompted this provider-started turn.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RunId")]
        pub child_run_id: Option<RunId>,
    }

    /// The `agent.turn.interrupted` payload: the turn was cut, its partial output kept.
    pub struct AgentTurnInterruptedPayload {
        /// The turn's number within its run.
        pub turn_number: SafeInt<1>,
        /// Who reported the turn's end.
        pub origin: TurnEndOrigin,
        /// Why the turn ended, where the daemon knows it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "TurnEndCause")]
        pub cause: Option<TurnEndCause>,
    }

    /// The `agent.turn.failed` payload: the turn failed.
    pub struct AgentTurnFailedPayload {
        /// The turn's number within its run.
        pub turn_number: SafeInt<1>,
        /// Who reported the turn's end.
        pub origin: TurnEndOrigin,
        /// Why the turn ended, where the daemon knows it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "TurnEndCause")]
        pub cause: Option<TurnEndCause>,
    }

    /// The `agent.run.workerShuttingDown` payload: the provider said its worker is shutting down
    /// mid-run, with its own reason where it sent one. An early warning, never the run's end.
    pub struct AgentRunWorkerShuttingDownPayload {
        /// The provider's reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        pub reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    }

    /// The `agent.run.contextWindow.exceeded` payload: the provider refused the run's newest turn
    /// as too long for the context window even after compaction. Written before the daemon cuts
    /// that turn, so a run that ends any other way still has it cut and its messages handed back.
    pub struct AgentRunContextWindowExceededPayload {
        /// The provider's own id the cut of the refused turn is asked before, as its driver
        /// names it: the refused message's, or the turn's where the provider cuts by turn; absent
        /// where the provider named none.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
        pub cut_target_id: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    }
}

/// The `agent.run.parentCorrected` payload: the run now hangs under `parentRunId`, the run whose
/// call started it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunParentCorrectedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run moved.
    pub run_id: RunId,
    /// The run whose call started it.
    pub parent_run_id: RunId,
}

/// One flow row of a stop of every agent a session dispatched. Adjacent agents with the
/// same outcome share a row so mixed stops retain dispatch order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentChildrenStoppedPayload {
    /// The resulting state shared by these agents.
    pub word: ChildStoppedState,
    /// The agents the stop reached, in dispatch order; one whose stop failed or that had already
    /// ended is left out.
    pub reached: Vec<AgentTreeMember>,
    /// The names known at the stop, in the same order as the members.
    pub names: Vec<String>,
}

literal! {
    /// The actor of an intervention the daemon made itself, such as a stop at a spend limit.
    pub enum DaemonInterventionActor = const "daemon";
}

ts_constants! {
    /// The actor of an intervention the daemon made itself, such as a stop at a spend limit.
    DAEMON_INTERVENTION_ACTOR = DaemonInterventionActor::Value;
}

/// A device id as an intervention's actor: any device id but `daemon`, which names the daemon's
/// own intervention, so the two actor arms never both read one value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct InterventionDeviceActor(DeviceId);

impl InterventionDeviceActor {
    /// `device_id` as an actor, or `None` when it is `daemon`.
    pub fn new(device_id: DeviceId) -> Option<Self> {
        (device_id.as_str() != DaemonInterventionActor::TEXT).then_some(Self(device_id))
    }

    /// The device.
    pub fn device_id(&self) -> &DeviceId {
        &self.0
    }
}

impl<'de> Deserialize<'de> for InterventionDeviceActor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(DeviceId::deserialize(deserializer)?).ok_or_else(|| {
            D::Error::custom("a device actor is never `daemon`, which names the daemon itself")
        })
    }
}

impl JsonSchema for InterventionDeviceActor {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "InterventionDeviceActor".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "allOf": [
                generator.subschema_for::<DeviceId>(),
                { "not": { "const": DaemonInterventionActor::TEXT } },
            ],
        })
    }
}

/// Who an intervention is from: the daemon for its own, or the device whose connection carried
/// it. Never a person. The arms are disjoint: a device actor is never `daemon`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum InterventionActor {
    /// The daemon's own.
    Daemon(DaemonInterventionActor),
    /// The device whose connection carried it.
    Device(InterventionDeviceActor),
}

literal! {
    /// The `state` of an `agent.intervention.requested` payload.
    pub enum AgentInterventionRequestedState = "requested";
    /// The `state` of an `agent.intervention.accepted` payload.
    pub enum AgentInterventionAcceptedState = "accepted";
    /// The `state` of an `agent.intervention.applied` payload.
    pub enum AgentInterventionAppliedState = "applied";
    /// The `state` of an `agent.intervention.rejected` payload.
    pub enum AgentInterventionRejectedState = "rejected";
    /// The `state` of an `agent.intervention.degraded` payload.
    pub enum AgentInterventionDegradedState = "degraded";
    /// The `state` of an `agent.intervention.expired` payload.
    pub enum AgentInterventionExpiredState = "expired";
    /// The `state` of an `agent.intervention.failed` payload.
    pub enum AgentInterventionFailedState = "failed";
}

/// Declares the stored payload of each `agent.intervention.<state>`, whose `state` is its own
/// type's state and whose `actor` the envelope repeats; each refuses another `state`, and only
/// `failed` carries a reason.
macro_rules! intervention_event_payloads {
    ($(
        $(#[doc = $doc:literal])+
        pub struct $name:ident: $state:ty { $($extra:tt)* }
    )+) => {$(
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub struct $name {
            /// The session.
            pub session_id: SessionId,
            /// The intervention.
            pub intervention_id: InterventionId,
            /// The run it acts on.
            pub target_run_id: RunId,
            /// What it does.
            #[serde(rename = "type")]
            pub intervention_type: InterventionType,
            /// Its state.
            pub state: $state,
            /// Who it is from.
            pub actor: InterventionActor,
            $($extra)*
        }
    )+};
}

intervention_event_payloads! {
    /// The `agent.intervention.requested` payload.
    pub struct AgentInterventionRequestedPayload: AgentInterventionRequestedState {}

    /// The `agent.intervention.accepted` payload.
    pub struct AgentInterventionAcceptedPayload: AgentInterventionAcceptedState {}

    /// The `agent.intervention.applied` payload.
    pub struct AgentInterventionAppliedPayload: AgentInterventionAppliedState {}

    /// The `agent.intervention.rejected` payload.
    pub struct AgentInterventionRejectedPayload: AgentInterventionRejectedState {}

    /// The `agent.intervention.degraded` payload.
    pub struct AgentInterventionDegradedPayload: AgentInterventionDegradedState {}

    /// The `agent.intervention.expired` payload.
    pub struct AgentInterventionExpiredPayload: AgentInterventionExpiredState {}

    /// The `agent.intervention.failed` payload, with why, in the words its reply and its stored row
    /// carry.
    pub struct AgentInterventionFailedPayload: AgentInterventionFailedState {
        /// The thrown error's code, else its message, or why it never completed or was never
        /// sent.
        pub failure_reason: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    }
}

/// The TypeScript module of a run's stored payloads.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "run/events",
    doc: "The stored payloads of a run's state changes, of the markers its provider reports, of \
          its turns' starts, steers and ends, and of its interventions, one per event type.",
    definitions: &[
        Definition::read::<RunStateChangeState>(),
        Definition::read::<AgentRunStartingPayload>(),
        Definition::read::<AgentRunRunningPayload>(),
        Definition::read::<AgentRunWaitingForApprovalPayload>(),
        Definition::read::<AgentRunWaitingForInputPayload>(),
        Definition::read::<AgentRunPausingPayload>(),
        Definition::read::<AgentRunPausedPayload>(),
        Definition::read::<AgentRunCompletedPayload>(),
        Definition::read::<AgentRunInterruptedPayload>(),
        Definition::read::<AgentRunStoppedPayload>(),
        Definition::read::<AgentRunFailedPayload>(),
        Definition::read::<AgentRunProviderInitializedPayload>(),
        Definition::read::<AgentRunEffortReportedPayload>(),
        Definition::read::<AgentTurnStartedPayload>(),
        Definition::read::<CutGroupStart>(),
        Definition::read::<AgentTurnSteeredPayload>(),
        Definition::read::<TurnEndOrigin>(),
        Definition::read::<TurnEndCause>(),
        Definition::read::<AgentTurnCompletedPayload>(),
        Definition::read::<AgentTurnInterruptedPayload>(),
        Definition::read::<AgentChildrenStoppedPayload>(),
        Definition::read::<AgentTurnFailedPayload>(),
        Definition::read::<AgentRunWorkerShuttingDownPayload>(),
        Definition::read::<AgentRunContextWindowExceededPayload>(),
        Definition::read::<AgentRunParentCorrectedPayload>(),
        Definition::read::<InterventionActor>(),
        Definition::read::<AgentInterventionRequestedPayload>(),
        Definition::read::<AgentInterventionAcceptedPayload>(),
        Definition::read::<AgentInterventionAppliedPayload>(),
        Definition::read::<AgentInterventionRejectedPayload>(),
        Definition::read::<AgentInterventionDegradedPayload>(),
        Definition::read::<AgentInterventionExpiredPayload>(),
        Definition::read::<AgentInterventionFailedPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
