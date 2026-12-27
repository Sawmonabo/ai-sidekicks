//! The provider-neutral shapes a record compare reads on its two sides: the daemon's anchors, read
//! from the session's own log, and the reading a driver answers from the provider's active record.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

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
    /// The session's anchors, oldest first.
    pub anchors: Arc<[ConversationAnchor]>,
}

/// A provider item within the run that opened it. A helper and its lead can share both a
/// provider binding and a tool call id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReorderItemId {
    /// The run the item belongs to.
    pub run_id: RunId,
    /// The provider's id, unchanged for delivery and diagnostics.
    pub provider_id: String,
}

impl ReorderItemId {
    /// Identifies one item of `run_id`.
    pub fn new(run_id: RunId, provider_id: impl Into<String>) -> Self {
        Self {
            run_id,
            provider_id: provider_id.into(),
        }
    }
}

/// The rows imported for each item on resume, so live delivery can skip only those same rows.
pub type WrittenItems = BTreeMap<ReorderItemId, BTreeSet<SessionEventType>>;

/// A point both the daemon's log and the provider's record name by the same id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RecordAnchor {
    /// A turn's opening, by the daemon's queued message id the provider keeps as its own prompt
    /// id.
    TurnOpening(QueueItemId),
    /// A step, by the provider's own id of it: a tool call's id or a message's.
    Step(String),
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

/// A step the provider's record holds past the agreed anchor.
#[derive(Debug)]
pub struct ProviderStep {
    /// The provider's own id of the step: a tool call's id or a message's.
    pub provider_id: String,
    /// What the step did.
    pub effect: StepEffect,
    /// Whether one of the daemon's queued messages opened the step's turn.
    pub is_opened_by_daemon_message: bool,
    /// The provider's transcript rows in delivery order.
    pub rows: Vec<SessionEventDraft>,
}

/// A driver's reading of the provider's active record against the daemon's anchors.
#[derive(Debug)]
pub struct RecordReading {
    /// The newest of the daemon's anchors the provider's active record holds, or `None` when it
    /// holds none of them.
    pub agreed_anchor: Option<RecordAnchor>,
    /// The record's steps after the agreed anchor, oldest first.
    pub provider_steps: Vec<ProviderStep>,
    /// The daemon's turn openings after the agreed anchor that the record lacks, oldest first.
    pub missing_turn_openings: Vec<QueueItemId>,
}

/// Accumulates a driver's active conversation in chronological order. Each newer match drops
/// the steps at or before it so only the surplus survives the read.
pub struct RecordComparison<'a> {
    anchors: &'a [ConversationAnchor],
    indices: HashMap<&'a RecordAnchor, usize>,
    through: usize,
    steps: Vec<ProviderStep>,
}

impl<'a> RecordComparison<'a> {
    /// Starts at the boundary before the first turn.
    pub fn new(anchors: &'a [ConversationAnchor]) -> Self {
        Self {
            anchors,
            indices: anchors
                .iter()
                .enumerate()
                .map(|(i, a)| (&a.anchor, i))
                .collect(),
            through: 0,
            steps: Vec::new(),
        }
    }

    /// Whether the session knows this anchor, so a paged reader can stop at a shared turn.
    pub fn contains(&self, anchor: &RecordAnchor) -> bool {
        self.position(anchor).is_some()
    }

    /// The run this prompt opened in the session. A match advances the agreed point.
    pub fn opening(&mut self, id: &str) -> Option<RunId> {
        self.advance(&RecordAnchor::TurnOpening(QueueItemId::new(id).ok()?))
    }

    /// The zero-based position of a match, before filtering out discarded branches.
    pub fn position(&self, anchor: &RecordAnchor) -> Option<usize> {
        self.indices.get(anchor).copied()
    }

    /// Advances to a known step, or keeps the unseen step with its rows.
    pub fn step(&mut self, step: ProviderStep) {
        if self
            .advance(&RecordAnchor::Step(step.provider_id.clone()))
            .is_none()
        {
            self.steps.push(step);
        }
    }

    fn advance(&mut self, anchor: &RecordAnchor) -> Option<RunId> {
        let index = self.position(anchor)?;
        if index >= self.through {
            self.through = index + 1;
            self.steps.clear();
        }
        Some(self.anchors[index].run_id)
    }

    /// Returns the shared point and what each record holds beyond it.
    pub fn finish(self) -> RecordReading {
        RecordReading {
            agreed_anchor: self.anchors[..self.through]
                .last()
                .map(|a| a.anchor.clone()),
            provider_steps: self.steps,
            missing_turn_openings: self.anchors[self.through..]
                .iter()
                .filter_map(|a| match a.anchor {
                    RecordAnchor::TurnOpening(id) => Some(id),
                    RecordAnchor::Step(_) => None,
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
