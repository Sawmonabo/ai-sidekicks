//! The params and results of the driver operations that act on one live run: a steer or an
//! interrupt, pause and continue, withdrawing a waiting message, overruling a reviewer's block,
//! answering a provider's choice and resending a held turn on a faster model; the binding the run
//! queue opens, and the account and posture it admits, for a turn the daemon starts itself; and
//! stopping a helper alone and re-attaching a session's helpers after a restart.

use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FALLBACK_ACTION_MAX_LEN;
use sidekicks_contracts::provider::driver::methods::{
    PROVIDER_WIRE_HANDLE_MAX_LEN, PROVIDER_WIRE_REASON_MAX_LEN,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::provider_choice::{RunRefusalChoice, RunUsageCreditsChoice};
use sidekicks_contracts::run::queue::{MessageText, QueueItemId, QueuedSkillPick};
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_ipc::domain_error::DomainError;

use crate::driver::contract::error::DriverError;
use crate::driver::contract::params_and_results::RunOpeningItem;
use crate::driver::ports::MessageDispatch;
use crate::run::delivery::RunSetupRefusal;
use crate::runtime_binding::store::RuntimeBinding;

/// A skill picked for a message as its provider listed it: its name and the file the provider
/// loads it from, absolute. The daemon resolves a person's pick to it, so no path a client sent
/// reaches a provider; reading one refuses an empty field or an unknown member.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PickedSkill {
    /// The skill's name.
    pub name: NonEmptyText,
    /// The file the provider loads it from.
    pub path: NonEmptyText,
}

/// A steer carries a queued message or build instruction into a turn, or a provider review
/// behind the turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteerPayload {
    /// Who composed the provider-bound message.
    pub origin: crate::outbound_text::OutboundTextOrigin,
    /// The item: a message's words, files in staging order and picked skills, where a file the
    /// turn cannot resolve becomes an unresolved marker in its own place and no count of the app's
    /// own bounds the list; or a review, which opens the next turn as its own run.
    pub item: RunOpeningItem,
    /// The provider turn the steer is meant for.
    pub expected_turn_id: Option<String>,
    /// A plan's build instruction requires a turn that started in Build.
    pub requires_build: bool,
    /// Where the provider reads it among what it holds.
    pub rank: SteerRank,
}

/// Where a provider reads a steered message among what it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerRank {
    /// Before anything it holds, at the turn's next step: a person's `Send now` on a provider that
    /// reads a priority message.
    Priority,
    /// At the turn's next step, in the order handed.
    NextStep,
    /// Never in the running turn: at its end, as the next turn, ahead of any turn the provider
    /// would start by itself then; sent only to a provider whose handing hands a next-turn message
    /// during the turn, and the only rank a review is sent at.
    AfterTurn,
}

/// What the daemon asks a driver to do on a live run, one arm per verb: a steer delivers an item
/// the run queue holds, and an interrupt carries out an intervention. The idempotency key is
/// passed through unchanged; a steer's is the item's own id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyInterventionParams {
    /// Delivers an item the run queue holds: a message into the running turn or for after it, or
    /// a review for after it.
    Steer {
        /// The run the message goes to.
        target_run_id: RunId,
        /// The run version the queue saw.
        expected_run_version: SafeInt<0>,
        /// The item's own id.
        client_idempotency_key: QueueItemId,
        /// The item.
        payload: SteerPayload,
    },
    /// Carries out an interrupt.
    Interrupt {
        /// The run interrupted.
        target_run_id: RunId,
        /// The run version the caller saw, the fail-closed comparand.
        expected_run_version: SafeInt<0>,
        /// The requester's idempotency key, passed through unchanged.
        client_idempotency_key: ClientUuid,
        /// What the interrupt does.
        payload: InterruptPayload,
    },
}

impl ApplyInterventionParams {
    /// The run whose conversation receives this intervention.
    pub fn target_run_id(&self) -> RunId {
        match *self {
            Self::Steer { target_run_id, .. } | Self::Interrupt { target_run_id, .. } => {
                target_run_id
            }
        }
    }
}

