//! The message queue: every message the person sends waits here until the agent takes it at its
//! next step. The lead has one queue and each child its own; every queue verb but the send takes
//! `childHandle` to reach a child's queue, whose messages arrive through `agent.childRun.steer`.
//! Also the `agent.queueItem.*` event payloads and the frame `agent.queueItem.subscribe` sends.

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use strum::{EnumDiscriminants, IntoStaticStr, VariantArray};

use self::hand_back::{AgentQueueItemHandedBackPayload, QueueItemHandBackReason};
use self::moved::UserMessageMovedPayload;
use self::refusals::{
    AgentQueueItemChangeRefusedDetails, AgentQueueItemChangeRefusedReason,
    ProviderProcessEndedDetails, SessionMessageTooLargeDetails,
};
use self::summary::{
    AgentQueueItemListRequest, AgentQueueItemListResponse, AgentQueueItemSubscribeRequest,
    LeadTurnRetry, QueueItemSummary, RunQueueStreamChange, RunQueueStreamFrame,
};
use crate::agent::definition::binding::ProviderToken;
use crate::agent::provider_binding::SwitchId;
use crate::agent::tree::ChildHandle;
use crate::artifacts::attachment_reference::{AttachmentReferenceList, MessageAttachmentSummary};
use crate::artifacts::id::ArtifactId;
use crate::cloud::CloudTaskLink;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::internal::branded::branded_uuid_id;
use crate::method::KeyedRequest;
use crate::place::WslPlace;
use crate::plan::PlanId;
use crate::provider::driver::compaction::CompactionNotApplied;
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::question::QuestionId;
use crate::repo::mount::WorkspaceId;
use crate::run::id::RunId;
use crate::session::controls::methods::{PermissionLevel, SessionMode};
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::voice::MessageOrigin;
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::{
    FreeFormText, NON_BLANK_NUL_FREE_PATTERN, NonEmptyText, NulFreeText, is_blank,
};
use crate::wire::{Never, literal};

pub mod hand_back;
pub mod moved;
pub mod refusals;
pub mod summary;

branded_uuid_id! {
    /// Identifies one queued message.
    QueueItemId
}

/// Where a queued message stands: waiting, sent to the run, replaced, canceled, never sent, or
/// handed back to the person as a failed send.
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
pub enum QueueItemState {
    /// Waiting for the agent's next step.
    Queued,
    /// Taken by the run.
    Admitted,
    /// Replaced by an edit or a retry.
    Superseded,
    /// Removed.
    Canceled,
    /// Taken but never delivered.
    NotDelivered,
    /// Refused by the provider and handed back to the person as a failed send.
    HandedBack,
}

/// Why a taken message was never delivered, tagged on `kind`: it waited past the daemon's own
/// delivery timeout, its delivery failed outright, the person's own `UserPromptSubmit` hook
/// refused it after the provider was handed it, with the hook's words where it gave any, or a held
/// compaction was refused or failed, as the compaction's own answer says it. Either way it can be
/// sent again.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    garde::Validate,
    EnumDiscriminants,
)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
#[strum_discriminants(
    name(QueueItemNotDeliveredKind),
    doc = "Why a taken message was never delivered, spelled as its reason's `kind` tag.",
    derive(Hash, Serialize, Deserialize, IntoStaticStr, VariantArray),
    serde(rename_all = "camelCase"),
    strum(serialize_all = "camelCase")
)]
pub enum QueueItemNotDeliveredReason {
    /// A message that waited past the delivery timeout; a held compaction has no time limit.
    TimedOut {},
    /// Its delivery failed.
    Failed {
        /// Why it failed.
        cause: QueueItemDeliveryFailureCause,
        /// The provider's own words for the failure, unchanged, where it gave any.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
    /// The person's own `UserPromptSubmit` hook refused it.
    RefusedByHook {
        /// The hook's own answer, absent where it gave none.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        words: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
    /// The held compaction did not compact.
    NotCompacted {
        /// Its refusal or failure, with the provider's words where it gave any.
        compaction: CompactionNotApplied,
    },
}

/// Why a waiting item's delivery failed, as a closed cause its row words for itself.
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
pub enum QueueItemDeliveryFailureCause {
    /// Its run's start failed before the provider took it.
    StartFailed,
    /// Its interrupted run's continue failed before the provider took it.
    ContinueFailed,
    /// Its hand to the running turn failed before the provider took it.
    HandFailed,
    /// Its take-back from the provider failed, so the provider may still hold it.
    NotReturned,
    /// The run it waited for was stopped, and nothing holds it to send again.
    RunStopped,
    /// The held compaction's call failed before the provider answered it.
    CompactionCallFailed,
    /// After a restart, the provider's record of its run could not be read.
    ProviderRecordUnreadable,
}

/// Words: text that is never blank, such as a helper's ask or a plan message's opening.
pub type MessageContent = FreeFormText<{ usize::MAX }>;

/// The text of a message the person sends: its words, blank only on a message that carries at
/// least one file.
pub type MessageText = NulFreeText<{ usize::MAX }>;

/// The words a message's `text` holds, `None` where it is blank, as on a message of files alone.
pub fn read_message_words(text: &MessageText) -> Option<MessageContent> {
    MessageContent::new(text.as_str().to_owned()).ok()
}

/// One skill a send picked: its front-matter name and its folder, as `skill.list` gives them. A
/// provider that takes a skill as its own input item receives the `SKILL.md` path its own skill
/// list gives for that name in that folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueuedSkillPick {
    /// The skill's front-matter name.
    pub name: FreeFormText<FILE_PATH_MAX_LEN>,
    /// The skill's folder.
    pub folder_path: FilesystemPath,
    /// The distribution that owns the selected folder. Shared files have no distribution.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
}

/// A live session mentioned by the person, preserving its spelling through later name changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionMention {
    /// The session to link to.
    pub session_id: SessionId,
    /// The exact @name, including a distinguishing id when names coincide.
    pub text: MessageContent,
}

