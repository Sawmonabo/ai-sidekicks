//! The provider-neutral shapes a record compare reads on its two sides: the daemon's anchors, read
//! from the session's own log, and the reading a driver answers from the provider's active record.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::declared_variants::{
    AgentOutputPayload, ProviderBlock, RunAgentOutputPayload,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

use crate::driver::import::RecordedPrompt;
use crate::driver::streamed_text::split_reasoning_text;
use crate::run::delivery::LateAppendableRow;

/// The resumed run and the anchors in its own conversation.
#[derive(Clone, Debug)]
pub struct ReadRecordParams {
    /// The session whose conversation the driver reopened.
    pub session_id: SessionId,
    /// The live run any missing rows belong to.
    pub run_id: RunId,
    /// Its agent.
    pub agent_id: AgentId,
    /// Its provider binding.
    pub binding_id: RuntimeBindingId,
    /// The provider's helper conversation, absent on the lead.
    pub subagent_id: Option<SubagentId>,
    /// Session message receipts and outstanding handoffs to check against native echoes.
    pub received: Arc<MessageReceipts>,
    /// Provider observations already present on this conversation, independent of call order.
    pub observed: Arc<RecordedActivity>,
    /// The session's anchors, oldest first.
    pub anchors: Arc<[ConversationAnchor]>,
}

/// Display-only observations. A helper may complete independently of the parent’s next item.
/// Neither these rows nor a compaction authorizes cutting the conversation.
#[derive(Debug, Default)]
pub struct RecordedActivity {
    /// The resumed run's live thought blocks by message and index. Multiple response
    /// attempts at the same index leave no unique block for an unstamped record.
    pub live_thinking: HashMap<(String, u64), Option<ProviderBlock>>,
    /// Opaque compaction occurrence to carrying run.
    pub compactions: HashMap<String, RunId>,
    /// Completed operations by native name and call, including receipts without an opening.
    pub completed: HashSet<(String, String)>,
    /// Start or completion, native helper and opening call to its lifecycle owner.
    pub helpers: HashMap<(SessionEventType, String, String), RecordedHelper>,
}

/// Who can report the end of a helper invocation.
#[derive(Clone, Copy, Debug)]
pub enum RecordedHelper {
    /// A real child run owns its end, including a turn settled during reattachment.
    Admitted,
    /// A display-only observation can be completed on its original carrying run.
    Passive(RunId),
}

/// The daemon's delivery evidence. An outstanding attempt or a receipt without
/// a run needs the driver's exact native conversation before it can explain an input.
#[derive(Debug, Default)]
pub struct MessageReceipts {
    /// Already attributed to a surviving turn of the selected conversation.
    pub attributed: HashSet<String>,
    /// Daemon delivery ids qualified by the original provider, home, place and thread.
    pub addressed: HashSet<(SessionId, QueueItemId)>,
}

impl MessageReceipts {
    /// Whether this native echo identifies one of the daemon's sends.
    pub fn contains(&self, conversation: SessionId, client: &str) -> bool {
        self.attributed.contains(client)
            || QueueItemId::new(client).is_ok_and(|id| self.addressed.contains(&(conversation, id)))
    }
}

/// A provider item within the run that opened it. A helper and its lead can share both a
/// provider binding and a tool call id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReorderItemId {
    /// The run the item belongs to.
    pub run_id: RunId,
    /// The provider's id, unchanged for delivery and diagnostics.
    pub provider_id: String,
    /// The original MCP server for providers that scope tool events by server.
    pub server: Option<String>,
}

impl ReorderItemId {
    /// Identifies one item of `run_id`.
    pub fn new(run_id: RunId, provider_id: impl Into<String>) -> Self {
        Self {
            run_id,
            provider_id: provider_id.into(),
            server: None,
        }
    }

    /// Keep the provider id unchanged when distinguishing servers within a run.
    #[must_use]
    pub fn on_server(mut self, server: Option<&str>) -> Self {
        self.server = server.map(str::to_owned);
        self
    }
}

/// Exact rows accounted for on resume, by import or by a pending recovery decision.
/// Live delivery skips only those same rows.
#[derive(Debug, Default)]
pub struct WrittenItems {
    /// Items listed during the live delivery hold.
    pub rows: BTreeMap<ReorderItemId, BTreeSet<SessionEventType>>,
    /// Earlier boundaries that can precede the notifications held during resume.
    pub prior_compactions: HashSet<(RunId, String)>,
}

/// A point both the daemon's log and the provider's record name by the same id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordAnchor {
    /// A turn's opening, by the daemon's queued message id the provider keeps as its own prompt
    /// id.
    TurnOpening(QueueItemId),
    /// A call and its own ending. Parallel calls may finish in either order.
    Tool {
        /// The provider's original tool use id.
        id: String,
        /// The server label if the provider scopes calls by server.
        server: Option<String>,
        /// A background transfer leaves settlement to the held task.
        ending: Option<SessionEventType>,
    },
    /// A message or committed thought by its native identity.
    Step {
        /// The same message id can occur on both a thought and its reply.
        kind: SessionEventType,
        /// The native id associated with this event.
        id: String,
        /// Sibling prose blocks and response attempts can share both kind and id.
        block: Option<ProviderBlock>,
    },
}

