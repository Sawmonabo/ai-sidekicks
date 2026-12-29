//! The `queue_items` rows: the statements that write them, each guarded so a change decided from a
//! stale read is refused whole, and the reads of a queue in its order. A row is never deleted while
//! its session is kept; a message's words, and a plan message's, ride its payload beside its
//! `user.message.sent` row.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::artifacts::attachment_reference::AttachmentReferenceList;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::question::{PickedLabels, QuestionId};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::WorkspaceId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::run::queue::hand_back::QueueItemHandBackReason;
use sidekicks_contracts::run::queue::{
    MessageText, PlanMessage, PlanMessageKind, QueueItemId, QueueItemNotDeliveredReason,
    QueueItemState, QueuedAgentPick, QueuedSkillPick, SessionMention,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};

use crate::agent_tree::store::read_child_handle;
use crate::create::hand_off::seed_not_admitted_sql;
use crate::directory::lookups::ENDED_SESSION_STATES_SQL;
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;

use self::hand_back::{hand_back_bindings, read_hand_back_reason};
use self::not_delivered::{read_reason, reason_bindings, unpaired_reason};

pub mod bridge;
mod bridge_task;
pub mod dispatch;
pub mod hand_back;
mod insert;
mod lead_run;
pub mod limits;
mod message;
mod not_delivered;
pub mod order;
pub mod plan_message;
pub mod quota;
pub mod send_now;
pub mod staged_set;
pub mod summary;
#[cfg(any(test, feature = "test-support"))]
pub mod test_items;

pub use self::bridge_task::{AgentMessageRoute, BridgeTask};
pub use self::insert::insert_queue_item_statement;
pub(crate) use self::lead_run::{
    NO_NEWER_CURRENT_LEAD_RUN_SQL, no_continue_waiting_statement,
    no_turn_holding_lead_run_statement, take_over_interrupted_statement,
};
pub use self::lead_run::{
    continue_waiting_statement, current_failed_lead_statement,
    current_interrupted_lead_run_statement, no_live_lead_run_statement,
};

/// The columns every read of an item selects, in the order `record_of` reads them.
pub const COLUMNS: &str = "id, session_id, state, not_delivered_reason, payload, \
    target_run_id, child_handle, position, client_idempotency_key, created_at, updated_at, \
    send_now_id, not_delivered_words, not_compacted, handed_back_reason, handed_back_length, \
    not_delivered_cause, device_id";

/// The columns `COLUMNS` names; a read's own column follows them.
pub const COLUMN_COUNT: usize = 18;

/// An item's order within its queue: by place, and an edit's superseded item after its
/// replacement.
pub const QUEUE_ORDER: &str = "ORDER BY position, created_at DESC, id";

// A workflow opening has neither a handle nor a lead run. Only its admission reads it.
const PUBLIC_ITEM_SQL: &str = "(queue_items.child_handle IS NOT NULL OR NOT EXISTS (
    SELECT 1 FROM runs WHERE run_id = queue_items.target_run_id AND parent_run_id IS NOT NULL))";

// Provider delivery and insertion order include instructions from another agent.
static DELIVERY_TARGET_SQL: LazyLock<String> =
    LazyLock::new(|| format!("queue_items.child_handle IS @child_handle AND {PUBLIC_ITEM_SQL}"));

/// Only a person's words belong in the editable queue. The lead also exposes
/// reviews and compactions, which have no device.
pub static QUEUE_TARGET_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND (queue_items.device_id IS NOT NULL OR
         (@child_handle IS NULL AND json_type(queue_items.payload, '$.agentMessage') IS NULL
           AND json_type(queue_items.payload, '$.quota') IS NULL))",
        *DELIVERY_TARGET_SQL
    )
});

static LEAVE_QUEUED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE queue_items
    SET state = @to, continue_at_version = NULL,
      not_delivered_reason = @reason, not_delivered_words = @words,
      not_compacted = @not_compacted, handed_back_reason = @handed_back_reason,
      handed_back_length = @handed_back_length, not_delivered_cause = @cause, updated_at = @now
  WHERE id = @id AND state = '{}'",
        <&'static str>::from(QueueItemState::Queued)
    )
});