/// The destination a draft confirmed. An omitted control must still match its activation value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FirstSendDestination {
    /// The lead binding event returned by session creation.
    pub lead_sequence: SafeInt<0>,
    /// Only the switch accepted for this draft's own edit may be pending.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SwitchId")]
    pub pending_switch_id: Option<SwitchId>,
    /// The access the person explicitly selected.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PermissionLevel")]
    pub permission_level: Option<PermissionLevel>,
    /// The mode the person explicitly selected.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionMode")]
    pub session_mode: Option<SessionMode>,
}

/// Sends one message to the lead, whether a turn is running or not (`agent.queueItem.create`). A
/// message holds words or at least one file: its `content` is blank only beside a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|request: &Self, (): &()| {
    check_words_or_a_file(&request.content, request.attachments.as_ref())
}))]
#[schemars(transform = add_words_or_a_file_rule)]
pub struct AgentQueueItemCreateRequest {
    /// The session.
    pub session_id: SessionId,
    /// Retry this failed lead turn. Only the same words, files, skills, repository and speed
    /// are accepted, except for the standard speed offered after a flex failure.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "LeadTurnRetry")]
    pub retry_turn: Option<LeadTurnRetry>,
    /// For the draft's own first message, checked in the write that accepts it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FirstSendDestination")]
    pub first_send: Option<FirstSendDestination>,
    /// Another session to deliver to instead; the message arrives there as its own row.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub to: Option<SessionId>,
    /// Sessions mentioned in the words, apart from the addressee.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<SessionMention>,
    /// Relative paths picked in the text, for display only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_mentions: Vec<FilesystemPath>,
    /// Binds the run a send starts to its repository.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkspaceId")]
    pub workspace_id: Option<WorkspaceId>,
    /// A send again under the same key answers what the first saved. A retry's key is the failed
    /// message's id, so a second press answers as the first did.
    pub client_idempotency_key: ClientUuid,
    /// The words; blank only where `attachments` holds a file.
    pub content: MessageText,
    /// The message's files in staging order; one the daemon cannot deliver stays, marked.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AttachmentReferenceList")]
    pub attachments: Option<AttachmentReferenceList>,
    /// Each skill picked from the composer's `/` and `$` list, in the order picked. The daemon
    /// refuses a pick the provider's own skill list, where it keeps one, does not name in that
    /// folder.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<QueuedSkillPick>")]
    pub skills: Option<Vec<QueuedSkillPick>>,
    /// Edits this waiting message in place: it keeps its place and the old item reads
    /// `superseded`. Naming a message not delivered, with its own words, is a retry that queues
    /// its words and files again as a new message at the queue's end. Naming a review not
    /// delivered queues the same review, the words unread, and naming a plan message not delivered,
    /// with its own words, queues the same plan message; carrying `attachments`, `skills`,
    /// `answersQuestionId` or `outputSpeedForTurn` beside either is refused
    /// `agent.queueItem.changeRefused`, `retryExtras`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QueueItemId")]
    pub replaces_queue_item_id: Option<QueueItemId>,
    /// The question this send answers, one the agent does not wait for; the daemon copies it onto
    /// the `user.message.sent` row it writes, which marks the question answered.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QuestionId")]
    pub answers_question_id: Option<QuestionId>,
    /// The output-speed level this send's turn alone runs at, the agent's own level staying as it
    /// is: `Use standard` after a turn failed for want of flex capacity sends the standard level.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub output_speed_for_turn: Option<ProviderToken>,
}

