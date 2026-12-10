//! The provider-neutral shapes a record compare reads on its two sides: the daemon's anchors, read
//! from the session's own log, and the reading a driver answers from the provider's active record.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;

/// A point both the daemon's log and the provider's record name by the same id.
#[derive(Clone, Debug, PartialEq, Eq)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepEffect {
    /// It read and changed nothing.
    ReadOnly,
    /// It may have changed something.
    Changes,
    /// The record does not say enough to tell.
    Unreadable,
}

/// A step the provider's record holds past the agreed anchor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStep {
    /// The provider's own id of the step: a tool call's id or a message's.
    pub provider_id: String,
    /// What the step did.
    pub effect: StepEffect,
    /// Whether one of the daemon's queued messages opened the step's turn.
    pub is_opened_by_daemon_message: bool,
}

/// A driver's reading of the provider's active record against the daemon's anchors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordReading {
    /// The newest of the daemon's anchors the provider's active record holds, or `None` when it
    /// holds none of them.
    pub agreed_anchor: Option<RecordAnchor>,
    /// The record's steps after the agreed anchor, oldest first.
    pub provider_steps: Vec<ProviderStep>,
    /// The daemon's turn openings after the agreed anchor that the record lacks, oldest first.
    pub missing_turn_openings: Vec<QueueItemId>,
}
