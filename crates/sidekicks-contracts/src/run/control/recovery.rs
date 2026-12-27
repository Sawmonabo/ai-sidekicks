//! The disagreement between the provider's record and the desktop, and the person's decision.

use crate::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::release_manifest::Sha256Hex;
use crate::run::id::RunId;
use crate::run::subagent::SubagentId;
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::session::restore::{
    SessionRestoreOutcome, SessionRestorePreviewResponse, SessionRestoreStops, SessionRestoreTarget,
};
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::text::{FreeFormText, NonEmptyText};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What the service found when it compared the resumed conversation with the session's record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RunRecoveryQuestion {
    /// The provider kept steps the session lacks, including one that may have changed files.
    ProviderAhead {
        /// Opening message of the last agreed turn, or the start of the log before any agreement.
        anchor_cursor: EventCursor,
        /// When the discrepancy is within a recorded turn, cut before its opening instead.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "EventCursor")]
        cut_before_cursor: Option<EventCursor>,
    },
    /// Both histories are preserved while the person chooses how to continue.
    TerminalChanged {
        /// The provider's last surviving entry on the original conversation.
        terminal_tip: FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>,
        /// Fingerprint of the record and the compared desktop position.
        revision: FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>,
        /// New terminal turns on that branch.
        terminal_turns: SafeInt<0>,
    },
    /// The provider's record ends before the session's last turns.
    DaemonAhead {
        /// How many turns are missing from the provider's context.
        missing_turns: SafeInt<1>,
    },
}

/// The question a resumed run is waiting for a person to answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunRecoveryRequestedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The halted run or the completed run holding the original binding.
    pub run_id: RunId,
    /// The provider whose record differs.
    pub provider: ProviderId,
    /// The affected native conversation, absent on the lead.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SubagentId")]
    pub subagent_id: Option<SubagentId>,
    /// Why the provider cannot remove just the extra work.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub undo_unavailable: Option<NonEmptyText>,
    /// Which record is ahead and where.
    pub question: RunRecoveryQuestion,
}

/// A question delivered on the run stream, including after reconnect. Its event id
/// stays the same when a current-state replay carries the newest stream cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunRecoveryPrompt {
    /// Original request event.
    pub question_id: ClientUuid,
    /// The exact stored question.
    pub recovery: AgentRunRecoveryRequestedPayload,
    /// An interrupted undo or hand-over can only retry that action.
    pub interrupted: bool,
}

/// A range the provider's record lacks, up to this event, exclusive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunRecoveryStepsUnseenPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run the rows belong to.
    pub run_id: RunId,
    /// The provider whose record lacks these steps.
    pub provider: ProviderId,
    /// First event outside the agent's context, inclusive.
    pub from_sequence: SafeInt<0>,
}

/// The person's answer when a resumed conversation and the service's record disagree. Provider
/// ahead: `keepProvider` keeps what it did, `undoToAgreed` cuts back to where both agree.
/// Service ahead: `continueProvider` goes on from the provider's record, `handOver` starts a new
/// conversation with the hand-over brief.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RunRecoveryChoice {
    /// Keep what the provider did.
    KeepProvider,
    /// Cut back to where both agree.
    UndoToAgreed,
    /// Go on from the provider's record.
    ContinueProvider,
    /// Start a new conversation with the hand-over brief.
    HandOver,
}

/// Read the effects of undoing to the point held by this question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentRunRecoveryPreviewRequest {
    /// The run whose history diverged.
    pub run_id: RunId,
    /// Original request event.
    pub question_id: ClientUuid,
}

/// What the question would undo now, with the revision the person can accept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentRunRecoveryPreviewResponse {
    /// The agreed position selected by the service.
    pub target: SessionRestoreTarget,
    /// The same effects and stops as an ordinary undo to that position.
    #[garde(dive)]
    pub preview: SessionRestorePreviewResponse,
    /// Digest of the request event id, position and entire preview.
    pub preview_digest: Sha256Hex,
}

/// Consent to exactly one reviewed undo, with shared files left out by default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunRecoveryUndo {
    /// Covers the reviewed file comparisons and the work that would stop.
    pub preview_digest: Sha256Hex,
    /// The person opted in to restoring other sessions' changes in that preview.
    pub include_also_changed: bool,
    /// When a restart was offered, the full set of stops the person agreed to.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRestoreStops")]
    pub restart_stops: Option<SessionRestoreStops>,
}

/// Answers the recovery question a restart left a run halted on (`agent.run.recovery.resolve`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend(
    "if" = { "properties": { "choice": { "const": "undoToAgreed" } } },
    "then" = { "properties": { "undo": true }, "required": ["undo"] },
    "else" = { "not": { "required": ["undo"] } },
))]
pub struct AgentRunRecoveryResolveRequest {
    /// The run.
    pub run_id: RunId,
    /// The event the person answered, unchanged by a reconnect.
    pub question_id: ClientUuid,
    /// A terminal answer addresses only the reviewed pair of histories.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
    pub revision: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// The person's answer.
    pub choice: RunRecoveryChoice,
    /// Required only when the person chose to undo.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunRecoveryUndo")]
    #[garde(custom(|undo: &Option<RunRecoveryUndo>, (): &()| {
        if undo.is_some() == (self.choice == RunRecoveryChoice::UndoToAgreed) {
            Ok(())
        } else {
            Err(garde::Error::new("only an undo needs a reviewed preview"))
        }
    }))]
    pub undo: Option<RunRecoveryUndo>,
}

/// A decision can settle a run, return a composed undo or require fresh consent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum AgentRunRecoveryResolveResponse {
    /// A choice other than undo settled the question.
    Resolved {
        /// The run after settlement.
        #[garde(dive)]
        run: super::AgentRunControlResponse,
    },
    /// The previous preview no longer describes the effects. Nothing moved.
    PreviewChanged {
        /// The current review of the same question.
        #[garde(dive)]
        review: Box<AgentRunRecoveryPreviewResponse>,
    },
    /// Includes any partial effects or a request to agree to a restart.
    Undo {
        /// The ordinary restore result, including any returned draft.
        #[garde(dive)]
        result: Box<SessionRestoreOutcome>,
    },
}

/// The payload of `agent.run.recovery.resolved`: which choice settled the question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunRecoveryResolvedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
    /// The answer that settled it.
    pub choice: RunRecoveryChoice,
}

/// A historical boundary and the native counts reported for imported messages.
/// It has no proven billing identity and never enters live pricing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHistory {
    /// Last imported position on the original conversation.
    pub tip: FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>,
    /// Uncached input tokens, when known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub input: Option<SafeInt<0>>,
    /// Input read from cache tokens, when known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub cache_read: Option<SafeInt<0>>,
    /// Input written to cache tokens, when known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub cache_write: Option<SafeInt<0>>,
    /// Output tokens, when known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub output: Option<SafeInt<0>>,
}

/// Steps recovered after restart or complete historical turns added on return from a terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunRecoveryStepsAddedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
    /// Optional boundary of the historical turns committed in this import.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TerminalHistory")]
    pub terminal: Option<TerminalHistory>,
    /// The number of recovered steps or terminal turns.
    pub count: SafeInt<1>,
    /// The provider whose record they came from.
    pub provider: ProviderId,
}