impl KeyedRequest for AgentQueueItemCreateRequest {}

/// Refuses a message of the person's whose `content` is blank and whose `attachments` hold no
/// file: a message holds words or at least one file.
pub(crate) fn check_words_or_a_file(
    content: &MessageText,
    attachments: Option<&AttachmentReferenceList>,
) -> garde::Result {
    let has_file = attachments.is_some_and(|attachments| !attachments.0.is_empty());
    if has_file || !is_blank(content.as_str()) {
        Ok(())
    } else {
        Err(garde::Error::new(
            "a message holds words or at least one file",
        ))
    }
}

/// States [`check_words_or_a_file`] in a message's schema: without a file in `attachments`, its
/// `content` holds words.
pub(crate) fn add_words_or_a_file_rule(schema: &mut Schema) {
    schema.insert(
        "if".into(),
        serde_json::json!({
            "type": "object",
            "properties": { "attachments": { "type": "array", "minItems": 1 } },
            "required": ["attachments"],
        }),
    );
    schema.insert(
        "else".into(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "pattern": NON_BLANK_NUL_FREE_PATTERN },
            },
        }),
    );
}

/// What a plan message is for: building the plan in its own session, or seeding the fresh session
/// a plan was handed to as its first turn.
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
pub enum PlanMessageKind {
    /// Builds the plan in its own session.
    Build,
    /// Seeds the fresh session the plan was handed to.
    Seed,
}

impl PlanMessageKind {
    /// The public words of a plan message, also used for retry. Provider instructions stay private.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Build => "Build it",
            Self::Seed => "Build this plan.",
        }
    }
}

/// The plan a daemon-sent message carries out: the plan, what the message is for, and, on a seed,
/// the planning session it came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanMessage {
    /// The plan.
    pub plan_id: PlanId,
    /// What the message is for.
    pub kind: PlanMessageKind,
    /// The fresh session's copy of the plan, before rewriting it for the provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ArtifactId")]
    pub seed_artifact_id: Option<ArtifactId>,
    /// The planning session, on a seed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub source_session_id: Option<SessionId>,
}

/// One held answer in the person's message. Its prompt stays visible when the question
/// has left the loaded window. The answer itself lives only in the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionAnswerPage {
    /// The question as asked.
    pub prompt: NonEmptyText,
    /// Newlines within this answer, excluding the separator between answers.
    pub line_breaks: SafeInt<0>,
}

/// The `user.message.sent` payload: the person's message as a transcript row, written when the
/// daemon accepts the send. `origin` marks the words a voice call heard, `answers_question_id` is
/// the answered mark of the question a message answers, `plan_message` marks a message the daemon
/// sent for a plan's verdict, and `cloud_task` marks a message sent to the provider's cloud.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserMessageSentPayload {
    /// Files in staging order, with enough information to draw the row without opening each file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessageAttachmentSummary>,
    /// The session.
    pub session_id: SessionId,
    /// The session names that resolved when the person sent these words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<SessionMention>,
    /// Relative paths picked in the text, for display only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_mentions: Vec<FilesystemPath>,
    /// The queued message, where the send went through the queue.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QueueItemId")]
    pub queue_item_id: Option<QueueItemId>,
    /// The client's queue send key in this session, absent on daemon sends and unqueued answers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ClientUuid")]
    pub client_idempotency_key: Option<ClientUuid>,
    /// The run it was sent toward.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub run_id: Option<RunId>,
    /// Repeats the envelope's actor.
    pub actor: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The device that sent it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DeviceId")]
    pub device_id: Option<DeviceId>,
    /// The words; blank on a message of files alone.
    pub message: MessageText,
    /// What the message reads as wherever its first words stand: its first words, or for a
    /// message of files alone what it carries and how many, such as `Attached image`.
    pub first_words: MessageContent,
    /// Where the words came from when no one typed them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "MessageOrigin")]
    pub origin: Option<MessageOrigin>,
    /// The question it answers; absent on every other message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QuestionId")]
    pub answers_question_id: Option<QuestionId>,
    /// The prompts that belong with a held answer. Queued answers quote them in their words.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<QuestionAnswerPage>")]
    pub answer_pages: Option<Vec<QuestionAnswerPage>>,
    /// The plan it carries out, on a message the daemon sent for a plan's verdict; absent on every
    /// other message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PlanMessage")]
    pub plan_message: Option<PlanMessage>,
    /// The cloud work it started and the account that runs it, on a message sent to the provider's
    /// cloud, which the agent never received; absent on every other message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CloudTaskLink")]
    pub cloud_task: Option<CloudTaskLink>,
}

