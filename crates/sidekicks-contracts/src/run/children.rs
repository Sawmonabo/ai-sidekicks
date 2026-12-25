//! A child's controls. The steer names the child by its session and handle. A child the daemon
//! bridges takes its own run's pause and interrupt verbs. For a provider helper, those controls
//! name the parent run, its version, the handle and the child's own run. The steer and interrupt
//! carry an idempotency key. The pause sets the child's standing and carries none.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::agent::tree::{AgentTreeMember, ChildHandle};
use crate::jsonrpc::refusal::RefusalCode;
use crate::method::KeyedRequest;
use crate::provider::driver::methods::PROVIDER_WIRE_REASON_MAX_LEN;
use crate::run::id::RunId;
use crate::run::queue::{MessageContent, QueueItemId};
use crate::run::state::RunState;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;
use crate::wire::{False, Never, True};

/// Sends a message onto one child's own queue (`agent.childRun.steer`), where it waits for the
/// child's next step as a pending row the lead's queue verbs reach with `childHandle`. It names
/// the helper by its session and handle, so it reaches a helper whose parent run has ended, and it
/// answers as `agent.queueItem.create` does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentChildRunSteerRequest {
    /// The session the helper works in.
    pub session_id: SessionId,
    /// The child.
    pub child_handle: ChildHandle,
    /// The words.
    pub content: MessageContent,
    /// A retry's key is the failed steer's queue item id, so a second press answers the first.
    pub client_idempotency_key: ClientUuid,
    /// An edit replaces a queued message in place. A retry with the failed message's own words
    /// goes to the end of the queue, and the failed one reads `superseded`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QueueItemId")]
    pub replaces_queue_item_id: Option<QueueItemId>,
}

impl KeyedRequest for AgentChildRunSteerRequest {}

/// Interrupts one child, and only that child (`agent.childRun.interrupt`); its pending messages go
/// as its next turn, with `deliver_first`, the row `Send now` was pressed on, ahead of the rest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentChildRunInterruptRequest {
    /// The run the child belongs to.
    pub target_run_id: RunId,
    /// The child's own run when the control was offered. A handle may outlive it.
    pub child_run_id: RunId,
    /// The child.
    pub child_handle: ChildHandle,
    /// The parent run's version the caller last observed.
    pub expected_run_version: SafeInt<0>,
    /// A retry under the same key answers what the first saved.
    pub client_idempotency_key: ClientUuid,
    /// The pending row that goes first.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QueueItemId")]
    pub deliver_first: Option<QueueItemId>,
}

impl KeyedRequest for AgentChildRunInterruptRequest {}

/// Where the child stands after the interrupt. A child that had already finished answers the state
/// it finished in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentChildRunInterruptResponse {
    /// The child.
    pub child_handle: ChildHandle,
    /// Where it stands.
    pub state: RunState,
    /// The child finished before this request could act, including any `deliverFirst`.
    #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
    pub already_ended: bool,
}

/// Pauses one child (`paused: true`) or continues it (`paused: false`)
/// (`agent.childRun.paused.update`). A repeated set answers the child's standing and takes no
/// second hold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentChildRunPausedUpdateRequest {
    /// The run the child belongs to.
    pub target_run_id: RunId,
    /// The child's own run when the control was offered.
    pub child_run_id: RunId,
    /// The child.
    pub child_handle: ChildHandle,
    /// Whether to pause or continue it.
    pub paused: bool,
    /// The parent run's version the caller last observed.
    pub expected_run_version: SafeInt<0>,
}

/// A child held paused, or whose hold is being taken, after the set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct AgentChildRunPausedUpdatePaused {
    /// The child.
    pub child_handle: ChildHandle,
    /// Always `true`.
    pub paused: True,
    /// A lost hold never leaves the child paused.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub hold_lost: Option<Never>,
}

/// A child not paused after the set. `hold_lost` says the hold that paused it was gone before the
/// continue reached it (the provider canceled the held call), so the person did not release it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct AgentChildRunPausedUpdateNotPaused {
    /// The child.
    pub child_handle: ChildHandle,
    /// Always `false`.
    pub paused: False,
    /// Present only when the hold was lost.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub hold_lost: Option<True>,
}

/// Where the child stands after the set; a lost hold never comes with `paused: true`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum AgentChildRunPausedUpdateResponse {
    /// Held paused.
    Paused(AgentChildRunPausedUpdatePaused),
    /// Not paused.
    NotPaused(AgentChildRunPausedUpdateNotPaused),
}

/// Stops every agent the session dispatched at every depth (`agent.childRun.stopAll`), a helper an
/// earlier lead run left running included: the daemon walks its own index, one stop per agent,
/// never relayed through the lead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentChildRunStopAllRequest {
    /// The session whose agents to stop.
    pub session_id: SessionId,
    /// Interrupt the lead and each session directly exchanging messages with it as well.
    pub interrupt_everything: bool,
    /// The exact stop targets confirmed in the list, empty for Interrupt everything.
    pub confirmed_runs: Vec<RunId>,
}

