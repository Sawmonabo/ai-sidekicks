//! The session's anchors a record compare reads on the daemon's side: each turn's opening by its
//! provider message id and each step by the provider's id of it, oldest first, every turn an
//! accepted rollback superseded left out.

mod events;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, Transaction, named_params};
use sidekicks_contracts::event::declared_variants::ProviderBlock;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::control::{RunRecoveryChoice, RunRecoveryQuestion};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_contracts::session::tool::SessionToolUpdate;
use sidekicks_contracts::transcript::row::TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE;
use sidekicks_contracts::transcript::turn_attribution::{
    TOOL_CALL_OPENING_EVENT_TYPE, TURN_STARTED_EVENT_TYPE,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::native_helpers::HelperRewind;
use sidekicks_provider::driver::record_reading::{
    ConversationAnchor, MessageReceipts, RecordAnchor, RecordedActivity, RecordedHelper,
};
use sidekicks_provider::driver::session_control::CopiedPrompts;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::insert::provider_block_of;
use sidekicks_store::events::session::read::{SessionLogReadError, readable_event_sql};

use self::events::{Pass, step_id_key, visit};
use crate::agent_tree::read::{AgentTreeReadError, SessionTree};
use crate::checkpoints::store::kept::{fork_checkpoints, read_provider_message_id};
use crate::messaging::paused_queue::dispatch_attempts;
use crate::run::agent::RunAgentReader;
use crate::run::read::read_run_provider;
use crate::transcript::tool::opening_sql;
use crate::transcript::turn_attribution::{
    RunTurnReads, SessionTurnAttribution, TurnAttributionError,
};

const USER_MESSAGE_SENT_EVENT_TYPE: &str = SessionEventType::UserMessageSent.as_str();
const QUEUE_ITEM_ADMITTED_EVENT_TYPE: &str = SessionEventType::AgentQueueItemAdmitted.as_str();
const QUEUE_ITEM_CANCELED_EVENT_TYPE: &str = SessionEventType::AgentQueueItemCanceled.as_str();
const TURN_STEERED_EVENT_TYPE: &str = SessionEventType::AgentTurnSteered.as_str();
const AGENT_MESSAGE_SENT_EVENT_TYPE: &str = SessionEventType::AgentMessageSent.as_str();
const COMPACTION: &str = SessionEventType::SessionContextCompacted.as_str();
const HELPER_START: &str = SessionEventType::AgentSubagentStarted.as_str();
const HELPER_END: &str = SessionEventType::AgentSubagentCompleted.as_str();
const SESSION_TOOL: &str = SessionEventType::SessionToolUpdated.as_str();
const COMPLETED: &str = SessionEventType::AgentToolCallCompleted.as_str();
const FAILED: &str = SessionEventType::AgentToolCallFailed.as_str();
const BACKGROUNDED: &str = SessionEventType::AgentToolCallBackgrounded.as_str();
const THINKING_EVENT_TYPE: &str = SessionEventType::AgentThinkingUpdated.as_str();
const UNSEEN_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryStepsUnseen.as_str();
const ADDED_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryStepsAdded.as_str();
const REQUESTED_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryRequested.as_str();
const RESOLVED_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryResolved.as_str();

// The events an anchor or a turn's position comes from: the person's messages, the run that took
// each and the ones canceled before delivery, the turn starts and steers that place them, the
// rollbacks that cut them, and the steps.
const ANCHOR_EVENT_TYPES: [&str; 16] = [
    COMPACTION,
    HELPER_START,
    HELPER_END,
    USER_MESSAGE_SENT_EVENT_TYPE,
    QUEUE_ITEM_ADMITTED_EVENT_TYPE,
    QUEUE_ITEM_CANCELED_EVENT_TYPE,
    TURN_STARTED_EVENT_TYPE,
    TURN_STEERED_EVENT_TYPE,
    TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE,
    TOOL_CALL_OPENING_EVENT_TYPE,
    COMPLETED,
    FAILED,
    BACKGROUNDED,
    SESSION_TOOL,
    AGENT_MESSAGE_SENT_EVENT_TYPE,
    THINKING_EVENT_TYPE,
];

const RECOVERY_EVENT_TYPES: [&str; 4] = [
    UNSEEN_EVENT_TYPE,
    ADDED_EVENT_TYPE,
    REQUESTED_EVENT_TYPE,
    RESOLVED_EVENT_TYPE,
];

/// Runs that actually contributed to the selected conversation in this session.
pub struct ConversationRuns {
    bound: HashSet<RunId>,
    copied: HashSet<RunId>,
}

impl ConversationRuns {
    /// A message can open another run on a resting helper's original conversation.
    /// Require the same native node, carrying conversation and provider for every
    /// such run. A different sender can parent the new run on that same node.
    pub fn helper(
        reader: &Connection,
        target: &HelperRewind,
        head: i64,
    ) -> Result<Option<Self>, AgentTreeReadError> {
        let tree = SessionTree::read(reader, &target.session_id, head + 1)?;
        let Some(&place) = tree.node_of_run.get(&target.run_id) else {
            return Ok(None);
        };
        let node = &tree.nodes[place];
        if node.own_run_id != target.run_id || node.subagent_id != target.helper {
            return Ok(None);
        }
        let mut owners = Self::only(target.run_id);
        let agents = RunAgentReader::new(reader);
        // The queued event and node are durable together. The later start
        // notice can be absent after a crash, even for a completed earlier run.
        for (&run, row) in &tree.runs {
            let notice = tree.node_of_run.get(&run);
            if row.reached_by != Some(ChildRunProvenance::ProviderSubagent) {
                if notice == Some(&place) {
                    return Ok(None);
                }
                continue;
            }
            let (_, handle) = agents.read_conversation(&target.session_id, &run)?;
            let same = handle.as_ref() == Some(&node.child_handle);
            if notice.is_some_and(|&index| (index == place) != same) {
                return Ok(None);
            }
            if !same {
                continue;
            }
            let Some(bound) = read_run_provider(reader, &run)? else {
                return Ok(None);
            };
            if row.parent_run_id.is_none()
                || (run != target.run_id && !row.state.is_terminal())
                || bound.independent_owner.is_some()
                || bound.provider != node.provider_name
                || !Self::same_origin(reader, &target.binding_id, &bound.binding_id)?
            {
                return Ok(None);
            }
            owners.bound.insert(run);
        }
        Ok(Some(owners))
    }

    /// A relaunch mints a binding but carries the original provider conversation.
    /// A different root or helper cannot be inferred from the origin alone.
    pub fn same_origin(
        reader: &Connection,
        current: &RuntimeBindingId,
        prior: &RuntimeBindingId,
    ) -> rusqlite::Result<bool> {
        reader
            .prepare_cached(
                "SELECT 1 FROM runtime_bindings AS current JOIN runtime_bindings AS prior
             ON coalesce(current.conversation_origin, current.id)
                = coalesce(prior.conversation_origin, prior.id)
             AND current.provider_name = prior.provider_name
             WHERE current.id = ? AND prior.id = ?",
            )?
            .exists([current.as_str(), prior.as_str()])
    }

    /// A previous run without a single comparable row cannot prove a safe
    /// starting point for importing or undoing a later run on the same thread.
    pub fn covers_prior_runs(&self, current: RunId, anchors: &[ConversationAnchor]) -> bool {
        let recorded: HashSet<_> = anchors.iter().map(|anchor| anchor.run_id).collect();
        self.bound
            .iter()
            .all(|run| *run == current || recorded.contains(run))
    }

    /// A single run without any copied history.
    fn only(run: RunId) -> Self {
        Self {
            bound: HashSet::from([run]),
            copied: HashSet::new(),
        }
    }

    /// Read the continuing lead bindings and any runs carried by this session's own
    /// fork operation. Fail if the requested binding or its stored runs cannot be read.
    pub fn lead(
        reader: &Connection,
        session: SessionId,
        binding: &RuntimeBindingId,
        head: i64,
    ) -> rusqlite::Result<Self> {
        // Returning sessions keep their original birth, so bind transferred runs explicitly.
        // A later fresh hand-over in this very session has a different origin.
        static COPIED: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT queued.run_id FROM session_events queued
              WHERE queued.session_id = @session AND queued.type = @queued
                AND queued.correlation_id = @origin AND {}
                AND EXISTS (SELECT 1 FROM session_events birth
                             WHERE birth.session_id = @session AND birth.type = @created
                               AND birth.correlation_id = @origin AND {})
              UNION
             SELECT queued.run_id FROM session_transfer_runs carried
               JOIN session_events queued ON queued.session_id = carried.session_id
                AND queued.run_id = carried.run_id AND queued.type = @queued
              WHERE carried.session_id = @session AND carried.origin = @origin AND {}",
                readable_event_sql("queued"),
                readable_event_sql("birth"),
                readable_event_sql("queued"),
            )
        });
        let (origin, provider): (String, String) = reader
            .prepare_cached(
                "SELECT coalesce(binding.conversation_origin, binding.id), binding.provider_name
               FROM runtime_bindings binding JOIN runs ON runs.run_id = binding.run_id
              WHERE binding.id = ? AND runs.session_id = ? AND runs.parent_run_id IS NULL",
            )?
            .query_row([binding.as_str(), session.text().as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        let mut statement = reader.prepare_cached(
            "SELECT DISTINCT binding.run_id FROM runtime_bindings binding
               JOIN runs ON runs.run_id = binding.run_id
              WHERE coalesce(binding.conversation_origin, binding.id) = ?
                AND binding.provider_name = ? AND runs.session_id = ?
                AND runs.parent_run_id IS NULL",
        )?;
        let bound = statement
            .query_map(
                [origin.as_str(), provider.as_str(), session.text().as_str()],
                |row| text_column(row, 0, |id| RunId::new(&id)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        let mut statement = reader.prepare_cached(&COPIED)?;
        let copied = statement
            .query_map(
                named_params! {
                    "@session": session.text().as_str(), "@origin": origin,
                    "@queued": SessionEventType::AgentRunQueued.as_str(),
                    "@created": SessionEventType::SessionCreated.as_str(), "@read_bound": head + 1,
                },
                |row| text_column(row, 0, |id| RunId::new(&id)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self { bound, copied })
    }

    /// The run was recorded directly or carried by a copy of this same branch.
    pub fn contains(&self, run: RunId) -> bool {
        self.bound.contains(&run) || self.copied.contains(&run)
    }

    /// The queued event already belongs to a copy operation and may be rekeyed again.
    pub(crate) fn inherited(&self, run: RunId) -> bool {
        self.copied.contains(&run)
    }
}

/// Physical prompt identities on the live branch before a provider copies it.
#[derive(Default)]
pub struct ActivePrompts(HashSet<QueueItemId>);

impl ActivePrompts {
    /// Resolve only openings on this lead conversation. Fails on unreadable anchors.
    pub fn read(
        reader: &Transaction<'_>,
        session: SessionId,
        head: i64,
        owners: &ConversationRuns,
    ) -> Result<Self, ConversationAnchorsReadError> {
        let (anchors, _) = read_conversation_anchors(reader, &session, head, owners, None)?;
        Ok(Self(
            anchors
                .into_iter()
                .filter_map(|anchor| match anchor.anchor {
                    RecordAnchor::TurnOpening(id) => Some(id),
                    RecordAnchor::Step { .. } | RecordAnchor::Tool { .. } => None,
                })
                .collect(),
        ))
    }

    /// Assign the provider's replacement identifiers in the same write as the
    /// new binding. A copied prefix may contain fewer prompts than its source.
    /// Leave ambiguous assignments, helpers and unrelated conversations alone.
    pub fn remap(&self, session: SessionId, prompts: &CopiedPrompts) -> Option<WriteStatement> {
        let changed: Vec<_> = prompts
            .iter()
            .filter(|(old, new)| old != new && self.0.contains(*old))
            .collect();
        if changed.is_empty() {
            return None;
        }
        Some(WriteStatement {
            sql: Cow::Borrowed(
                "WITH copies AS MATERIALIZED (
                    SELECT json_extract(value, '$[0]') AS original,
                           json_extract(value, '$[1]') AS copied
                    FROM json_each(@copies)
                 ), eligible AS (
                    SELECT min(id) AS item, coalesce(provider_message_id, id) AS physical
                    FROM queue_items
                    WHERE session_id = @session AND child_handle IS NULL AND state = @admitted
                    GROUP BY coalesce(provider_message_id, id) HAVING count(*) = 1
                 )
                 UPDATE queue_items SET provider_message_id = copies.copied
                 FROM eligible JOIN copies ON eligible.physical = copies.original
                 WHERE queue_items.id = eligible.item",
            ),
            bindings: StatementBindings::Named(vec![
                json_list_binding("@copies", &changed),
                text_binding("@session", session.text().as_str()),
                text_binding("@admitted", QueueItemState::Admitted.into()),
            ]),
            expected_row_count: None,
        })
    }
}

/// What the pending comparison already wrote. While the person decides, compare from
/// the original local record and keep newly imported rows out of that agreement.
#[derive(Default)]
pub struct RecoveryPrefix {
    /// Hosted receipts and dispatches awaiting an exact native echo.
    pub received: MessageReceipts,
    /// Activity seen on this exact conversation, independent of the local agreement.
    pub observed: RecordedActivity,
    /// Last live summary piece per run, excluding a pending import's own rows.
    pub live_thinking: HashMap<RunId, i64>,
    /// Inputs admitted before their conversation existed, by the run they opened.
    pub first_openings: HashMap<RunId, Vec<QueueItemId>>,
    added_steps: u64,
    terminal_tip: Option<String>,
    imported: Vec<(RunId, SessionEventType, String, Option<ProviderBlock>)>,
    unseen: HashMap<RunId, Vec<std::ops::Range<i64>>>,
}

impl RecoveryPrefix {
    /// The last accepted terminal boundary on a finished desktop leg.
    pub fn terminal_tip(&self) -> Option<&str> {
        self.terminal_tip.as_deref()
    }

    /// The range was marked before the prefix. Marking it again would hide that prefix too.
    pub fn marked(&self, run_id: RunId, sequence: i64) -> bool {
        self.unseen
            .get(&run_id)
            .is_some_and(|ranges| ranges.iter().any(|range| range.contains(&sequence)))
    }
}

/// Why the conversation's anchors could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ConversationAnchorsReadError {
    /// SQLite refused the read's snapshot.
    #[error("a database read of the conversation's anchors failed")]
    Database(#[from] rusqlite::Error),
    /// The session's log could not be read.
    #[error(transparent)]
    Log(#[from] SessionLogReadError),
    /// An event could not be placed in its run's turns.
    #[error(transparent)]
    TurnAttribution(#[from] TurnAttributionError),
    /// A stored event does not match its contract.
    #[error("the event at sequence {sequence} does not match its contract")]
    StoredEvent {
        /// The event's sequence.
        sequence: i64,
        /// Why it does not read.
        #[source]
        cause: SessionEventReadError,
    },
    /// A stored event read as another type than its own.
    #[error("the event at sequence {sequence} does not read as its own type")]
    NotOfItsType {
        /// The event's sequence.
        sequence: i64,
    },
}

// Resolve by the same occurrence as the transcript. A result can arrive
// after another server reuses the call id or after a move to the background.
fn opening_sequence(
    reader: &Connection,
    session: &SessionId,
    sequence: i64,
) -> rusqlite::Result<Option<i64>> {
    static OPENING: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT invocation.sequence FROM session_events AS event
             JOIN session_events AS invocation ON invocation.rowid = {}
             WHERE event.session_id = ? AND event.sequence = ?",
            opening_sql("event")
        )
    });
    reader
        .prepare_cached(&OPENING)?
        .query_row((session.text().as_str(), sequence), |row| row.get(0))
        .optional()
}

/// The run being resumed and any pending comparison whose own writes must be excluded.
pub struct RecoveryRead<'a> {
    /// Only this run's open summary can be completed during recovery.
    pub run_id: RunId,
    /// The pending operation, if the person is already considering a recovery decision.
    pub comparison: Option<&'a str>,
}