/// What an interrupt does with the messages still waiting for the run. Stored by its camelCase
/// name.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, strum::IntoStaticStr, strum::VariantArray, strum::EnumString,
)]
#[strum(serialize_all = "camelCase")]
pub enum InterruptPendingChoice {
    /// They go as the next turn.
    NextTurn,
    /// They return to the draft.
    ReturnToDraft,
    /// They keep waiting, and none starts a turn of its own: the daemon's interrupt at a limit,
    /// and its interrupt for an undo, whose release orders them.
    KeepWaiting,
}

/// Payload of a driver's interrupt: what becomes of the waiting messages, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterruptPayload {
    /// What becomes of the waiting messages.
    pub pending: InterruptPendingChoice,
    /// Whether the choice moves a waiting message ahead of the ones before it, so a provider that
    /// holds its waiting messages must hand them back for the daemon to resend in that order.
    pub reorders_waiting: bool,
    /// The person's reason.
    pub reason: Option<FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN>>,
}

/// Asks a driver to interrupt one run, with an optional reason. A run's id is unique
/// on its own, so no session id sits beside it as a second key that could disagree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterruptRunRequest {
    /// The run to interrupt.
    pub run_id: RunId,
    /// The person's reason.
    pub reason: Option<FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN>>,
}

/// Whether an intervention landed as asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterventionResultStatus {
    /// As asked.
    Applied,
    /// Through a fallback.
    Degraded,
}

/// What a driver answers an intervention with. `fallback_action` names the fallback of a
/// `Degraded` result; `canceled` names the waiting messages an interrupt took back from the
/// provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyInterventionResponse {
    /// Whether it landed as asked.
    pub status: InterventionResultStatus,
    /// The fallback a degraded result took.
    pub fallback_action: Option<FreeFormText<PROVIDER_FALLBACK_ACTION_MAX_LEN>>,
    /// The messages the provider held that an interrupt took back, none of which runs: the ids of
    /// its receipt that read as queue items, the driver dropping any other it does not recognize.
    pub canceled: Vec<QueueItemId>,
}

/// A driver's steer, or a continue that waited on a pause, not sent because the turn it was handed
/// for ended first: nothing reached the provider, and the message is left for the run's next turn.
#[derive(Debug, thiserror::Error)]
#[error("the turn of run {run_id} ended before the message was sent")]
pub struct SteerTurnEndedError {
    /// The run whose turn ended.
    pub run_id: RunId,
}

/// A run start the driver refused before its provider saw the run: the model it would have run on
/// and the refusal's sentence, which the run's failure carries as the daemon's own refusal.
#[derive(Debug, thiserror::Error)]
#[error("{sentence}")]
pub struct DriverRunRefusal {
    /// The model the run would have run on.
    pub model: FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>,
    /// The refusal's sentence.
    pub sentence: String,
}

/// Params of `pause_run`: the lead run or a provider subagent's child run to stop after the step
/// in flight. The caller has moved the run to `pausing`; the driver reports `paused` once nothing
/// runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PauseRunParams {
    /// The session.
    pub session_id: SessionId,
    /// The run to pause.
    pub run_id: RunId,
}

/// A message waiting for a run, as the queue holds it, for delivery when the run continues: its
/// words, files and the skills picked for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingMessage {
    /// Preserve the original message's authorship through a pause.
    pub origin: crate::outbound_text::OutboundTextOrigin,
    /// The queue item.
    pub id: QueueItemId,
    /// The words; blank on a message of files alone.
    pub content: MessageText,
    /// The message's files in staging order.
    pub attachments: Vec<ArtifactId>,
    /// The skills picked for the message, in the order picked.
    pub skills: Vec<QueuedSkillPick>,
}

/// Params of `resume_run`: the paused or pausing run to continue from where it stopped, with the
/// messages that waited for it in send order, delivered as it continues, and whether the daemon's
/// restart cut the run's turn short of its pause, so the continue owes that work first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeRunParams {
    /// The separate workflow or bridge conversation this run or native helper belongs to.
    pub independent_owner: Option<RunId>,
    /// The session.
    pub session_id: SessionId,
    /// The run to continue.
    pub run_id: RunId,
    /// The messages that waited for it, in send order.
    pub messages: Vec<WaitingMessage>,
    /// Set where the daemon's restart cut the run's turn while it was pausing, so the continue owes
    /// that cut work its continuation before the messages.
    pub is_continuation_owed: bool,
}