/// The original owner and local settlement of an agreed call.
#[derive(Clone, Copy)]
pub struct SharedCall {
    /// The run that recorded the invocation, even after another run resumed.
    pub run_id: RunId,
    /// The exact invocation occurrence in the session's log.
    pub sequence: i64,
    /// The daemon already recorded a result or transferred it to the background.
    pub settled: bool,
}

/// One of the daemon's anchors in the session's log, where the log holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationAnchor {
    /// The anchor.
    pub anchor: RecordAnchor,
    /// The run whose event holds it.
    pub run_id: RunId,
    /// The sequence of the event that holds it in the session's log.
    pub sequence: i64,
}

/// What a step the provider's record holds past the agreed anchor did, as the daemon reads it.
#[derive(Clone, PartialEq, Eq)]
pub enum StepEffect {
    /// It read and changed nothing.
    ReadOnly,
    /// The classified line must match both the command that ran and its checkout evidence.
    ReadOnlyCommand(Arc<str>),
    /// It may have changed something.
    Changes,
    /// The record does not say enough to tell.
    Unreadable,
}

// Command arguments can include private data. Expose only the verdict in diagnostics.
impl std::fmt::Debug for StepEffect {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ReadOnly => "ReadOnly",
            Self::ReadOnlyCommand(_) => "ReadOnlyCommand",
            Self::Changes => "Changes",
            Self::Unreadable => "Unreadable",
        })
    }
}

/// The daemon messages around a step when it began. A later agreed steer
/// cannot move the checkpoint for a result still owed by an earlier call.
#[derive(Clone, Copy, Debug, Default)]
pub struct StepBoundary {
    /// Last matched opening before this step's own turn or steer.
    pub previous: Option<i64>,
    /// The matched message that opened this step, if the daemon sent it.
    pub opening: Option<i64>,
}

/// A step the provider's record holds past the agreed anchor.
#[derive(Debug)]
pub struct ProviderStep {
    /// A native cut immediately before this step, absent inside a partly retained turn.
    pub cut_before_turn: Option<ProviderTurnId>,
    /// Original owner and provider identity, also used to suppress live echoes.
    pub item: ReorderItemId,
    /// An external prompt awaiting the session's historical row mapper.
    pub prompt: Option<RecordedPrompt>,
    /// What the step did.
    pub effect: StepEffect,
    /// Where an Undo of this step would cut the conversation.
    pub boundary: StepBoundary,
    /// The provider's transcript rows in delivery order.
    pub rows: Vec<SessionEventDraft>,
}

/// A driver's reading of the provider's active record against the daemon's anchors.
#[derive(Debug)]
pub struct RecordReading {
    /// The last agreed occurrence, including its run and session sequence.
    pub agreed_anchor: Option<ConversationAnchor>,
    /// The record's steps after the agreed anchor, oldest first.
    pub provider_steps: Vec<ProviderStep>,
    /// The daemon's turn openings after the agreed anchor that the record lacks, oldest first.
    pub missing_turn_openings: Vec<QueueItemId>,
}

/// Which parts of a prose block's identity survive in the native record.
#[derive(Clone, Copy)]
pub enum RecordedBlockIdentity {
    /// The record contains final blocks but omits the stream's response starts.
    Index,
    /// The native item identifies the response as well as its block.
    IndexAndAttempt,
}

impl RecordedBlockIdentity {
    fn agrees(self, stored: Option<ProviderBlock>, recorded: Option<ProviderBlock>) -> bool {
        match self {
            Self::Index => stored.map(|block| block.index) == recorded.map(|block| block.index),
            Self::IndexAndAttempt => stored == recorded,
        }
    }
}

/// Compares in delivery order. Once the records differ, a later match cannot
/// erase the intervening steps or choose another occurrence of a repeated id.
pub struct RecordComparison<'a> {
    anchors: &'a [ConversationAnchor],
    through: usize,
    boundary: StepBoundary,
    diverged: bool,
}

impl<'a> RecordComparison<'a> {
    /// Starts at the boundary before the first turn.
    pub fn new(anchors: &'a [ConversationAnchor]) -> Self {
        Self {
            anchors,
            through: 0,
            boundary: StepBoundary::default(),
            diverged: false,
        }
    }

    /// The count of consecutive shared positions in the daemon's record.
    pub fn through(&self) -> usize {
        self.through
    }

    /// Once an anchor differs no later occurrence can count as shared.
    pub fn diverged(&self) -> bool {
        self.diverged
    }

    /// The next queued prompt to verify, where the turn has a daemon opener.
    pub fn expected_opening(&self) -> Option<QueueItemId> {
        match self.anchors.get(self.through)?.anchor {
            RecordAnchor::TurnOpening(id) if !self.diverged => Some(id),
            RecordAnchor::TurnOpening(_)
            | RecordAnchor::Tool { .. }
            | RecordAnchor::Step { .. } => None,
        }
    }

