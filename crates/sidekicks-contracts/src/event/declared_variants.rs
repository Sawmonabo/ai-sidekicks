//! The payloads of the session events this module declares itself: event compaction and agent
//! and tool activity, with the members the append path owns on every body-bearing payload.
//!
//! An agent or tool row's body lives outside the canonical bytes, in the stored row's content,
//! always whole; its payload carries only the body's length and how it is stored, and a reader
//! pairs the two. The strict payloads refuse a spliced body. `contentType` is the producer's; the
//! length and the encoding are the append path's, which refuses a producer that sends either.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::event::envelope::{
    EventOccurredAt, SourceEpoch, SourcePosition, check_epoch_stamp, epoch_stamp_dependent_required,
};
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::machine::id::MachineId;
use crate::provider::tool_call::{ToolCallAction, ToolCallId};
use crate::run::id::RunId;
use crate::session::id::SessionId;
use crate::transcript::row::TranscriptOmittedPatch;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::voice::MessageOrigin;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;
use crate::wire::{Never, True};

/// How a stored body's bytes are encoded when they are not its UTF-8 as it is: a body of 1 KiB or
/// more is compressed, and its payload names the encoding so a reader decodes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContentEncoding {
    /// A zstd stream of one frame per page of text.
    Zstd,
}

ts_constants! {
    /// The payload key carrying the stored body's UTF-8 byte length.
    pub const CONTENT_LENGTH_PAYLOAD_KEY: &str = "contentLength";
    /// The payload key naming the stored body's encoding, present only on a compressed body.
    pub const CONTENT_ENCODING_PAYLOAD_KEY: &str = "contentEncoding";
    /// The transcript's labels for tool calls that ended without a result.
    TOOL_CALL_END_LABELS = ToolCallEndCause::VARIANTS.iter()
        .map(|&cause| (<&str>::from(cause), cause.label()))
        .collect::<std::collections::BTreeMap<_, _>>();
}

/// Refuses a deleted range that ends before it starts.
fn ends_at_or_after_its_start(from_seq: SafeInt<0>, to_seq: SafeInt<0>) -> garde::Result {
    if from_seq <= to_seq {
        Ok(())
    } else {
        Err(garde::Error::new(
            "a deleted range starts at or before its end",
        ))
    }
}

/// One session a deletion removed, with the range of its rows the deletion deleted. Each end is a
/// `sequence` value and takes the envelope's ceiling, so it names the row it points at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionEventCompactedRemovedSession {
    /// The session removed.
    pub session_id: SessionId,
    /// The first sequence deleted.
    pub from_seq: SafeInt<0>,
    /// The last sequence deleted; at or after `fromSeq`.
    #[garde(custom(|to_seq: &SafeInt<0>, (): &()| {
        ends_at_or_after_its_start(self.from_seq, *to_seq)
    }))]
    #[schemars(extend("minimum" = { "$data": "1/fromSeq" }))]
    pub to_seq: SafeInt<0>,
}

/// The `session.event.compacted` payload: one receipt per removed session, committed in the
/// transaction that deletes its rows, naming that session and the range of rows deleted. It is
/// written only when the session had rows. The daemon writes it under its own sentinel session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionEventCompactedPayload {
    /// The machine whose daemon ran the deletion.
    pub machine_id: MachineId,
    /// The deletion's correlation id: opaque, with no fixed format.
    pub operation_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// When the deletion ran; the envelope's own instant, repeated in the payload.
    #[garde(dive)]
    pub occurred_at: EventOccurredAt,
    /// Every session removed, with its deleted range.
    #[garde(dive)]
    pub removed_sessions: BoundedVec<SessionEventCompactedRemovedSession, 1, { usize::MAX }>,
}

/// A payload whose events may carry a body kept apart from it: one declared through
/// `with_machine_content_descriptor!`, or a union of such payloads.
pub(crate) trait MachineContentDescriptor {}