/// What `resume_run` answers once the provider has the continue; the default lost no hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResumeRunOutcome {
    /// Set where a call the run's pause held was withdrawn while it held, its hook connection
    /// gone, so the hold was lost rather than released by this continue.
    pub is_hold_lost: bool,
}

/// The exact conversation that could have taken a message addressed to a native helper.
#[derive(Clone, Debug, PartialEq)]
pub enum ReceiptTarget {
    /// A direct input requires the helper's own record.
    Helper {
        /// The helper's provider conversation.
        subagent_id: SubagentId,
        /// The conversation leg that owns this helper.
        binding: Box<RuntimeBinding>,
    },
    /// The helper's owner received an instruction on its own turn.
    Relay {
        /// The original receiving run's binding, even after a switch.
        binding: Box<RuntimeBinding>,
        /// Whether the lead's process owns this conversation.
        through_lead: bool,
    },
}

/// Params of `find_taken_messages`: messages a resume of the run sent with no answer back, by the
/// ids they went under, to look up in the provider's own record of the conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct FindTakenMessagesParams {
    /// The session.
    pub session_id: SessionId,
    /// The run the messages were sent into, when already known. A peer send
    /// can open a new turn and have no receiver run until the provider replies.
    pub run_id: Option<RunId>,
    /// A helper or its owner requires an exact target. Other requests use the session.
    pub target: Option<ReceiptTarget>,
    /// The original logical ids. A driver resolves the physical input each went under.
    pub message_ids: Vec<QueueItemId>,
}

/// The messages of a [`FindTakenMessagesParams`] the provider's own record holds, so it took them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakenMessages {
    /// Original logical ids whose physical write the provider recorded.
    pub taken: Vec<QueueItemId>,
    /// Dispatched ids for which neither receipt nor safe absence is established.
    pub unreadable: Vec<QueueItemId>,
}

impl TakenMessages {
    /// Resolve original ids without giving an unconfirmed write or an unrelated
    /// queued item the benefit of another input's receipt.
    pub fn from_record(
        writes: &[MessageDispatch],
        recorded: impl Fn(&str) -> bool,
        absence_known: bool,
    ) -> Self {
        let mut result = Self::default();
        for write in writes {
            if recorded(write.provider_id.text().as_str()) {
                result.taken.push(write.item_id);
            } else if !absence_known {
                result.unreadable.push(write.item_id);
            }
        }
        result
    }
}

/// Params of `withdraw_queued_message` (gated on `steer`): takes back a steer sent into a running
/// turn before the provider reads it. The key is the steer's own, which the driver sent as the
/// message's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WithdrawQueuedMessageParams {
    /// The session.
    pub session_id: SessionId,
    /// The run the steer went to.
    pub run_id: RunId,
    /// The steer's own key.
    pub client_idempotency_key: QueueItemId,
}

/// Whether the provider gave this message back or a receipt must settle it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WithdrawQueuedMessageResult {
    /// Taken back before the provider read it.
    Withdrawn {},
    /// The provider took it into the turn, or the driver had already sent it on, so nothing was
    /// taken back.
    AlreadyDelivered {},
    /// A hook claimed the message. Only its write can establish delivery.
    AwaitingReceipt {},
}

/// The independent conversation that owns a denial. A new turn must be admitted by the
/// queue before the driver can send anything to a resting agent.
#[derive(Clone)]
pub struct ApprovalAgent {
    /// The agent whose original binding identified this conversation.
    pub agent_id: AgentId,
    /// The run currently holding the same conversation.
    pub run_id: RunId,
    /// The exact binding of that run.
    pub binding_id: RuntimeBindingId,
    /// Present only for a new turn on the idle conversation.
    pub opening: Option<DaemonTurnBinding>,
}