    /// Match a daemon opening only by its physical queue identity.
    pub fn opening(&mut self, id: &str) -> Option<RunId> {
        let expected = self.expected_opening();
        if expected.is_none() || QueueItemId::new(id).ok() != expected {
            self.diverged = true;
            return None;
        }
        let matched = &self.anchors[self.through];
        self.boundary.previous = self.boundary.opening.replace(matched.sequence);
        self.through += 1;
        Some(matched.run_id)
    }

    /// A provider-only turn follows the last agreed message. A step inside
    /// a daemon turn is instead undone from that turn's opening message.
    pub fn boundary(&self, opened: bool) -> StepBoundary {
        if opened {
            self.boundary
        } else {
            StepBoundary {
                previous: self.boundary.opening,
                opening: None,
            }
        }
    }

    /// A non-queued prompt remains external on later reads. Matching it
    /// cannot authorize automatic recovery of the activity it opened.
    pub fn imported_prompt(&mut self, prompt: &RecordedPrompt) -> bool {
        self.match_step(
            prompt.digest.as_str(),
            Some(SessionEventType::UserMessageSent),
            None,
            RecordedBlockIdentity::IndexAndAttempt,
        )
    }

    /// Match the invocation in order, retaining its original delivery owner
    /// for a result that may appear several frames later.
    pub fn tool(&mut self, id: &str, server: Option<&str>) -> Option<SharedCall> {
        if !self.diverged
            && !id.is_empty()
            && let Some(ConversationAnchor {
                anchor:
                    RecordAnchor::Tool {
                        id: expected,
                        server: label,
                        ending,
                    },
                run_id,
                sequence,
            }) = self.anchors.get(self.through)
            && expected == id
            && label.as_deref() == server
        {
            self.through += 1;
            return Some(SharedCall {
                run_id: *run_id,
                sequence: *sequence,
                settled: ending.is_some(),
            });
        }
        self.diverged = true;
        None
    }

    /// Compare once per native block, even when a long thought spans several drafts.
    pub fn step(
        &mut self,
        id: &str,
        first: Option<&SessionEventDraft>,
        identity: RecordedBlockIdentity,
    ) -> bool {
        self.match_step(
            id,
            first.map(SessionEventDraft::event_type),
            first.and_then(SessionEventDraft::provider_block),
            identity,
        )
    }

    // Live thinking fragments are not anchors of their own, but committed imports can be.
    fn match_step(
        &mut self,
        id: &str,
        kind: Option<SessionEventType>,
        block: Option<ProviderBlock>,
        identity: RecordedBlockIdentity,
    ) -> bool {
        if self.diverged {
            return false;
        }
        if !id.is_empty()
            && matches!(
                self.anchors.get(self.through).map(|item| &item.anchor),
                Some(RecordAnchor::Step { id: expected, kind: event, block: stored })
                    if expected == id && Some(*event) == kind && identity.agrees(*stored, block)
            )
        {
            self.through += 1;
            return true;
        }
        self.diverged = kind != Some(SessionEventType::AgentThinkingUpdated);
        false
    }

    /// Returns the shared point and what each record holds beyond it.
    pub fn finish(self, steps: Vec<ProviderStep>) -> RecordReading {
        RecordReading {
            agreed_anchor: self.anchors[..self.through].last().cloned(),
            provider_steps: steps,
            missing_turn_openings: self.anchors[self.through..]
                .iter()
                .filter_map(|a| match a.anchor {
                    RecordAnchor::TurnOpening(id) => Some(id),
                    RecordAnchor::Step { .. } | RecordAnchor::Tool { .. } => None,
                })
                .collect(),
        }
    }
}

/// Drafts the same row a live frame carries, keeping its body with the event for one atomic write.
pub fn recorded_row(
    row: LateAppendableRow,
    body: Option<String>,
) -> Result<SessionEventDraft, SessionEventDraftError> {
    let (session_id, event, _) = row.into_event(None);
    let draft = SessionEventDraft::of_session(session_id, &event)?;
    Ok(match body {
        Some(body) => draft.with_content_body(body),
        None => draft,
    })
}

/// Recreates the consecutive pieces of one recorded summary with the live entry bound.
/// All pieces retain the same message and block. Fails if the event payload is invalid.
pub fn recorded_thinking(
    payload: RunAgentOutputPayload,
    body: &str,
) -> Result<Vec<SessionEventDraft>, SessionEventDraftError> {
    if body.is_empty() {
        return Ok(Vec::new());
    }
    let session_id = payload.session_id;
    let event = SessionEvent::AgentThinkingUpdated(AgentOutputPayload::Run(payload));
    let draft = SessionEventDraft::of_session(session_id, &event)?;
    Ok(split_reasoning_text(body)
        .into_iter()
        .map(|part| draft.clone().with_content_body(part.to_owned()))
        .collect())
}