/// Declares a body-bearing payload: the struct as written, followed by the two members the append
/// path owns, `contentLength` and `contentEncoding`, each optional because a row may have no body
/// and a small body is stored as it is. The struct's attributes come with it and include
/// `#[garde(allow_unvalidated)]`.
macro_rules! with_machine_content_descriptor {
    ($(#[$meta:meta])* pub struct $name:ident { $($members:tt)* }) => {
        $(#[$meta])*
        pub struct $name {
            $($members)*
            /// The stored body's UTF-8 byte length.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "crate::wire::integer::SafeInt<0>")]
            pub content_length: Option<$crate::wire::integer::SafeInt<0>>,
            /// How the stored body is encoded, present only when it is compressed.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "crate::event::declared_variants::ContentEncoding")]
            pub content_encoding: Option<$crate::event::declared_variants::ContentEncoding>,
        }

        impl $crate::event::declared_variants::MachineContentDescriptor for $name {}
    };
}

pub(crate) use with_machine_content_descriptor;

/// Declares one arm of the agent output payload with the members both arms repeat.
macro_rules! agent_output_arm {
    ($(#[$meta:meta])* $name:ident { $($arm:tt)* }) => {
        $crate::event::declared_variants::with_machine_content_descriptor! {
            $(#[$meta])*
            pub struct $name {
                /// The session.
                pub session_id: SessionId,
                /// The provider's own id of the message this piece belongs to, the same on every
                /// piece, so a reader can rejoin a message the wire delivered in pieces.
                pub provider_message_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
                /// The body's media type, set by the producer and never by the append path.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
                pub content_type: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
                $($arm)*
            }
        }
    };
}

/// Which content block of a provider's message a piece belongs to: a reply sends its text, its
/// reasoning and its tool calls as blocks of one message, and a retried response may reuse the
/// message's id. Pieces join one row only when their message and block are the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderBlock {
    /// The block's index within its message, as the provider numbers it.
    pub index: SafeInt<0>,
    /// Which response under the message's id the block belongs to, from 1.
    pub attempt: SafeInt<1>,
}

impl ProviderBlock {
    /// The block `index` of response `attempt` under its message's id; `None` out of range.
    pub fn new(index: u64, attempt: u64) -> Option<Self> {
        Some(Self {
            index: SafeInt::new(index)?,
            attempt: SafeInt::new(attempt)?,
        })
    }
}

agent_output_arm! {
    /// An agent row of a run: every agent row but a voice call's spoken answer. It takes
    /// the epoch stamp.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[schemars(inline)]
    #[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
    RunAgentOutputPayload {
        /// The run the row belongs to.
        pub run_id: RunId,
        /// The content block of its provider message the piece belongs to; present on every run's
        /// piece.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderBlock")]
        pub provider_block: Option<ProviderBlock>,
        /// Never present: only a voice call's answer carries an origin.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub origin: Option<Never>,
        /// The execution epoch a late row is attributed to; comes with `sourcePosition`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SourceEpoch")]
        #[garde(custom(|epoch: &Option<SourceEpoch>, (): &()| {
            check_epoch_stamp(*epoch, self.source_position, true)
        }))]
        pub source_epoch: Option<SourceEpoch>,
        /// The run position the row occupies within its epoch; comes with `sourceEpoch`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SourcePosition")]
        pub source_position: Option<SourcePosition>,
    }
}

agent_output_arm! {
    /// A voice call's spoken answer, which comes outside any run, so it names no run and takes no
    /// epoch stamp.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[schemars(inline)]
    VoiceAgentOutputPayload {
        /// Always `voice`.
        pub origin: MessageOrigin,
        /// Never present: a voice call's answer comes outside any run.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub run_id: Option<Never>,
        /// Never present: a spoken answer lands whole.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub provider_block: Option<Never>,
        /// Never present: the stamp is run-local.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub source_epoch: Option<Never>,
        /// Never present: the stamp is run-local.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub source_position: Option<Never>,
    }
}

/// The payload of `agent.message.sent` and `agent.thinking.updated`: a run's row, or a voice
/// call's spoken answer, which alone names no run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum AgentOutputPayload {
    /// A run's row.
    Run(#[garde(dive)] RunAgentOutputPayload),
    /// A voice call's spoken answer.
    Voice(#[garde(dive)] VoiceAgentOutputPayload),
}

/// Both arms are declared with the content members.
impl MachineContentDescriptor for AgentOutputPayload {}

/// Why the provider could not obtain advice. Codes keep the provider's spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdvisorUnavailableReason {
    /// The request used its allowance of consultations.
    MaxUsesExceeded,
    /// The request rate was too high.
    TooManyRequests,
    /// The service was overloaded.
    Overloaded,
    /// The prompt exceeded the advisor's limit.
    PromptTooLong,
    /// The consultation ran out of time.
    ExecutionTimeExceeded,
    /// The advisor was unavailable.
    Unavailable,
    /// The provider supplied no recognized reason.
    Unknown,
}