/// Params of `override_denial`: `Allow once` on a block by the provider's own reviewer, addressed
/// to the run the block was made in, which may have ended. The denial is the provider's own record
/// of the block, as the daemon kept it, relayed back unchanged.
#[derive(Clone)]
pub struct OverrideDenialParams {
    /// Hold a pending press against the serving process's daemon-wide spawn sequence.
    /// Called before dispatch, while a change of process can still prevent the write.
    pub bind_recipient: Arc<dyn Fn(u64) + Send + Sync>,
    /// The session.
    pub session_id: SessionId,
    /// The run the block was made in.
    pub run_id: RunId,
    /// Only a provider-native helper has a parent within its provider conversation.
    pub helper_parent: Option<RunId>,
    /// Absent only on the session lead and its native helpers.
    pub independent: Option<ApprovalAgent>,
    /// An explicit pin must agree with the live payer. Otherwise the original
    /// conversation can receive the press on the account it now runs on.
    pub account_pin: Option<ProviderAccountId>,
    /// The provider's own conversation handle, if one was recorded.
    pub resume_handle: Option<String>,
    /// The provider's own record of the block.
    pub provider_denial: Box<RawValue>,
}

/// A confirmed override, including the separate outcome of waking an idle conversation.
#[derive(Debug)]
pub enum DenialOverrideOutcome {
    /// The approval reached the agent's turn or a follow-up started.
    Delivered,
    /// The provider took the approval but the follow-up could not be confirmed.
    ContinuationFailed(DriverError),
}

/// Tell an agent it may retry the approved action, as its own driver describes it.
#[must_use]
pub fn approval_retry_message(action: &str) -> String {
    format!("Permission granted for: {action}. You may now retry this command if you would like.")
}

/// The person's answer to a choice the provider holds a run on, one arm per kind of choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderChoiceAnswer {
    /// The answer to a refused turn's retry-or-edit choice.
    Refusal {
        /// The answer.
        choice: RunRefusalChoice,
    },
    /// The answer to a turn's switch-or-credits choice.
    UsageCredits {
        /// The answer.
        choice: RunUsageCreditsChoice,
    },
}

/// Params of `answer_provider_choice`: the run the choice holds and the person's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerProviderChoiceParams {
    /// The session.
    pub session_id: SessionId,
    /// The run the choice holds.
    pub run_id: RunId,
    /// The person's answer.
    pub answer: ProviderChoiceAnswer,
}

/// What answering a choice did: the provider took the answer, or the run holds no choice of that
/// kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerProviderChoiceResult {
    /// The provider took the answer.
    Answered {},
    /// The run holds no choice of that kind, because it was settled or never asked.
    NotPending {},
}

/// Params of `retry_turn_on_faster_model`: resend the turn `expected_turn_id` that the provider
/// holds for a safety check, on `model`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FasterModelRetryParams {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
    /// The provider turn the safety check holds.
    pub expected_turn_id: String,
    /// The model to resend it on.
    pub model: ProviderToken,
}

/// How a faster-model retry ended: sent again, or refused with its reason. A failure after the
/// retry was accepted is the operation's error, not an outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FasterModelRetryOutcome {
    /// Sent again.
    Applied {},
    /// Refused, because the turn is no longer the run's latest or its reply has started.
    Rejected {
        /// Why it was refused.
        rejection_reason: String,
    },
}

/// A tool call of a run's turn finished while the turn still runs: the step boundary at which the
/// run queue hands the driver every message it holds for that run, in send order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunToolBoundary {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
}

/// Why a helper is stopped; each reason gives the sentence the helper reads as its next tool use is
/// refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperStopReason {
    /// The helper's own run passed its token limit.
    TokenLimit,
    /// The daemon refused the helper's run at its setup after the provider started it.
    SetupRefused {
        /// The setup's refusal, whose cause the sentence names.
        refusal: RunSetupRefusal,
    },
    /// The person stopped the helper from the console with every other running agent; final.
    StopAll,
}

/// Params of a helper's stop: the helper whose own run stops alone while its lead goes on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperStopParams {
    /// The session.
    pub session_id: SessionId,
    /// The helper's own run.
    pub run_id: RunId,
    /// The provider's id of the helper on its lead's run.
    pub subagent_id: SubagentId,
}