// A message read not delivered that the agent took after all.
static ADMIT_UNDELIVERED_SQL: LazyLock<String> =
    LazyLock::new(|| leave_not_delivered_sql(QueueItemState::Admitted));

// A message read not delivered that a retry sends again.
static SUPERSEDE_UNDELIVERED_SQL: LazyLock<String> =
    LazyLock::new(|| leave_not_delivered_sql(QueueItemState::Superseded));

// A message read not delivered and withdrawn once what it carried out ended.
static CANCEL_UNDELIVERED_SQL: LazyLock<String> =
    LazyLock::new(|| leave_not_delivered_sql(QueueItemState::Canceled));

static RETARGET_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE queue_items SET target_run_id = @run_id, updated_at = @now,
      continue_at_version = NULL, payload = COALESCE(@followup, payload)
  WHERE id = @id AND state = '{}'
    AND (@followup IS NULL OR (
        session_id = @session AND device_id = @device
        AND target_run_id = json_extract(@followup, '$.followup.childRunId')
        AND child_handle = json_extract(@followup, '$.followup.childHandle')
        AND target_run_id <> @run_id
        AND json_type(payload, '$.followup') IS NULL
        AND json_type(payload, '$.agentMessage') IS NULL
        AND provider_message_id IS NULL AND delivery_retry IS NULL))",
        <&'static str>::from(QueueItemState::Queued)
    )
});

static PLACE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE queue_items SET position = @position, updated_at = @now
  WHERE id = @id AND state = '{}'",
        <&'static str>::from(QueueItemState::Queued)
    )
});

static RUN_LIVE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM runs WHERE run_id = @run_id AND state NOT IN ({})",
        *RUN_TERMINAL_STATES_SQL
    )
});

// A fresh session must open with its seed. The recorder inserts a candidate before checking
// this guard, so the seed itself passes and any earlier send rolls back. An outstanding
// withdrawal also blocks a retry, including after an archive whose task has yet to run.
static SESSION_TAKES_MESSAGES_SQL: LazyLock<String> = LazyLock::new(|| {
    let seed = plan_message::plan_message_item_sql(
        "item",
        "hand_off.plan_id",
        &format!("'{}'", <&'static str>::from(PlanMessageKind::Seed)),
    );
    format!(
        "SELECT 1 FROM sessions WHERE id = @session_id AND state NOT IN ({}) AND {}
           AND NOT EXISTS (
             SELECT 1 FROM session_hand_offs AS hand_off
              WHERE hand_off.session_id = @session_id
                AND ((hand_off.end_requested = 1 AND {})
                  OR (hand_off.seed_queued = 0 AND NOT EXISTS (
                  SELECT 1 FROM queue_items AS item
                   WHERE item.session_id = @session_id
                     AND item.client_idempotency_key = hand_off.client_idempotency_key
                     AND {seed}))))",
        *ENDED_SESSION_STATES_SQL,
        sidekicks_store::events::session::ownership::writable_sql("@session_id"),
        seed_not_admitted_sql("hand_off"),
    )
});

// Recover publicly addressed messages only at the writable owner.
static SESSIONS_WITH_UNSTARTED_WAITING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT pending.session_id FROM (SELECT queue_items.session_id
  FROM queue_items JOIN runs ON runs.run_id = queue_items.target_run_id
  WHERE queue_items.state = '{}' AND {PUBLIC_ITEM_SQL}
    AND runs.state IN ('{}', {})
  UNION SELECT session_id FROM queue_limit_releases WHERE consumed=0) AS pending
  WHERE {}",
        <&'static str>::from(QueueItemState::Queued),
        <&'static str>::from(RunState::Queued),
        *RUN_TERMINAL_STATES_SQL,
        sidekicks_store::events::session::ownership::writable_sql("pending.session_id"),
    )
});

