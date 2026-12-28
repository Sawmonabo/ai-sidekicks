//! Messages between sessions. A delivery has one id from its first send through its reply, even
//! when the receiver continues after a restart.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::git::hosting::ChangeRequestIdentity;
use crate::internal::branded::branded_uuid_id;
use crate::provider::tool_call::ToolCallId;
use crate::release_manifest::Sha256Hex;
use crate::run::id::RunId;
use crate::session::controls::methods::PermissionLevel;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::web_address::HttpsAddress;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

branded_uuid_id! {
    /// One session's incoming webhook grant. Never a session or a reply address.
    SessionWebhookId
}

/// Distinguishes the kinds of sender even on status updates without a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionMessageOrigin {
    /// A hosted session with its own transcript.
    Hosted,
    /// A peer in a terminal.
    Terminal,
    /// A session whose address is scoped to another registered computer.
    Remote,
    /// A session-specific subscription without a reply route.
    Webhook,
    /// Automatic follow-up for an explicitly watched pull or merge request.
    RequestWatch,
}

/// A relay's external data. The receiving subscription supplies the source, never the relay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionWebhookEvent {
    /// One exact event name the person selected.
    pub event: FreeFormText<64>,
    /// Untrusted plain text.
    pub body: FreeFormText<8192>,
    /// An external link, opened only on an explicit press.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HttpsAddress<2048>")]
    pub link: Option<HttpsAddress<2048>>,
}

/// What a delivery carries into the receiving session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionMessageKind {
    /// Another session's message.
    Message {
        /// The sender's words.
        body: String,
        /// The sender's permission level when sent.
        sender_level: PermissionLevel,
        /// The reply chain the message carries on, oldest first.
        hop_chain: Vec<String>,
    },
    /// A bounded event from a verified subscription, never a request from the person.
    Webhook(SessionWebhookEvent),
    /// Grouped updates from a watched request, without any approval or reply route.
    RequestUpdate {
        /// The exact linked request even after the session changes branches.
        request: ChangeRequestIdentity,
        /// The watcher's bounded summary of changes.
        body: FreeFormText<2048>,
        /// Binds this event to the hosting viewer, watch and receiving session. Unsent work
        /// follows that session's account choice without exposing account IDs in the transcript.
        binding: Sha256Hex,
    },
    /// A turn's answer, which starts no further exchange.
    Answer {
        /// The turn's final reply or failure.
        body: String,
    },
    /// A background call's notification, delivered verbatim to its own conversation.
    TaskResult {
        /// The task's status line and result.
        body: String,
    },
    /// The end of a wait whose call returned before the answer.
    WakeUp(SessionWaitEnd),
    /// A reminder in the receiving session's own time zone.
    Reminder {
        /// The local time and zone at which the session set it.
        #[schemars(with = "String")]
        set_at: jiff::Zoned,
        /// The local time and zone it was due.
        #[schemars(with = "String")]
        due_at: jiff::Zoned,
        /// The words the session wrote itself.
        note: String,
    },
}

/// How an awaited session ended the wait on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "outcome", rename_all = "camelCase", deny_unknown_fields)]
pub enum SessionWaitEnd {
    /// The session was deleted before it could answer.
    Deleted {},
    /// No session matches the address.
    NotFound {},
    /// It finished the turn the wait was on.
    Finished {
        /// Its answer.
        answer: String,
    },
    /// It needs the person.
    NeedsPerson {
        /// What it is asking the person.
        what: String,
    },
    /// The turn failed, or the read of how it ended was refused.
    Failed {
        /// The provider's own words where it gave them.
        notice: String,
    },
}

/// What the daemon knows of one delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionMessageState {
    /// Waiting for the receiver to continue.
    Queued,
    /// The receiver's driver accepted it.
    Sent,
    /// The receiver took it into a turn.
    Delivered,
    /// Waiting for the receiver's permission.
    Held,
    /// The receiver or its provider refused it.
    Refused,
    /// The delivery ended without the receiver taking it.
    NotDelivered,
    /// The turn it started answered.
    Replied,
}

/// One side of a message's progress. The sender's first event holds the delivery a paused
/// receiver reads back. A receiver sees the words when queued or when taken into a turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the wire records independent facts about the sender, target and delivery"
)]
pub struct SessionMessageUpdatedPayload {
    /// The message id, supplied by its provider for an incoming terminal message.
    pub message_id: String,
    /// The original sender address, interpreted only according to `sender_origin`.
    pub source_session_id: String,
    /// Whether the caller is waiting for an answer.
    pub waiting: bool,
    /// Which sender owns this address and whether a reply is possible.
    pub sender_origin: SessionMessageOrigin,
    /// A terminal receives the message through the provider's own address.
    pub is_terminal_target: bool,
    /// The receiver's conversation in its original provider home and execution place.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub receiver_conversation: Option<SessionId>,
    /// The receiver took this message as the opening of a turn.
    pub starts_turn: bool,
    /// The receiving run, retained on the sender for recovery of an unfinished turn.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub receiver_run_id: Option<RunId>,
    /// The exact hosted turn opened by peer messages alone, when the driver could verify it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub receiver_turn_number: Option<SafeInt<1>>,
    /// A terminal provider's own turn identifier, for looking up its answer after restart.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub turn_record: Option<String>,
    /// The receiving session.
    pub target_session_id: SessionId,
    /// The sending session's name at send time.
    pub source_name: String,
    /// The receiving session's name at send time.
    pub target_name: String,
    /// The receiving lead's pause held this submission until resume.
    /// A queue alone does not establish the reason for a delay.
    pub queued_for_resume: bool,
    /// The delivery's current state.
    pub state: SessionMessageState,
    /// Files staged in the receiver, in order.
    pub attachments: Vec<FilesystemPath>,
    /// The words on their first appearance.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionMessageKind")]
    pub content: Option<SessionMessageKind>,
    /// The refusal or failure, where the provider gave one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub reason: Option<String>,
    /// The run on this side of the exchange, when known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub run_id: Option<RunId>,
    /// The sending tool call, on the originating side.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ToolCallId")]
    pub tool_call_id: Option<ToolCallId>,
    /// A composer's send resets the pair even if delivery has to wait for a resume.
    pub by_person: bool,
}

/// A person ended an exchange, written once on each session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionExchangeEndedPayload {
    /// The other session.
    pub peer_session_id: SessionId,
    /// Its name when interrupted.
    pub peer_name: String,
    /// The messages between the two sessions that were still waiting.
    pub undelivered_message_count: SafeInt<0>,
    /// The run interrupted here, absent on an idle session.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub run_id: Option<RunId>,
    /// The open turn at the interruption, even when its provider confirms the end later.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub turn_number: Option<SafeInt<1>>,
}

/// The session message events and the contents each side reads.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/messaging",
    doc: "Delivery of messages between sessions and the end of an exchange.",
    definitions: &[
        Definition::read::<SessionWebhookId>(),
        Definition::read::<SessionMessageOrigin>(),
        Definition::read::<SessionWebhookEvent>(),
        Definition::read::<SessionMessageKind>(),
        Definition::read::<SessionWaitEnd>(),
        Definition::read::<SessionMessageState>(),
        Definition::read::<SessionMessageUpdatedPayload>(),
        Definition::read::<SessionExchangeEndedPayload>(),
    ],
    constants: &[],
    method_tables: &[],
};