/// How the provider took the stop of one helper; an error or a passed deadline is the call's `Err`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperStopOutcome {
    /// The helper was stopped for good.
    Stopped,
    /// The helper's running turn was interrupted, and its provider can continue it.
    Interrupted,
    /// The helper was found interrupted and left so.
    AlreadyInterrupted,
    /// The helper had ended, or its provider no longer holds it.
    AlreadyEnded,
}

/// Params of `reattach_helpers`: the helpers a session's tree held live before a restart, with
/// their ancestors, given parents first. The daemon owns that order, so a driver takes them as
/// given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReattachHelpersParams {
    /// The session.
    pub session_id: SessionId,
    /// The helpers, parents first.
    pub helpers: Vec<ReattachedHelper>,
}

/// One helper a driver re-attaches after a restart, as the session's tree holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReattachedHelper {
    /// The helper's newest own run, which its later turns go on.
    pub run_id: RunId,
    /// The run that run was started beneath.
    pub parent_run_id: RunId,
    /// The provider's id of the helper.
    pub subagent_id: SubagentId,
    /// The provider's id of the helper it runs under; `None` under the lead.
    pub parent_subagent_id: Option<SubagentId>,
    /// The provider's call that started its newest own run, where the provider names one.
    pub start_call_id: Option<ToolCallId>,
    /// The role the original helper start applied, even when omitted on resume.
    pub role: Option<String>,
    /// Its path in its provider's tree; `None` on a provider that keeps no tree paths.
    pub provider_path: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// The model its first start named, `None` where it named none.
    pub model_id: Option<ProviderToken>,
    /// Whether its own run was live before the restart. An ancestor included only for its place in
    /// the tree was not.
    pub was_live: bool,
    /// Whether the session's log holds its own run moved to the background, by a move no later
    /// start of it or wait of its lead on it ended.
    pub is_in_background: bool,
}

/// The binding a turn the daemon starts on a session itself runs on, and the session's agent.
#[derive(Clone)]
pub struct DaemonTurnBinding {
    /// The authority the provider must check after opening this conversation.
    pub delivery: crate::run::posture::RunDelivery,
    /// The runtime binding.
    pub binding_id: RuntimeBindingId,
    /// The agent that owns the conversation.
    pub agent_id: AgentId,
    /// The session's own bound on the steps one turn may take, read as the binding opens; `None`
    /// where the person set none.
    pub step_bound: Option<SafeInt<1>>,
}

/// Which process a daemon turn's binding may run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonTurnProcess {
    /// The session's process, opened for the turn where this daemon has none open.
    OpenWhenAbsent,
    /// Only a process this daemon has open, read under the binding's own lock: with none, the
    /// binding fails `NoProviderSession` and opens nothing.
    LiveOnly,
    /// A provider task is already handling the new turn inline. It cannot
    /// wait behind a transition that may itself be queued on that task.
    ProviderStarted,
}

/// The account a turn the daemon starts on a session with no live process is admitted against,
/// and the posture it runs at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonTurnAdmission {
    /// The account the turn's run is admitted against, which the session's process opens on.
    pub admitted_provider_account_id: ProviderAccountId,
    /// The posture the turn runs at.
    pub execution_posture: ExecutionPosture,
}