static WAITING_TARGETS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT runs.run_id FROM queue_items \
         JOIN runs ON runs.run_id = queue_items.target_run_id
      WHERE queue_items.session_id = ? AND queue_items.state = '{}'
        AND {PUBLIC_ITEM_SQL}
      ORDER BY runs.run_id",
        <&'static str>::from(QueueItemState::Queued)
    )
});

static SELECT_BY_ID_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {COLUMNS} FROM queue_items WHERE id = ?"));

static SELECT_QUEUE_ITEM_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {COLUMNS} FROM queue_items WHERE id = @id AND {}",
        *QUEUE_TARGET_SQL
    )
});

static SELECT_BY_KEY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {COLUMNS}, request_digest FROM queue_items \
         WHERE session_id = ? AND client_idempotency_key = ?"
    )
});

static SELECT_QUEUE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {COLUMNS} FROM queue_items
  WHERE session_id = @session_id AND {}
    AND (state = @state OR (@state IS NULL AND state IN ({})))
  {QUEUE_ORDER}",
        *QUEUE_TARGET_SQL,
        sql_list_of(
            [QueueItemState::Queued, QueueItemState::NotDelivered].map(<&'static str>::from)
        )
    )
});

/// The queued messages that target one run, bound to its id at the one `?`, in queue order; a
/// write that must find none uses it as its guard.
pub(crate) static SELECT_WAITING_FOR_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {COLUMNS} FROM queue_items
  WHERE target_run_id = ? AND state = '{}'
  {QUEUE_ORDER}",
        <&'static str>::from(QueueItemState::Queued)
    )
});

static SELECT_PUBLIC_WAITING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {COLUMNS} FROM queue_items
  WHERE target_run_id = ? AND state = '{}' AND {PUBLIC_ITEM_SQL}
  {QUEUE_ORDER}",
        <&'static str>::from(QueueItemState::Queued)
    )
});

/// A person's message can join a running or continued turn. A build instruction can join a
/// running Build turn on a capable driver. Reviews and hand-off seeds open their own runs.
/// Compaction waits for the turn to end and opens no run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum QueueItemBody {
    /// A message.
    Message(QueueMessageBody),
    /// The provider's own review.
    Review {
        /// What the review covers.
        target: SessionReviewTarget,
    },
    /// The person's compaction of the session's conversation.
    Compaction {},
    /// A message the daemon sends for a plan's verdict.
    PlanMessage {
        /// The plan it carries out and what it is for.
        plan_message: PlanMessage,
        /// The instruction the driver receives.
        text: plan_message::PlanPrompt,
        /// Only a retry takes its key from the client sending into this session.
        is_retry: bool,
    },
}

impl QueueItemBody {
    /// A one-shot continuation from the app must open its own turn and can never steer.
    pub fn is_quota_continuation(&self) -> bool {
        self.as_message()
            .is_some_and(|message| message.quota.is_some())
    }

    /// A fresh session's seed stays in place until its run takes it or the hand-off ends.
    pub fn is_hand_off_seed(&self) -> bool {
        self.hand_off_seed().is_some()
    }

    /// The seed identity an opening checks against the hand-off's destination.
    pub fn hand_off_seed(&self) -> Option<&PlanMessage> {
        let Self::PlanMessage {
            plan_message, text, ..
        } = self
        else {
            return None;
        };
        (plan_message.kind == PlanMessageKind::Seed
            || matches!(text, plan_message::PlanPrompt::Seed { .. }))
        .then_some(plan_message)
    }

    /// The person's message the item carries, `None` for a review, a compaction or a plan message.
    pub fn as_message(&self) -> Option<&QueueMessageBody> {
        match self {
            Self::Message(message) => Some(message),
            Self::Review { .. } | Self::Compaction {} | Self::PlanMessage { .. } => None,
        }
    }
}

