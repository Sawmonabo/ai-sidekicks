//! A queue's items as a pending row draws them: `agent.queueItem.list`'s read and answer, each
//! kind of item's summary by its state, and the changes `agent.queueItem.subscribe` streams.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::hand_back::QueueItemHandBackReason;
use super::{
    MessageText, PlanMessage, QueueItemId, QueueItemNotDeliveredReason, QueueItemState,
    QueuedAgentPick, QueuedSkillPick, SessionMention, queue_item_by_state,
};
use crate::agent::definition::binding::ProviderToken;
use crate::agent::tree::ChildHandle;
use crate::artifacts::attachment_reference::MessageAttachmentSummary;
use crate::free_form_string::FilesystemPath;
use crate::jsonrpc::streaming::stream_frame;
use crate::repo::mount::WorkspaceId;
use crate::run::id::RunId;
use crate::session::controls::methods::SessionReviewTarget;
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::wire::Never;
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;

/// The newest turn of the current lead, guarded against a new turn or a conversation cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeadTurnRetry {
    /// The lead that took the person's messages.
    pub run_id: RunId,
    /// The version on the failure or the held turn.
    pub expected_run_version: SafeInt<0>,
}

/// Reads a queue, the lead's or, with `childHandle`, a child's, in the daemon's order
/// (`agent.queueItem.list`): the items in `state` when it is given, else every item waiting or not
/// delivered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentQueueItemListRequest {
    /// The session.
    pub session_id: SessionId,
    /// Instead of a queue, read the messages of this held or failed turn in prompt order.
    /// Empty if it is no longer current. Takes neither a child nor a state.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "LeadTurnRetry")]
    pub retry_turn: Option<LeadTurnRetry>,
    /// The child whose queue to read; absent for the lead's.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildHandle")]
    pub child_handle: Option<ChildHandle>,
    /// The state to read.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QueueItemState")]
    pub state: Option<QueueItemState>,
}

/// Declares one kind of queue item's view, inlined into `QueueItemSummary`'s arm: a union on
/// `state` whose every arm repeats the members each kind carries, then the kind's own.
macro_rules! queue_item_summary_by_state {
    ($(#[doc = $doc:literal])+ $name:ident { $($members:tt)* }) => {
        queue_item_by_state! {
            $(#[doc = $doc])+
            #[schemars(inline)]
            $name {
                /// The item.
                id: QueueItemId,
                /// The client's send key in this session, absent on daemon sends.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ClientUuid")]
                client_idempotency_key: Option<ClientUuid>,
                /// Its place in its queue's order, lowest first.
                position: SafeInt<0>,
                $($members)*
                /// Whether `Send now` marked it and no later order moved it off first place.
                is_sent_now: bool,
                /// When it was queued.
                #[garde(dive)]
                created_at: WireInstant,
                /// When it last changed.
                #[garde(dive)]
                updated_at: WireInstant,
            }
        }
    };
}

queue_item_summary_by_state! {
    /// One queued message, as a pending row draws it: its words and files, its place in its
    /// queue's order (lowest first, an edit taking the place of the message it replaced), the
    /// child whose queue holds it (absent on the lead's), and, once its delivery has failed, the
    /// daemon's reason.
    QueueMessageSummary {
        /// The words; blank on a message of files alone.
        content: MessageText,
        /// The exact session names and identities chosen with these words.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mentions: Vec<SessionMention>,
        /// Relative paths picked in the text, for display only.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        file_mentions: Vec<FilesystemPath>,
        /// A waiting message can still be edited with its original, unused selection.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        agents: Vec<QueuedAgentPick>,
        /// The person's original skill picks, in composer order.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Vec<QueuedSkillPick>")]
        skills: Option<Vec<QueuedSkillPick>>,
        /// The speed selected for this message alone.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderToken")]
        output_speed_for_turn: Option<ProviderToken>,
        /// The workspace selected for the turn.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkspaceId")]
        workspace_id: Option<WorkspaceId>,
        /// Each of the message's files in staging order as the daemon holds it, or marked where its
        /// stored copy no longer reads.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Vec<MessageAttachmentSummary>")]
        attachments: Option<Vec<MessageAttachmentSummary>>,
        /// The child whose queue holds it; absent on the lead's.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ChildHandle")]
        child_handle: Option<ChildHandle>,
    }
}

queue_item_summary_by_state! {
    /// A review of the session's changes waiting on the lead's queue as the session's next item,
    /// as a pending row draws it: what it covers, its place in the queue's order, and, once its
    /// start has failed, the daemon's reason. Its report lands as the agent's reply.
    QueueReviewSummary {
        /// What the review covers.
        target: SessionReviewTarget,
    }
}

queue_item_summary_by_state! {
    /// The person's compaction waiting on the lead's queue for the turn before it to end, as a
    /// pending row draws it: its place in the queue's order, whether the daemon is asking the
    /// provider for it now, and, once it was refused or failed, the daemon's reason.
    QueueCompactionSummary {
        /// Whether the daemon is asking the provider for it now, which no removal, reorder or edit
        /// takes; `false` on every state but `queued`.
        is_compacting: bool,
    }
}

queue_item_summary_by_state! {
    /// A message the daemon sent for a plan's verdict, waiting on the lead's queue, as a pending
    /// row draws it: the plan it carries out, its place in the queue's order, and, once its
    /// delivery has failed, the daemon's reason.
    QueuePlanMessageSummary {
        /// The transcript label to send on retry, without the provider's instructions.
        content: MessageText,
        /// The plan it carries out.
        plan_message: PlanMessage,
    }
}

/// One queue item as a pending row draws it, tagged on `kind`: a message the person sent, the
/// provider's own review queued as the session's next item, the person's compaction held behind a
/// running turn, or a message the daemon sent for a plan's verdict; each also tagged on `state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum QueueItemSummary {
    /// A message.
    Message(#[garde(dive)] QueueMessageSummary),
    /// A review.
    Review(#[garde(dive)] QueueReviewSummary),
    /// A compaction.
    Compaction(#[garde(dive)] QueueCompactionSummary),
    /// A plan message.
    PlanMessage(#[garde(dive)] QueuePlanMessageSummary),
}

/// A queue's items in the daemon's order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentQueueItemListResponse {
    /// The items.
    #[garde(dive)]
    pub items: Vec<QueueItemSummary>,
}

/// One change on a queue's stream: the item as it now stands, and the cursor of the
/// `agent.queueItem.*` event that changed it, or, for a reorder, which no event records, the
/// session's newest cursor when the change went out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunQueueStreamChange {
    /// Where the change stands in the session's log.
    #[garde(skip)]
    pub cursor: EventCursor,
    /// The item as it now stands.
    #[garde(dive)]
    pub item: QueueItemSummary,
}

stream_frame! {
    /// One notify of `agent.queueItem.subscribe`: the queue's changes since the previous frame.
    pub struct RunQueueStreamFrame(RunQueueStreamChange);
}

/// Opens a queue's stream, the lead's or, with `childHandle`, a child's
/// (`agent.queueItem.subscribe`). With `after_cursor`, the stream first sends each item that
/// changed after that cursor and every item still waiting, as it now stands, then follows live;
/// without it, it follows from now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentQueueItemSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
    /// The child whose queue to follow; absent for the lead's.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildHandle")]
    pub child_handle: Option<ChildHandle>,
    /// The cursor to catch up from.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub after_cursor: Option<EventCursor>,
}