literal! {
    /// The state `agent.queueItem.created` records.
    pub enum QueueItemQueuedState = "queued";
    /// The state `agent.queueItem.admitted` records.
    pub enum AgentQueueItemAdmittedState = "admitted";
    /// The state `agent.queueItem.superseded` records.
    pub enum AgentQueueItemSupersededState = "superseded";
    /// The state `agent.queueItem.canceled` records, and a removal answers.
    pub enum AgentQueueItemCanceledState = "canceled";
    /// The state `agent.queueItem.notDelivered` records.
    pub enum AgentQueueItemNotDeliveredState = "notDelivered";
}

/// Declares the payload of one `agent.queueItem.*` event: the item, the state it entered, and the
/// members that state adds. Each refuses another state and the members of another event.
macro_rules! queue_item_event_payload {
    ($($(#[doc = $doc:literal])+ $name:ident($state:ty) { $($members:tt)* })+) => {$(
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub struct $name {
            /// The session.
            pub session_id: SessionId,
            /// The item.
            pub queue_item_id: QueueItemId,
            /// The state the item entered.
            pub state: $state,
            $($members)*
        }
    )+};
}

pub(crate) use queue_item_event_payload;

queue_item_event_payload! {
    /// The `agent.queueItem.created` payload: a message entered the queue. The words stay on
    /// `user.message.sent`.
    AgentQueueItemCreatedPayload(QueueItemQueuedState) {}
    /// The `agent.queueItem.admitted` payload: the run that took the message, which can differ from
    /// the run its `user.message.sent` was sent toward.
    AgentQueueItemAdmittedPayload(AgentQueueItemAdmittedState) {
        /// The run that took it.
        pub run_id: RunId,
    }
    /// The `agent.queueItem.superseded` payload: the item that replaced the message.
    AgentQueueItemSupersededPayload(AgentQueueItemSupersededState) {
        /// The item that replaced it.
        pub replaced_by_queue_item_id: QueueItemId,
    }
    /// The `agent.queueItem.canceled` payload: the message was removed.
    AgentQueueItemCanceledPayload(AgentQueueItemCanceledState) {}
    /// The `agent.queueItem.notDelivered` payload: the message was taken and never delivered, and
    /// why.
    AgentQueueItemNotDeliveredPayload(AgentQueueItemNotDeliveredState) {
        /// Why it was never delivered.
        pub not_delivered_reason: QueueItemNotDeliveredReason,
    }
}

/// Declares a queue item's view as a union on `state`: every arm repeats the given members, only
/// the `notDelivered` arm carries, and always carries, the daemon's reason, and only the
/// `handedBack` arm why the provider refused the message.
macro_rules! queue_item_by_state {
    ($(#[$meta:meta])+ $name:ident { $($members:tt)* }) => {
        #[derive(
            Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
        )]
        $(#[$meta])+
        #[serde(
            tag = "state",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        pub enum $name {
            /// Waiting for the agent's next step.
            Queued {
                $($members)*
                /// Only a not-delivered item carries a reason.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                not_delivered_reason: Option<Never>,
                /// Only a handed-back item carries why.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                handed_back_reason: Option<Never>,
            },
            /// Taken by the run.
            Admitted {
                $($members)*
                /// Only a not-delivered item carries a reason.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                not_delivered_reason: Option<Never>,
                /// Only a handed-back item carries why.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                handed_back_reason: Option<Never>,
            },
            /// Replaced by an edit or a retry.
            Superseded {
                $($members)*
                /// Only a not-delivered item carries a reason.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                not_delivered_reason: Option<Never>,
                /// Only a handed-back item carries why.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                handed_back_reason: Option<Never>,
            },
            /// Removed.
            Canceled {
                $($members)*
                /// Only a not-delivered item carries a reason.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                not_delivered_reason: Option<Never>,
                /// Only a handed-back item carries why.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                handed_back_reason: Option<Never>,
            },
            /// Taken and never delivered.
            NotDelivered {
                $($members)*
                /// Why it was never delivered.
                not_delivered_reason: QueueItemNotDeliveredReason,
                /// Only a handed-back item carries why.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                handed_back_reason: Option<Never>,
            },
            /// Refused by the provider and handed back to the person as a failed send.
            HandedBack {
                $($members)*
                /// Only a not-delivered item carries a reason.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                not_delivered_reason: Option<Never>,
                /// Why the provider refused it.
                handed_back_reason: QueueItemHandBackReason,
            },
        }
    };
}

pub(crate) use queue_item_by_state;

queue_item_by_state! {
    /// The queued item, as a send, a child's steer or a review's start answers, and, when a send
    /// again under the same key answers one whose delivery failed, the daemon's reason, or one the
    /// provider refused, why.
    AgentQueueItemCreateResponse {
        /// The item.
        queue_item_id: QueueItemId,
        /// When it was queued.
        #[garde(dive)]
        created_at: WireInstant,
    }
}

/// Removes a waiting message, from the lead's queue or, with `childHandle`, a child's
/// (`agent.queueItem.cancel`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentQueueItemCancelRequest {
    /// The item.
    pub queue_item_id: QueueItemId,
    /// The child whose queue holds it; absent for the lead's.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildHandle")]
    pub child_handle: Option<ChildHandle>,
}