macro_rules! advisor_outcome {
    ($(#[$doc:meta] $kind:ident),+ $(,)?) => {
        /// The provider's result for a native advisor call. Readable text lives in the body.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
        pub enum AdvisorOutcome {
            $(
                #[$doc]
                $kind {
                    /// Only an unavailable advisor carries a reason code.
                    #[serde(
                        default,
                        skip_serializing_if = "Option::is_none",
                        deserialize_with = "crate::wire::present"
                    )]
                    #[schemars(with = "Never")]
                    reason: Option<Never>,
                },
            )+
            /// The consultation returned an error.
            Unavailable {
                /// The provider's reason for the error.
                reason: AdvisorUnavailableReason,
            },
        }
    };
}

advisor_outcome! {
    /// The provider returned readable advice.
    Advice,
    /// The provider withheld the advice.
    Sealed,
    /// The advisor declined. The body may hold an explanation.
    Declined,
}

/// A native advisor consultation, identified even when the provider omits its model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdvisorCall {
    /// The model attached to this consultation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub model: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// Present only on a confirmed result.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AdvisorOutcome")]
    pub outcome: Option<AdvisorOutcome>,
}

/// Why a tool call ended with no result.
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
pub enum ToolCallEndCause {
    /// A restart of the background service ended the call; it reads `Service restarted`.
    DaemonRestart,
    /// The person stopped the service while the call ran; it reads `Service stopped`.
    DaemonStop,
    /// The provider's process ended while the service ran on.
    ProcessExit,
    /// The server's reply was lost or it could no longer identify the task.
    OutcomeUnknown,
    /// No result came and no one asked: the task was stopped, a saved ending cancelled it, or the
    /// provider's background list dropped it.
    Stopped,
}

impl ToolCallEndCause {
    /// What an interrupted caller must know before it considers repeating the tool.
    pub const OUTCOME_UNKNOWN_WARNING: &'static str = "Outcome unknown. Check before retrying.";

    /// The label used by transcript rows and whole-session Find.
    pub const fn label(self) -> &'static str {
        match self {
            Self::DaemonRestart => "Service restarted",
            Self::DaemonStop => "Service stopped",
            Self::ProcessExit => "Process exited",
            Self::OutcomeUnknown => "Outcome unknown",
            Self::Stopped => "Stopped",
        }
    }
}

type ToolArgumentSummary = BoundedVec<FreeFormText<EVENT_FIELD_MAX_LEN>, 1, EVENT_FIELD_MAX_LEN>;

/// Declares a tool call row's payload: the struct as written, between the members every tool row
/// shares, its session, run and tool name first and the epoch stamp last, with the stamp's rule and
/// its schema twin, then the body members of `with_machine_content_descriptor!`.
macro_rules! tool_call_payload {
    ($(#[$meta:meta])* pub struct $name:ident { $($members:tt)* }) => {
        $crate::event::declared_variants::with_machine_content_descriptor! {
            $(#[$meta])*
            #[derive(
                Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
            )]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            #[garde(allow_unvalidated)]
            #[garde(custom(|payload: &Self, (): &()| {
                check_epoch_stamp(payload.source_epoch, payload.source_position, true)
            }))]
            #[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
            pub struct $name {
                /// The session.
                pub session_id: SessionId,
                /// The run the call belongs to.
                pub run_id: RunId,
                /// The tool's name; required, since a row with no name cannot be attributed and
                /// the append path cannot add it.
                pub tool_name: FreeFormText<EVENT_FIELD_MAX_LEN>,
                /// The shared `PascalCase` tool word, when its name yields one.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
                pub tool_word: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
                /// The provider's separate server label, absent for the app's own tools.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
                pub mcp_server_label: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
                /// What the call does and to what. After invocation, only where a later
                /// row supplies a subject the opening could not name.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ToolCallAction")]
                pub action: Option<ToolCallAction>,
                $($members)*
                /// The execution epoch a late row is attributed to; comes with `sourcePosition`.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "SourceEpoch")]
                pub source_epoch: Option<SourceEpoch>,
                /// The run position the row occupies within its epoch; comes with `sourceEpoch`.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "SourcePosition")]
                pub source_position: Option<SourcePosition>,
            }
        }
    };
}