/// Instructions to the agent that owns a native helper. The person's own words stay on
/// the helper's queue and in its transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelperFollowup {
    /// Only the provider that owns the native helper can receive this instruction.
    pub provider: ProviderId,
    /// The helper receiving the words.
    pub child_handle: ChildHandle,
    /// Its last run, whose transcript takes the message.
    pub child_run_id: RunId,
    /// Whether the helper belongs to the session lead's provider conversation.
    pub through_lead: bool,
    /// The instruction only the provider reads.
    pub instruction: MessageText,
}

/// What a queued message carries: the words and what rides with them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueMessageBody {
    /// The words; blank on a message of files alone.
    pub content: MessageText,
    /// The exact session names and identities chosen with these words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<SessionMention>,
    /// Relative paths picked for display in the message, never opened or attached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_mentions: Vec<FilesystemPath>,
    /// The person's explicit choices, limited to this message and its own caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_picks: Vec<QueuedAgentPick>,
    /// A native helper reached through the conversation that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followup: Option<Box<HelperFollowup>>,
    /// Present on a task another agent opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_task: Option<Box<BridgeTask>>,
    /// Agent discussion has no device or user event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_message: Option<Box<AgentMessageRoute>>,
    /// Only the app can authorize a one-shot continuation on a recovered payer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<RunId>,
    /// The message's files in staging order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<AttachmentReferenceList>,
    /// Store only the person's selections. The provider resolves its files on the
    /// conversation receiving this message, and Stop can restore the original picks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_picks: Option<Vec<QueuedSkillPick>>,
    /// The question it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers_question_id: Option<QuestionId>,
    /// A queued answer's exact picks, checked against the recorded options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked_labels: Option<PickedLabels>,
    /// The output-speed level its turn alone runs at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_speed_for_turn: Option<ProviderToken>,
    /// The repository the run it starts binds to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
}

/// Where a queued message stands, as its row holds it: only a message never delivered carries,
/// and always carries, the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedQueueItemState {
    /// Waiting for the agent's next step.
    Queued,
    /// Taken by the run.
    Admitted,
    /// Replaced by an edit or a retry.
    Superseded,
    /// Removed.
    Canceled,
    /// Taken but never delivered.
    NotDelivered {
        /// Why it was never delivered.
        reason: QueueItemNotDeliveredReason,
    },
    /// Refused by the provider and handed back to the person.
    HandedBack {
        /// Why the provider refused it.
        reason: QueueItemHandBackReason,
    },
}

/// One queued message as its row holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueItemRecord {
    /// The item.
    pub id: QueueItemId,
    /// The session whose queue holds it.
    pub session_id: SessionId,
    /// A person's messages name their device. A peer's instruction never does.
    pub device_id: Option<DeviceId>,
    /// Where it stands.
    pub state: RecordedQueueItemState,
    /// What it carries.
    pub body: QueueItemBody,
    /// The run the message goes to; absent on an orchestration-authored item.
    pub target_run_id: Option<RunId>,
    /// The child whose queue holds it; absent on the lead's queue.
    pub child_handle: Option<ChildHandle>,
    /// Its place in its queue's order, lowest first.
    pub position: SafeInt<0>,
    /// The deduplication key. Use `QueueItemBody::client_send_key` to expose it to a client.
    pub client_idempotency_key: Option<ClientUuid>,
    /// When it was queued.
    pub created_at: WireInstant,
    /// When it last changed.
    pub updated_at: WireInstant,
    /// The id the answer of the person's `Send now` that marked it to go ahead of what its
    /// provider holds carries; absent on an item no `Send now` marked.
    pub sent_now_id: Option<InterventionId>,
}