/// The canceled message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentQueueItemCancelResponse {
    /// The item.
    pub queue_item_id: QueueItemId,
    /// Always `canceled`.
    pub state: AgentQueueItemCanceledState,
}

/// Puts a queue's waiting messages in a new order (`agent.queueItem.reorder`): the full order,
/// naming each waiting item once. The daemon refuses a list that does not name exactly the items
/// still waiting, and answers the queue in its new order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentQueueItemReorderRequest {
    /// The session.
    #[garde(skip)]
    pub session_id: SessionId,
    /// The child whose queue to reorder; absent for the lead's.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildHandle")]
    #[garde(skip)]
    pub child_handle: Option<ChildHandle>,
    /// The new order, each waiting item once.
    #[garde(dive)]
    pub queue_item_ids: UniqueList<QueueItemId, 1, { usize::MAX }>,
}

/// The TypeScript module of the message queue.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "run/queue",
    doc: "The message queue: every message the person sends waits here until the agent takes it \
          at its next step. Also the `agent.queueItem.*` event payloads and the \
          frame `agent.queueItem.subscribe` sends.",
    definitions: &[
        Definition::read::<QueueItemId>(),
        Definition::read::<QueueItemState>(),
        Definition::read::<QueueItemDeliveryFailureCause>(),
        Definition::read::<QueueItemNotDeliveredReason>(),
        Definition::read::<QueueItemHandBackReason>(),
        Definition::read::<SessionMention>(),
        Definition::read::<QueuedSkillPick>(),
        Definition::read::<FirstSendDestination>(),
        Definition::read::<LeadTurnRetry>(),
        Definition::read::<AgentQueueItemCreateRequest>(),
        Definition::read::<PlanMessageKind>(),
        Definition::read::<PlanMessage>(),
        Definition::read::<QuestionAnswerPage>(),
        Definition::read::<UserMessageSentPayload>(),
        Definition::read::<UserMessageMovedPayload>(),
        Definition::read::<AgentQueueItemCreatedPayload>(),
        Definition::read::<AgentQueueItemAdmittedPayload>(),
        Definition::read::<AgentQueueItemSupersededPayload>(),
        Definition::read::<AgentQueueItemCanceledPayload>(),
        Definition::read::<AgentQueueItemNotDeliveredPayload>(),
        Definition::read::<AgentQueueItemHandedBackPayload>(),
        Definition::read::<AgentQueueItemCreateResponse>(),
        Definition::read::<AgentQueueItemListRequest>(),
        Definition::read::<QueueItemSummary>().checked(),
        Definition::read::<AgentQueueItemListResponse>(),
        Definition::read::<RunQueueStreamChange>(),
        Definition::read::<RunQueueStreamFrame>(),
        Definition::read::<AgentQueueItemSubscribeRequest>(),
        Definition::read::<AgentQueueItemCancelRequest>(),
        Definition::read::<AgentQueueItemCancelResponse>(),
        Definition::read::<AgentQueueItemReorderRequest>(),
        Definition::read::<AgentQueueItemChangeRefusedReason>(),
        Definition::read::<AgentQueueItemChangeRefusedDetails>(),
        Definition::read::<SessionMessageTooLargeDetails>(),
        Definition::read::<ProviderProcessEndedDetails>(),
    ],
    constants: refusals::TS_CONSTANTS,
    method_tables: &[],
};

impl ListKey for QueueItemId {
    type Key = Self;

    fn list_key(&self) -> Self {
        *self
    }

    // An id carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

#[cfg(test)]
mod tests;