/// Declares a payload of a tool call's opening or close: `tool_call_payload!` with the call's id,
/// its duration and the files its body names, each optional, before the struct's own members.
macro_rules! tool_activity_payload {
    ($(#[$meta:meta])* pub struct $name:ident { $($members:tt)* }) => {
        tool_call_payload! {
            $(#[$meta])*
            pub struct $name {
                /// Ordered argument parts for a call without a more specific action subject.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ToolArgumentSummary")]
                pub tool_argument_summary: Option<ToolArgumentSummary>,
                /// Only for a native operation on the issuing agent's task list.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "True")]
                pub task_list: Option<True>,
                /// Only for a native advisor consultation.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "AdvisorCall")]
                pub advisor: Option<AdvisorCall>,
                /// The provider's id of the call.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ToolCallId")]
                pub tool_call_id: Option<ToolCallId>,
                /// The task whose ending closed a background call. Absent on invocation.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
                pub task_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
                /// How long the call took, in milliseconds.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "SafeInt<0>")]
                pub duration_ms: Option<SafeInt<0>>,
                /// The producer names each changed file and its patch's UTF-8 size in order.
                /// The patch read pages the indexed files independently of any printed text.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "BoundedVec<TranscriptOmittedPatch, 0, { usize::MAX }>")]
                pub omitted_patches: Option<BoundedVec<TranscriptOmittedPatch, 0, { usize::MAX }>>,
                $($members)*
            }
        }
    };
}

tool_activity_payload! {
    /// The payload of `agent.toolCall.invoked` and `agent.toolCall.completed`; the call's
    /// arguments or result body is kept apart from it. It takes the epoch stamp.
    pub struct ToolActivityPayload {
        /// The completion's body holds the tool's printed output alongside separately indexed
        /// patches. A patch-only completion's body reconstructs its file list.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        pub patch_output: Option<True>,
    }
}

tool_activity_payload! {
    /// The payload of `agent.toolCall.failed`, whose error body is kept apart from it; `endCause`
    /// is present only when the call ended with no result, and names why. A row with no body reads
    /// its cause's label (`Stopped`, `Process exited`, `Service restarted`, `Service stopped`); any
    /// body is the provider's own reason, never the task's name.
    pub struct ToolCallFailedPayload {
        /// Why the call ended with no result; absent when the call failed with a result.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ToolCallEndCause")]
        pub end_cause: Option<ToolCallEndCause>,
    }
}

tool_call_payload! {
    /// The payload of `agent.toolCall.backgrounded`: the provider moved the call to the background
    /// and answered the model with a stand-in naming its task, which is the row's body.
    /// The server can identify a reused call id. Other heading fields carry only
    /// facts first supplied or corrected after invocation.
    pub struct ToolCallBackgroundedPayload {
        /// The provider's id of the call.
        pub tool_call_id: ToolCallId,
        /// The provider's id of the background task the call became.
        pub task_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
        /// The verified replacement arguments. Null clears an earlier summary and
        /// absence retains it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "serde_with::rust::double_option"
        )]
        #[schemars(with = "crate::wire::NullableSchema<ToolArgumentSummary>")]
        pub tool_argument_summary: Option<Option<ToolArgumentSummary>>,
        /// Whether the task outlives a restart of the background service.
        pub survives_restart: bool,
    }
}

impl ToolActivityPayload {
    /// The call's failure payload, without a successful completion's printed-output marker.
    /// A call that ended without a result carries its cause.
    pub fn into_failed(self, end_cause: Option<ToolCallEndCause>) -> ToolCallFailedPayload {
        ToolCallFailedPayload {
            session_id: self.session_id,
            run_id: self.run_id,
            tool_name: self.tool_name,
            tool_word: self.tool_word,
            task_list: self.task_list,
            advisor: self.advisor,
            mcp_server_label: self.mcp_server_label,
            tool_argument_summary: self.tool_argument_summary,
            action: self.action,
            tool_call_id: self.tool_call_id,
            task_id: self.task_id,
            duration_ms: self.duration_ms,
            omitted_patches: self.omitted_patches,
            end_cause,
            source_epoch: self.source_epoch,
            source_position: self.source_position,
            content_length: self.content_length,
            content_encoding: self.content_encoding,
        }
    }
}

/// The TypeScript module of the payloads declared here.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "event/declared-variants",
    doc: "The payloads of the session events this module declares itself: event compaction and \
          agent and tool activity.",
    definitions: &[
        Definition::read::<ContentEncoding>(),
        Definition::read::<SessionEventCompactedRemovedSession>(),
        Definition::read::<SessionEventCompactedPayload>(),
        Definition::read::<ProviderBlock>(),
        Definition::read::<RunAgentOutputPayload>(),
        Definition::read::<VoiceAgentOutputPayload>(),
        Definition::read::<AgentOutputPayload>(),
        Definition::read::<AdvisorUnavailableReason>(),
        Definition::read::<AdvisorOutcome>(),
        Definition::read::<AdvisorCall>(),
        Definition::read::<ToolActivityPayload>(),
        Definition::read::<ToolCallEndCause>(),
        Definition::read::<ToolCallFailedPayload>(),
        Definition::read::<ToolCallBackgroundedPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