/// An item to insert. It takes the place of `replaces_queue_item_id` when it is an edit, else
/// the place after every item its queue has held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewQueueItem {
    /// The new item.
    pub id: QueueItemId,
    /// The session whose queue takes it.
    pub session_id: SessionId,
    /// What it carries.
    pub body: QueueItemBody,
    /// The run it goes to.
    pub target_run_id: RunId,
    /// A steer is addressed by handle and goes only to the run resolved for that handle.
    pub child_handle: Option<ChildHandle>,
    /// The device that sent it, absent for the daemon's own openings.
    pub device_id: Option<DeviceId>,
    /// The deduplication key. Use `QueueItemBody::client_send_key` to expose it to a client.
    pub client_idempotency_key: Option<ClientUuid>,
    /// The accepted lead or bridge request before admission or retry changed the item.
    pub request_digest: Option<Sha256Hex>,
    /// The waiting item an edit replaces.
    pub replaces_queue_item_id: Option<QueueItemId>,
    /// When it is queued.
    pub now: WireInstant,
}

/// Where a waiting message goes once it leaves `queued` other than by an edit: taken, by the run
/// named, removed, never delivered, with the reason, or handed back, with why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueItemOutcome {
    /// Taken by the run.
    Admitted {
        /// The run that took it.
        run_id: RunId,
    },
    /// Removed.
    Canceled,
    /// Never delivered.
    NotDelivered {
        /// Why.
        reason: QueueItemNotDeliveredReason,
    },
    /// Refused by the provider and handed back to the person.
    HandedBack {
        /// Why.
        reason: QueueItemHandBackReason,
    },
}

/// The state a waiting message leaves `queued` for: an outcome, or replaced by an edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueItemExit {
    /// An outcome other than an edit.
    Outcome(QueueItemOutcome),
    /// Replaced by an edit.
    Superseded,
}

/// The session's current lead run and its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentLeadRun {
    /// The run.
    pub run_id: RunId,
    /// Its state.
    pub state: RunState,
}