/// Read this conversation's anchors through the snapshot's last readable sequence, retaining
/// the original run and log position. A pending comparison's own writes remain separate.
/// Fails on an unreadable event, turn attribution or database error.
pub fn read_conversation_anchors(
    reader: &Transaction<'_>,
    session_id: &SessionId,
    head: i64,
    owners: &ConversationRuns,
    recovery: Option<RecoveryRead<'_>>,
) -> Result<(Vec<ConversationAnchor>, RecoveryPrefix), ConversationAnchorsReadError> {
    let current = recovery.as_ref().map(|read| read.run_id);
    let comparison = recovery.and_then(|read| read.comparison);
    let belongs = |event: &EventEnvelope| {
        comparison.is_some_and(|id| {
            event
                .correlation_id
                .as_ref()
                .is_some_and(|value| value.as_str() == id)
        })
    };
    let mut prefix = RecoveryPrefix::default();
    let mut imports = HashMap::<RunId, HashSet<String>>::new();
    let mut decisions = HashMap::new();
    let mut terminal_imports = HashSet::new();
    visit(reader, session_id, head, Pass::Recovery, |event| {
        let sequence = i64::from(event.sequence);
        let operation = event.correlation_id.as_ref().map(FreeFormText::as_str);
        match event.event_type.as_str() {
            REQUESTED_EVENT_TYPE => {
                if let SessionEvent::AgentRunRecoveryRequested(request) =
                    strict_event_of(event, sequence)?
                {
                    if !owners.contains(request.run_id) {
                        return Ok(());
                    }
                    decisions.remove(&request.run_id);
                    if let RunRecoveryQuestion::TerminalChanged { terminal_tip, .. } =
                        request.question
                    {
                        decisions.insert(request.run_id, terminal_tip.as_str().to_owned());
                    }
                }
            }
            UNSEEN_EVENT_TYPE if belongs(event) => {
                let SessionEvent::AgentRunRecoveryStepsUnseen(marker) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                prefix
                    .unseen
                    .entry(marker.run_id)
                    .or_default()
                    .push(i64::from(marker.from_sequence)..sequence);
            }
            ADDED_EVENT_TYPE => {
                let SessionEvent::AgentRunRecoveryStepsAdded(added) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                if !owners.contains(added.run_id) {
                    return Ok(());
                }
                if let Some(terminal) = added.terminal {
                    if let Some(operation) = operation {
                        terminal_imports.insert(operation.to_owned());
                    }
                    // A copy carries the rows, but not a receipt naming the parent's native file.
                    if event.causation_id.is_none() {
                        prefix.terminal_tip = Some(terminal.tip.as_str().to_owned());
                    }
                } else if belongs(event) {
                    prefix.added_steps = prefix.added_steps.saturating_add(added.count.get());
                } else if let Some(operation) = operation {
                    imports
                        .entry(added.run_id)
                        .or_default()
                        .insert(operation.to_owned());
                }
            }
            RESOLVED_EVENT_TYPE => {
                let SessionEvent::AgentRunRecoveryResolved(answer) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                if !owners.contains(answer.run_id) {
                    return Ok(());
                }
                if let Some(tip) = decisions.remove(&answer.run_id)
                    && answer.choice == RunRecoveryChoice::ContinueProvider
                    && event.causation_id.is_none()
                {
                    prefix.terminal_tip = Some(tip);
                }
                if answer.choice == RunRecoveryChoice::KeepProvider
                    && let Some(operation) = operation
                {
                    imports
                        .entry(answer.run_id)
                        .or_default()
                        .insert(operation.to_owned());
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    let reads = RunTurnReads::new(reader, move |_| Some(head + 1));
    let attempts = dispatch_attempts(reader, *session_id, head + 1)?;
    let mut attribution = SessionTurnAttribution::new(*session_id);
    let mut anchors = Vec::<ConversationAnchor>::new();
    let mut calls = HashMap::new();
    let mut openings = TurnOpenings::default();
    let mut seen_prose_blocks = HashSet::new();
    visit(reader, session_id, head, Pass::Anchors, |event| {
        let sequence = i64::from(event.sequence);
        match event.event_type.as_str() {
            USER_MESSAGE_SENT_EVENT_TYPE => {
                let SessionEvent::UserMessageSent(sent) = strict_event_of(event, sequence)? else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                if let Some(queue_item_id) = sent.queue_item_id {
                    openings
                        .sent_sequence_by_item
                        .insert(queue_item_id, sequence);
                    return Ok(());
                }
                if sent.provider_prompt_digest.is_none() {
                    return Ok(());
                }
            }
            QUEUE_ITEM_ADMITTED_EVENT_TYPE => {
                let SessionEvent::AgentQueueItemAdmitted(admitted) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                if !owners.contains(admitted.run_id) {
                    return Ok(());
                }
                openings
                    .waiting_by_run_id
                    .entry(admitted.run_id)
                    .or_default()
                    .push_back(admitted.queue_item_id);
                return Ok(());
            }
            QUEUE_ITEM_CANCELED_EVENT_TYPE => {
                let SessionEvent::AgentQueueItemCanceled(canceled) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                openings.cancel(canceled.queue_item_id);
                return Ok(());
            }
            _ => {}
        }
        let receipt = if event.event_type.as_str() == SESSION_TOOL {
            let SessionEvent::SessionToolUpdated(SessionToolUpdate::Message(message)) =
                strict_event_of(event, sequence)?
            else {
                return Ok(());
            };
            if message.target_session_id != *session_id || message.is_terminal_target {
                return Ok(());
            }
            let confirmed = matches!(
                message.state,
                SessionMessageState::Delivered | SessionMessageState::Replied
            );
            if !confirmed && !attempts.contains(event.id.as_str()) {
                return Ok(());
            }
            if message.run_id.is_none() {
                if message.receiver_run_id.is_none() {
                    prefix.note_receiver(reader, &message, head + 1)?;
                }
                return Ok(());
            }
            Some((message, confirmed))
        } else {
            None
        };
        let Some(attributed) = attribution.attribute(&reads, event)? else {
            return Ok(());
        };
        let stamp = attributed.stamp;
        let operation = event.correlation_id.as_ref().map(FreeFormText::as_str);
        let terminal = operation.is_some_and(|id| terminal_imports.contains(id));
        if !terminal && !owners.contains(stamp.run_id) {
            return Ok(());
        }
        let outside_record = stamp.superseded.is_some()
            || (stamp.unseen.is_some() && !prefix.marked(stamp.run_id, sequence));
        let event_type = event.event_type.as_str();
        if event_type == TURN_STARTED_EVENT_TYPE || event_type == TURN_STEERED_EVENT_TYPE {
            if !outside_record
                && event_type == TURN_STARTED_EVENT_TYPE
                && current == Some(stamp.run_id)
            {
                prefix.observed.live_thinking.clear();
            }
            // A steer names the message it took; a turn start takes its run's oldest waiting one.
            let taken = if event_type == TURN_STEERED_EVENT_TYPE {
                let SessionEvent::AgentTurnSteered(steered) = strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                openings.take_named(stamp.run_id, steered.message_id)
            } else {
                openings.take_oldest(stamp.run_id)
            };
            if let Some(opening) = taken.filter(|_| !outside_record) {
                anchors.push(opening);
            }
            return Ok(());
        }
        if outside_record {
            return Ok(());
        }
        if let Some((message, confirmed)) = receipt {
            if message.run_id == Some(stamp.run_id)
                && message
                    .receiver_run_id
                    .is_none_or(|owner| owner == stamp.run_id)
            {
                if confirmed {
                    prefix.received.attributed.insert(message.message_id);
                } else {
                    prefix.note_receiver(reader, &message, head + 1)?;
                }
            }
            return Ok(());
        }
        let Some(provider_id) =
            step_id_key(event_type).and_then(|key| event.payload.get(key)?.as_str())
        else {
            return Ok(());
        };
        let kind = SessionEventType::from_wire_name(event_type)
            .ok_or(ConversationAnchorsReadError::NotOfItsType { sequence })?;
        let block = provider_block_of(kind, &event.payload).map_err(|cause| {
            ConversationAnchorsReadError::StoredEvent {
                sequence,
                cause: cause.into(),
            }
        })?;
        if belongs(event) {
            prefix
                .imported
                .push((stamp.run_id, kind, provider_id.to_owned(), block));
            return Ok(());
        }
        if event_type == COMPACTION {
            prefix
                .observed
                .compactions
                .insert(provider_id.to_owned(), stamp.run_id);
            return Ok(());
        }
        if matches!(event_type, HELPER_START | HELPER_END) {
            if let Some(helper) = event.payload.get("subagentId").and_then(|id| id.as_str()) {
                let key = (kind, helper.to_owned(), provider_id.to_owned());
                let owner = if event.payload.contains_key("childRunId") {
                    RecordedHelper::Admitted
                } else {
                    RecordedHelper::Passive(stamp.run_id)
                };
                prefix.observed.helpers.insert(key, owner);
            }
            return Ok(());
        }
        if matches!(
            event_type,
            TOOL_CALL_OPENING_EVENT_TYPE | COMPLETED | FAILED | BACKGROUNDED
        ) {
            if event_type == COMPLETED
                && let Some(name) = event.payload.get("toolName").and_then(|name| name.as_str())
            {
                prefix
                    .observed
                    .completed
                    .insert((name.to_owned(), provider_id.to_owned()));
            }
            let server = event
                .payload
                .get("mcpServerLabel")
                .and_then(|label| label.as_str())
                .map(str::to_owned);
            if event_type == TOOL_CALL_OPENING_EVENT_TYPE {
                calls.insert(sequence, anchors.len());
                anchors.push(ConversationAnchor {
                    anchor: RecordAnchor::Tool {
                        id: provider_id.to_owned(),
                        server,
                        ending: None,
                    },
                    run_id: stamp.run_id,
                    sequence,
                });
            } else if !event.payload.contains_key("endCause")
                && (event_type == BACKGROUNDED || !event.payload.contains_key("taskId"))
                && let Some(opening) = opening_sequence(reader, session_id, sequence)?
                && let Some(index) = calls.remove(&opening)
                && let RecordAnchor::Tool {
                    ending,
                    server: label,
                    ..
                } = &mut anchors[index].anchor
            {
                // Results update their own opening. A background task owns
                // its later completion, including one after daemon settlement.
                if label.is_none() {
                    *label = server;
                }
                *ending = Some(kind);
            }
            return Ok(());
        }
        // Only a committed import can account for a thought on its own. Live fragments
        // do not establish that the reply sharing their id has arrived.
        if event_type == THINKING_EVENT_TYPE
            && !terminal
            && !operation.is_some_and(|id| {
                imports
                    .get(&stamp.run_id)
                    .is_some_and(|ids| ids.contains(id))
            })
        {
            prefix.live_thinking.insert(stamp.run_id, sequence);
            if current == Some(stamp.run_id)
                && let Some(block) = block
            {
                prefix
                    .observed
                    .live_thinking
                    .entry((provider_id.to_owned(), block.index.get()))
                    .and_modify(|position| {
                        if *position != Some(block) {
                            *position = None;
                        }
                    })
                    .or_insert(Some(block));
            }
            return Ok(());
        }
        if matches!(
            event_type,
            AGENT_MESSAGE_SENT_EVENT_TYPE | THINKING_EVENT_TYPE
        ) && !seen_prose_blocks.insert((
            stamp.run_id,
            stamp.epoch.0.get(),
            stamp.position.0.get(),
            kind,
            provider_id.to_owned(),
            block.map(|block| (block.index, block.attempt)),
        )) {
            return Ok(());
        }
        anchors.push(ConversationAnchor {
            anchor: RecordAnchor::Step {
                kind,
                id: provider_id.to_owned(),
                block,
            },
            run_id: stamp.run_id,
            sequence,
        });
        Ok(())
    })?;
    // A message a run took but no turn has started on yet still opens the turn the provider is to
    // run next.
    anchors.extend(openings.take_waiting());
    // A copied prefix can end at the person's prompt, before the admission.
    // Only the retained checkpoint on that inherited run can place it. All
    // attributed, superseded and canceled items have already been consumed.
    if !owners.copied.is_empty() && !openings.sent_sequence_by_item.is_empty() {
        let mut unmatched: HashMap<_, _> = openings
            .sent_sequence_by_item
            .into_iter()
            .map(|(item, sequence)| (sequence, item))
            .collect();
        for stored in fork_checkpoints(reader, &move |_| Some(head + 1), *session_id)
            .map_err(TurnAttributionError::from)?
        {
            let point = stored.checkpoint;
            let sequence = i64::from(point.message_sequence);
            if owners.inherited(point.run_id)
                && !point.is_bring_back()
                && let Some(item) = unmatched.remove(&sequence)
            {
                anchors.push(ConversationAnchor {
                    anchor: RecordAnchor::TurnOpening(item),
                    run_id: point.run_id,
                    sequence,
                });
            }
        }
    }
    // Attribute events by queue id first. The provider's record names the
    // physical write, including copied prompts and withdrawn, re-handed items.
    for anchor in &mut anchors {
        if let RecordAnchor::TurnOpening(item) = &mut anchor.anchor {
            *item = read_provider_message_id(reader, *item)
                .optional()?
                .unwrap_or(*item);
        }
    }
    // Openings join when their turn starts, so the list is put back in log order.
    anchors.sort_by_key(|anchor| anchor.sequence);
    Ok((anchors, prefix))
}

// The person's queued messages not yet placed in a turn: the sequence each was sent at, and the
// ones each run took, oldest first.
#[derive(Default)]
struct TurnOpenings {
    sent_sequence_by_item: HashMap<QueueItemId, i64>,
    waiting_by_run_id: HashMap<RunId, VecDeque<QueueItemId>>,
}

impl TurnOpenings {
    // The opening of the message a steer of `run_id` names.
    fn take_named(&mut self, run_id: RunId, item: QueueItemId) -> Option<ConversationAnchor> {
        if let Some(waiting) = self.waiting_by_run_id.get_mut(&run_id) {
            waiting.retain(|waiting_item| *waiting_item != item);
        }
        self.opening_of(run_id, item)
    }

    // The opening of the oldest message `run_id` took and no turn has started on.
    fn take_oldest(&mut self, run_id: RunId) -> Option<ConversationAnchor> {
        let item = self.waiting_by_run_id.get_mut(&run_id)?.pop_front()?;
        self.opening_of(run_id, item)
    }

    fn cancel(&mut self, item: QueueItemId) {
        self.sent_sequence_by_item.remove(&item);
        for waiting in self.waiting_by_run_id.values_mut() {
            waiting.retain(|waiting_item| *waiting_item != item);
        }
    }

    fn opening_of(&mut self, run_id: RunId, item: QueueItemId) -> Option<ConversationAnchor> {
        let sequence = self.sent_sequence_by_item.remove(&item)?;
        Some(ConversationAnchor {
            anchor: RecordAnchor::TurnOpening(item),
            run_id,
            sequence,
        })
    }

    fn take_waiting(&mut self) -> Vec<ConversationAnchor> {
        let waiting: Vec<(RunId, QueueItemId)> = self
            .waiting_by_run_id
            .iter()
            .flat_map(|(run_id, items)| items.iter().map(|item| (*run_id, *item)))
            .collect();
        waiting
            .into_iter()
            .filter_map(|(run_id, item)| self.opening_of(run_id, item))
            .collect()
    }
}

// The stored event read into its contract.
fn strict_event_of(
    event: &EventEnvelope,
    sequence: i64,
) -> Result<SessionEvent, ConversationAnchorsReadError> {
    SessionEvent::from_envelope(event)
        .map_err(|cause| ConversationAnchorsReadError::StoredEvent { sequence, cause })
}

#[cfg(test)]
mod tests;