/// Why the binding of a turn the daemon starts on a session could not be opened, which ends the
/// run failed.
#[derive(Debug, thiserror::Error)]
pub enum DaemonTurnBindingError {
    /// The requested process was released or the session moved to a different provider.
    #[error(
        "session {} has no open conversation on the requested provider",
        .session_id
    )]
    NoProviderSession {
        /// The session.
        session_id: SessionId,
    },
    /// A refusal of the turn's admission or of its process's open, which a client reads by its
    /// code: a provider no driver answers, no account to run on, or a session closed.
    #[error("a turn on session {session_id} was refused")]
    Refused {
        /// The session.
        session_id: SessionId,
        /// The refusal.
        #[source]
        refusal: Box<DomainError>,
    },
    /// The session's admission failed with no refusal to read, or its turn got no place at the
    /// memory gate in time.
    #[error("a turn on session {session_id} could not be admitted")]
    NotAdmitted {
        /// The session.
        session_id: SessionId,
        /// The admission's failure.
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
    /// The session's process could not be opened or settled for the turn, or the run's binding
    /// could not be recorded.
    #[error("the binding of a turn on session {session_id} could not be opened")]
    BindingNotRecorded {
        /// The session.
        session_id: SessionId,
        /// The open's, the settle's or the store's failure.
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

/// One native call that can consume a new place in the session's agent tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeHelperStart {
    /// The session of the verified caller.
    pub session_id: SessionId,
    /// The calling run, or the session lead for a side question without a run.
    pub parent: Option<RunId>,
    /// The provider's tool call, also named by a helper start when available.
    pub call_id: String,
    /// The provider and helper id when a message can wake an existing conversation.
    pub recipient: Option<(ProviderId, String)>,
    /// The provider confirmed an exception to its own positive concurrency limit.
    /// The caller's depth, disabled delegation and ancestor limits still apply.
    pub exempt_from_parallel_limit: bool,
}

/// Held from permission to start until registration or a failed call. The normal
/// tree owns active helpers, including those recovered after a restart.
pub trait HelperOpening: std::fmt::Debug + Send + Sync {}

/// A place held until the helper enters the tree, or no place when there is no cap.
pub type HelperReservation = Result<Option<Box<dyn HelperOpening>>, DomainError>;

/// Applies the same explicit limits to native and direct starts.
pub trait HelperAdmission: Send + Sync {
    /// Refuses a start outside the caller's allowance. A message to a running
    /// helper needs no place. Drop the place if this call will no longer start.
    fn reserve_helper(&self, start: NativeHelperStart) -> BoxFuture<'_, HelperReservation>;
}

/// Opens the binding of a turn the daemon starts on a session itself; the run queue serves it.
pub trait DaemonTurnBindingResolver: Send + Sync {
    /// The gate for native calls while an explicit delegation limit is set.
    fn helper_admission(&self) -> Option<&dyn HelperAdmission>;

    /// Reserve an idle helper before consuming a one-use approval. Only called by
    /// `override_denial` under the session queue hold, never for running injections.
    fn reserve_approved_helper(&self, start: NativeHelperStart)
    -> BoxFuture<'_, HelperReservation>;

    /// The binding on the requested provider and the session's lead agent. A provider move
    /// leaves the original caller with `NoProviderSession`. Under
    /// [`DaemonTurnProcess::OpenWhenAbsent`], a session whose process this daemon has not opened
    /// is opened for the run first, as an admitted run's is:
    /// resumed where it has a conversation, else created on the account the run was admitted
    /// against, then settled, its turn first taking a place at the memory gate as an admitted
    /// run's does. Fails `Refused` with the admission's or the open's refusal, and with another
    /// error when the session cannot be admitted, placed, opened or bound, which ends the run
    /// failed.
    fn open_daemon_turn_binding(
        &self,
        run_id: RunId,
        session_id: SessionId,
        provider: ProviderId,
        process: DaemonTurnProcess,
    ) -> BoxFuture<'_, Result<DaemonTurnBinding, DaemonTurnBindingError>>;

    /// What a driver fills a daemon turn's start request with when no process of `session_id` is
    /// live: the account a new run of the session is admitted against and the posture its process
    /// runs at. Fails `Refused` when the session has no provider or account to run on, and
    /// `NotAdmitted` as a read fails.
    fn admit_daemon_turn(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<DaemonTurnAdmission, DaemonTurnBindingError>>;
}

impl HelperStopReason {
    /// The sentence the helper reads.
    #[must_use]
    pub fn sentence(&self) -> String {
        match self {
            Self::TokenLimit => {
                "You have reached your token limit. Report what you completed and what remains."
                    .to_owned()
            }
            Self::SetupRefused { refusal } if refusal.is_posture_rejection => format!(
                "Stopped: this session's permission level cannot run right now, because {}. \
                 Report what you did and stop.",
                refusal.cause
            ),
            Self::SetupRefused { refusal } => format!(
                "Stopped: the run could not be set up, because {}. Report what you did and stop.",
                refusal.cause
            ),
            Self::StopAll => {
                "Stopped: the person stopped this agent from the console. It will not \
                 be resumed; stop now."
                    .to_owned()
            }
        }
    }
}