/// The statement that moves a waiting item out of `queued`; refused once it has left.
pub fn leave_queued_statement(
    id: &QueueItemId,
    exit: &QueueItemExit,
    now: &WireInstant,
) -> WriteStatement {
    let (to, reason) = match exit {
        QueueItemExit::Outcome(QueueItemOutcome::Admitted { .. }) => {
            (QueueItemState::Admitted, None)
        }
        QueueItemExit::Outcome(QueueItemOutcome::Canceled) => (QueueItemState::Canceled, None),
        QueueItemExit::Outcome(QueueItemOutcome::NotDelivered { reason }) => {
            (QueueItemState::NotDelivered, Some(reason))
        }
        QueueItemExit::Outcome(QueueItemOutcome::HandedBack { .. }) => {
            (QueueItemState::HandedBack, None)
        }
        QueueItemExit::Superseded => (QueueItemState::Superseded, None),
    };
    WriteStatement {
        sql: Cow::Borrowed(LEAVE_QUEUED_SQL.as_str()),
        bindings: StatementBindings::Named(
            [
                text_binding("@id", id.text().as_str()),
                text_binding("@to", <&'static str>::from(to)),
                text_binding("@now", now.as_str()),
            ]
            .into_iter()
            .chain(reason_bindings(reason))
            .chain(hand_back_bindings(exit.hand_back_reason()))
            .collect(),
        ),
        expected_row_count: Some(1),
    }
}

/// Admits an item to the run that actually took it, only while it still reads not delivered.
pub fn admit_undelivered_statement(
    id: &QueueItemId,
    run_id: &RunId,
    now: &WireInstant,
) -> WriteStatement {
    item_change_statement(&ADMIT_UNDELIVERED_SQL, id, Some(run_id), now)
}

/// The statement that marks an item read not delivered superseded by its retry; refused unless it
/// reads not delivered.
pub fn supersede_undelivered_statement(id: &QueueItemId, now: &WireInstant) -> WriteStatement {
    item_change_statement(&SUPERSEDE_UNDELIVERED_SQL, id, None, now)
}

/// The statement that cancels an item read not delivered, so no retry sends it again; refused
/// unless it reads not delivered.
pub fn cancel_undelivered_statement(id: &QueueItemId, now: &WireInstant) -> WriteStatement {
    item_change_statement(&CANCEL_UNDELIVERED_SQL, id, None, now)
}

/// The statement that points a waiting item at the run it now goes to; refused once it has left.
pub fn retarget_statement(
    item: &QueueItemRecord,
    run_id: &RunId,
    now: &WireInstant,
) -> WriteStatement {
    // Only the first move from the child's queue adds the instruction. Later
    // changes of the owner's turn keep the persisted payload untouched.
    let followup = item
        .body
        .as_message()
        .and_then(|body| body.followup.as_ref())
        .filter(|followup| item.target_run_id == Some(followup.child_run_id))
        .map(|_| {
            serde_json::to_string(&item.body).expect("a body of typed members serializes to JSON")
        });
    let id = item.id;
    WriteStatement {
        sql: Cow::Borrowed(RETARGET_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            nullable_text_binding("@followup", followup.as_deref()),
            text_binding("@session", item.session_id.text().as_str()),
            nullable_text_binding("@device", item.device_id.as_ref().map(DeviceId::as_str)),
            text_binding("@id", id.text().as_str()),
            text_binding("@run_id", run_id.text().as_str()),
            text_binding("@now", now.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statements that give the waiting items `ordered` the places they hold between them, in that
/// order. A displaced priority message loses its mark but keeps its recorded key.
/// Each write is refused once its item has left the queue.
pub fn placement_statements(ordered: &[QueueItemRecord], now: &WireInstant) -> Vec<WriteStatement> {
    ordered
        .iter()
        .zip(order::places_in_order(ordered))
        .map(|(item, position)| WriteStatement {
            sql: Cow::Borrowed(PLACE_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", item.id.text().as_str()),
                (
                    Cow::Borrowed("@position"),
                    SqlValue::Integer(i64::from(position)),
                ),
                text_binding("@now", now.as_str()),
            ]),
            expected_row_count: Some(1),
        })
        .chain(
            ordered
                .iter()
                .skip(1)
                .filter(|item| item.sent_now_id.is_some())
                .map(|item| send_now::clear_sent_now_statement(&item.id, now)),
        )
        .collect()
}

/// Holds only while `run_id` has not ended, so a message never goes to a run that ended first.
pub fn run_live_statement(run_id: &RunId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(RUN_LIVE_SQL.as_str()),
        bindings: StatementBindings::Named(vec![text_binding("@run_id", run_id.text().as_str())]),
        expected_row_count: Some(1),
    }
}

/// Holds while the child's interrupted turn can be continued.
pub fn interrupted_child_statement(run_id: &RunId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "SELECT 1 FROM runs WHERE run_id = @run_id AND state = @state \
             AND parent_run_id IS NOT NULL",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", run_id.text().as_str()),
            text_binding("@state", <&'static str>::from(RunState::Interrupted)),
        ]),
        expected_row_count: Some(1),
    }
}

/// Whether a receiver may still be handed a message after the caller resolved its address.
pub fn session_takes_messages(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(&SESSION_TAKES_MESSAGES_SQL)?
        .exists(named_params! { "@session_id": session_id.text().as_str() })
}

/// Holds only while the session takes messages and no earlier seed is outstanding.
pub fn session_takes_messages_statement(session_id: &SessionId) -> WriteStatement {
    session_statement(&SESSION_TAKES_MESSAGES_SQL, session_id, 1)
}

/// Reads queue rows on the daemon's read-only connection. A stored value that does not read as its
/// type fails the read with `rusqlite::Error::FromSqlConversionFailure`, keeping why.
pub struct QueueItemReader<'reader> {
    reader: &'reader Connection,
}

impl<'reader> QueueItemReader<'reader> {
    /// A reader over `reader`, the daemon's read-only connection.
    pub fn new(reader: &'reader Connection) -> Self {
        Self { reader }
    }