/// The run state a stop leaves a child in: `stopped` where the provider's stop is final,
/// `interrupted` where a send can continue it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ChildStoppedState {
    /// The provider's stop is final.
    Stopped,
    /// A send can continue it.
    Interrupted,
}

/// One child's stop: stopped, with the state it left the child in, already ended, or failed with
/// the daemon's reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ChildStopOutcome {
    /// Stopped.
    Stopped {
        /// The child.
        child: AgentTreeMember,
        /// Only failures need a run to match the failure to the live tree.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        child_run_id: Option<Never>,
        /// The state the stop left the child in.
        state: ChildStoppedState,
        /// Only a failed stop carries a reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        reason: Option<Never>,
    },
    /// Had already ended.
    AlreadyEnded {
        /// The child.
        child: AgentTreeMember,
        /// Only failures need a run to match the failure to the live tree.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        child_run_id: Option<Never>,
        /// Only a stopped child carries the state the stop left it in.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        state: Option<Never>,
        /// Only a failed stop carries a reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        reason: Option<Never>,
    },
    /// The stop failed.
    Failed {
        /// The child.
        child: AgentTreeMember,
        /// The exact run the stop targeted, even if the child has since resumed.
        child_run_id: RunId,
        /// Only a stopped child carries the state the stop left it in.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        state: Option<Never>,
        /// Only a known refusal code or an unspecified stop failure.
        reason: FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN>,
    },
}

/// A session reached by Interrupt everything, with the reason its stop failed, if any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionInterruptOutcome {
    /// The lead or one of its direct exchange peers.
    pub session_id: SessionId,
    /// A failure on one session leaves all the others eligible for interruption.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN>")]
    pub failure: Option<FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN>>,
}

/// An internal stop error can contain paths, process output or database details. Only registered
/// refusal codes have a public meaning in a child or session outcome.
pub fn stop_failure_reason(reason: &str) -> FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN> {
    let code = RefusalCode::ALL
        .iter()
        .find(|code| code.as_str() == reason)
        .map_or("stopFailed", |code| code.as_str());
    FreeFormText::new(code.to_owned()).expect("a stop refusal code is a bounded reason")
}

/// A failure affecting the child list as a whole, separate from each attempted stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ChildStopFailure {
    /// The confirmed children no longer match. No stop was attempted.
    TargetsChanged,
    /// The session's children could not be reached.
    Unavailable,
    /// The stop ran but its result could not be recorded in the transcript.
    RecordingFailed,
}

/// Every child and session the stop reached, each with its own outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentChildRunStopAllResponse {
    /// One row per child.
    pub children: Vec<ChildStopOutcome>,
    /// Failure across the list does not erase any individual results.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildStopFailure")]
    pub children_failure: Option<ChildStopFailure>,
    /// Lead and peer results, empty for a stop limited to children.
    pub sessions: Vec<SessionInterruptOutcome>,
}

/// Why a child control was refused.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum AgentChildRunControlRefusedReason {
    /// The child has ended; an interrupt instead answers the state it finished in.
    ChildEnded,
    /// The provider refused the act.
    ProviderRefused,
}

ts_constants! {
    /// The handle no longer names a child of this run.
    AGENT_CHILD_RUN_NOT_FOUND_CODE = RefusalCode::AgentChildRunNotFound;
    /// The refusal of a child control: the child has ended or the provider refused the act. A
    /// handle that names no child of the run is `agent.childRun.notFound`, and a hold lost before
    /// a continue is a result, never this refusal.
    AGENT_CHILD_RUN_CONTROL_REFUSED_CODE = RefusalCode::AgentChildRunControlRefused;
    /// Every reason a child control is refused.
    AGENT_CHILD_RUN_CONTROL_REFUSED_REASONS = AgentChildRunControlRefusedReason::VARIANTS;
}

/// The details an `agent.childRun.controlRefused` refusal carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentChildRunControlRefusedDetails {
    /// Why it was refused.
    pub reason: AgentChildRunControlRefusedReason,
}

/// The TypeScript module of a child's own controls.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "run/children",
    doc: "A child's own controls: steer, interrupt and pause one provider helper inside a run, \
          and stop every agent a session dispatched.",
    definitions: &[
        Definition::read::<AgentChildRunSteerRequest>(),
        Definition::read::<AgentChildRunInterruptRequest>(),
        Definition::read::<AgentChildRunInterruptResponse>(),
        Definition::read::<AgentChildRunPausedUpdateRequest>(),
        Definition::read::<AgentChildRunPausedUpdateResponse>(),
        Definition::read::<AgentChildRunStopAllRequest>(),
        Definition::read::<ChildStoppedState>(),
        Definition::read::<ChildStopOutcome>(),
        Definition::read::<SessionInterruptOutcome>(),
        Definition::read::<ChildStopFailure>(),
        Definition::read::<AgentChildRunStopAllResponse>(),
        Definition::read::<AgentChildRunControlRefusedReason>(),
        Definition::read::<AgentChildRunControlRefusedDetails>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