    /// The runs with a public queue waiting for them, in dispatch order, without reading bodies.
    pub fn waiting_targets(&self, session_id: &SessionId) -> rusqlite::Result<Vec<RunId>> {
        self.reader
            .prepare_cached(&WAITING_TARGETS_SQL)?
            .query_map([session_id.text().as_str()], |row| {
                text_column(row, 0, |text| RunId::new(&text))
            })?
            .collect()
    }

    /// The item `id`, or `None` for one the daemon has no row for.
    pub fn get(&self, id: &QueueItemId) -> rusqlite::Result<Option<QueueItemRecord>> {
        self.reader
            .prepare_cached(&SELECT_BY_ID_SQL)?
            .query_row([id.text().as_str()], record_of)
            .optional()
    }

    /// Looks up an item only in its public queue. A workflow's internal opening is private.
    pub fn get_in_queue(
        &self,
        id: &QueueItemId,
        handle: Option<&ChildHandle>,
    ) -> rusqlite::Result<Option<QueueItemRecord>> {
        self.reader
            .prepare_cached(&SELECT_QUEUE_ITEM_SQL)?
            .query_row(
                named_params! {
                    "@id": id.text().as_str(),
                    "@child_handle": handle.map(ChildHandle::as_str),
                },
                record_of,
            )
            .optional()
    }

    /// The item a send under `client_idempotency_key` saved in the session, or `None`.
    pub fn get_by_idempotency_key(
        &self,
        session_id: &SessionId,
        client_idempotency_key: &ClientUuid,
    ) -> rusqlite::Result<Option<QueueItemRecord>> {
        Ok(self
            .receipt(session_id, client_idempotency_key)?
            .map(|(item, _)| item))
    }

    /// Read the original request proof alongside the current outcome in one snapshot.
    /// Fails if the stored row cannot be read.
    pub fn receipt(
        &self,
        session_id: &SessionId,
        client_idempotency_key: &ClientUuid,
    ) -> rusqlite::Result<Option<(QueueItemRecord, Option<String>)>> {
        self.reader
            .prepare_cached(&SELECT_BY_KEY_SQL)?
            .query_row(
                [session_id.text().as_str(), client_idempotency_key.as_str()],
                |row| Ok((record_of(row)?, row.get(COLUMN_COUNT)?)),
            )
            .optional()
    }

    /// A queue, the lead's or a child's, in its order: the items in `state` when it is given, else
    /// every item waiting or not delivered.
    pub fn list(
        &self,
        session_id: &SessionId,
        child_handle: Option<&ChildHandle>,
        state: Option<QueueItemState>,
    ) -> rusqlite::Result<Vec<QueueItemRecord>> {
        self.reader
            .prepare_cached(&SELECT_QUEUE_SQL)?
            .query_map(
                named_params! {
                    "@session_id": session_id.text().as_str(),
                    "@child_handle": child_handle.map(ChildHandle::as_str),
                    "@state": state.map(<&'static str>::from),
                },
                record_of,
            )?
            .collect()
    }

    /// The messages still waiting for `run_id`, in their queue's order.
    pub fn list_waiting_for_run(&self, run_id: &RunId) -> rusqlite::Result<Vec<QueueItemRecord>> {
        self.reader
            .prepare_cached(&SELECT_WAITING_FOR_RUN_SQL)?
            .query_map([run_id.text().as_str()], record_of)?
            .collect()
    }

    /// Messages available for delivery and interrupt, excluding a workflow's private opening.
    pub fn public_waiting_for_run(&self, run_id: &RunId) -> rusqlite::Result<Vec<QueueItemRecord>> {
        self.reader
            .prepare_cached(&SELECT_PUBLIC_WAITING_SQL)?
            .query_map([run_id.text().as_str()], record_of)?
            .collect()
    }

    /// The sessions with a public message waiting for a run that ended or has not started.
    pub fn list_sessions_with_unstarted_waiting(&self) -> rusqlite::Result<Vec<SessionId>> {
        self.reader
            .prepare_cached(&SESSIONS_WITH_UNSTARTED_WAITING_SQL)?
            .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
            .collect()
    }
}

/// The item a row of `COLUMNS` holds; fails with `rusqlite::Error::FromSqlConversionFailure` when a
/// value does not read as its type. Both insertion and the first helper
/// follow-up write the payload from a typed body.
pub fn record_of(row: &Row<'_>) -> rusqlite::Result<QueueItemRecord> {
    let state: QueueItemState = text_column(row, 2, closed_word)?;
    let reason = read_reason(row)?;
    let hand_back = read_hand_back_reason(row, state)?;
    let state = match (state, reason) {
        (QueueItemState::Queued, None) => RecordedQueueItemState::Queued,
        (QueueItemState::Admitted, None) => RecordedQueueItemState::Admitted,
        (QueueItemState::Superseded, None) => RecordedQueueItemState::Superseded,
        (QueueItemState::Canceled, None) => RecordedQueueItemState::Canceled,
        (QueueItemState::NotDelivered, Some(reason)) => {
            RecordedQueueItemState::NotDelivered { reason }
        }
        (QueueItemState::HandedBack, None) => RecordedQueueItemState::HandedBack {
            reason: hand_back.expect("a handed-back row's reason pairs, as its read checked"),
        },
        (
            QueueItemState::Queued
            | QueueItemState::Admitted
            | QueueItemState::Superseded
            | QueueItemState::Canceled
            | QueueItemState::HandedBack,
            Some(_),
        )
        | (QueueItemState::NotDelivered, None) => {
            return Err(unpaired_reason());
        }
    };
    Ok(QueueItemRecord {
        id: text_column(row, 0, |text| QueueItemId::new(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
        state,
        body: text_column(row, 4, |text| serde_json::from_str::<QueueItemBody>(&text))?,
        target_run_id: optional_text_column(row, 5, |text| RunId::new(&text))?,
        child_handle: optional_text_column(row, 6, read_child_handle)?,
        position: safe_int_column(row, 7)?,
        client_idempotency_key: optional_text_column(row, 8, ClientUuid::new)?,
        created_at: text_column(row, 9, WireInstant::try_from)?,
        updated_at: text_column(row, 10, WireInstant::try_from)?,
        sent_now_id: optional_text_column(row, 11, |text| InterventionId::new(&text))?,
        device_id: optional_text_column(row, 17, closed_word)?,
    })
}

// Only a late admission knows which run took the item.
fn item_change_statement(
    sql: &'static LazyLock<String>,
    id: &QueueItemId,
    admitted_run: Option<&RunId>,
    now: &WireInstant,
) -> WriteStatement {
    let mut bindings = vec![
        text_binding("@id", id.text().as_str()),
        text_binding("@now", now.as_str()),
    ];
    if let Some(run_id) = admitted_run {
        bindings.push(text_binding("@run_id", run_id.text().as_str()));
    }
    WriteStatement {
        sql: Cow::Borrowed(sql.as_str()),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

// A guard on one session that expects `expected_row_count` rows.
fn session_statement(
    sql: &'static LazyLock<String>,
    session_id: &SessionId,
    expected_row_count: usize,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql.as_str()),
        bindings: StatementBindings::Named(vec![text_binding(
            "@session_id",
            session_id.text().as_str(),
        )]),
        expected_row_count: Some(expected_row_count),
    }
}

// Moves an item read not delivered to `to`, clearing its reason.
fn leave_not_delivered_sql(to: QueueItemState) -> String {
    let destination = if to == QueueItemState::Admitted {
        "target_run_id = @run_id,"
    } else {
        ""
    };
    format!(
        "UPDATE queue_items
    SET state = '{}', {destination} not_delivered_reason = NULL, not_delivered_words = NULL,
      not_compacted = NULL, not_delivered_cause = NULL, updated_at = @now
  WHERE id = @id AND state = '{}'",
        <&'static str>::from(to),
        <&'static str>::from(QueueItemState::NotDelivered)
    )
}
