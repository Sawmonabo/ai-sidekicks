//! Which run position of its run an event belongs to: the rules the daemon stamps every event of a
//! run by, so a reader stamping a log follows the daemon's rules. A run position counts the
//! person's messages the run took, a turn's opening or a steer, not turns. A turn boundary or a
//! steer moves the run to its next position, an accepted rollback ends the epoch it rewound and
//! opens the next at its point, and a row stamped late or belonging to a tool call takes the
//! position it was made at. A message moved, while it waited, to another run takes that run and
//! the position that run stood at when it moved. Each accepted rollback cuts the epoch it rewound;
//! a position above its epoch's cut is superseded, and a later cut below an earlier epoch's point
//! supersedes that epoch's positions down to it too, because the earlier epoch's surviving prefix
//! is part of the history the later cut rewound.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::event::envelope::{
    EventCategory, SOURCE_EPOCH_PAYLOAD_KEY, SOURCE_POSITION_PAYLOAD_KEY, SourceEpoch,
    SourcePosition,
};
use crate::event::registry::SessionEventType;
use crate::run::id::RunId;
use crate::transcript::row::{SupersededMarker, TranscriptRunStamp};
use crate::wire::integer::SafeInt;

/// The event type of a turn boundary, which moves its run to the position its opening message
/// takes.
pub const TURN_STARTED_EVENT_TYPE: &str = SessionEventType::AgentTurnStarted.as_str();

/// The event types that move a run to a position of its own, one per message of the person's the
/// run took: a turn boundary and a steer.
pub const RUN_POSITION_EVENT_TYPES: [&str; 2] = [
    TURN_STARTED_EVENT_TYPE,
    SessionEventType::AgentTurnSteered.as_str(),
];

/// The event types that end a turn; every started turn takes exactly one of them.
pub const TURN_END_EVENT_TYPES: [&str; 3] = [
    SessionEventType::AgentTurnCompleted.as_str(),
    SessionEventType::AgentTurnInterrupted.as_str(),
    SessionEventType::AgentTurnFailed.as_str(),
];

/// The event type that opens a tool call; the call's later rows take the run position it opened
/// at.
pub const TOOL_CALL_OPENING_EVENT_TYPE: &str = SessionEventType::AgentToolCallInvoked.as_str();

/// The event type that moves one of the person's waiting messages to another run; the message's
/// sent row takes the run this row names and the stamp this row takes.
pub const MESSAGE_MOVED_EVENT_TYPE: &str = SessionEventType::UserMessageMoved.as_str();

/// The payload key a person's sent message and its move name the message's queue item by.
pub const QUEUE_ITEM_ID_PAYLOAD_KEY: &str = "queueItemId";

/// An execution epoch and a run position within it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochPosition {
    /// The execution epoch: `0` before any rollback.
    pub epoch: SourceEpoch,
    /// The run position within the epoch: the person's messages the run took in it, a turn's
    /// opening or a steer.
    pub position: SourcePosition,
}

/// Where every run starts: the first epoch, before the first of the person's messages it takes.
pub const RUN_START_POSITION: EpochPosition = EpochPosition {
    epoch: SourceEpoch(SafeInt::ZERO),
    position: SourcePosition(SafeInt::ZERO),
};

/// One epoch's cut: the run position above which its rows are superseded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupersedingCut {
    /// The epoch the rollback rewound.
    pub source_epoch: SourceEpoch,
    /// The run position above which the epoch's rows are superseded.
    pub point: SourcePosition,
}

/// A run's superseded turns: one cut per epoch an accepted rollback rewound, oldest first. The
/// k-th rollback rewound epoch k, so `cuts[epoch]` is that epoch's cut.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupersededTurns {
    /// The run.
    pub run_id: RunId,
    /// The cuts, one per rewound epoch, oldest first.
    pub cuts: Vec<SupersedingCut>,
}

/// A run's rollback targets in log order. Wait for the whole batch before
/// lowering earlier epochs, so reading a long history takes linear time.
#[derive(Default)]
pub struct RollbackCuts(Vec<SupersedingCut>);

impl RollbackCuts {
    /// Append one accepted rollback of the next epoch.
    pub fn push(&mut self, point: SourcePosition) {
        let source_epoch = u64::try_from(self.0.len())
            .ok()
            .and_then(SafeInt::new)
            .map(SourceEpoch)
            .expect("a run's rollbacks number far fewer than 2^53");
        self.0.push(SupersedingCut {
            source_epoch,
            point,
        });
    }

    /// Each epoch keeps positions through the lowest target from that epoch onward.
    pub fn finish(mut self, run_id: RunId) -> SupersededTurns {
        if let Some((last, earlier)) = self.0.split_last_mut() {
            let mut end = last.point;
            for cut in earlier.iter_mut().rev() {
                end = end.min(cut.point);
                cut.point = end;
            }
        }
        SupersededTurns {
            run_id,
            cuts: self.0,
        }
    }
}

/// Adds the run's next accepted rollback, which rewound epoch `turns.cuts.len()` to `point`. An
/// earlier epoch's point drops to it when it lies lower.
pub fn add_superseding_cut(turns: &SupersededTurns, point: SourcePosition) -> SupersededTurns {
    let mut batch = RollbackCuts(Vec::with_capacity(turns.cuts.len() + 1));
    batch.0.extend_from_slice(&turns.cuts);
    batch.push(point);
    batch.finish(turns.run_id)
}

/// The stamp a row of the run made at `source` carries, superseded when its epoch's cut lies
/// below it.
pub fn transcript_run_stamp_at(
    turns: &SupersededTurns,
    source: EpochPosition,
) -> TranscriptRunStamp {
    let superseded = usize::try_from(source.epoch.0.get())
        .ok()
        .and_then(|epoch| turns.cuts.get(epoch))
        .filter(|cut| source.position > cut.point)
        .map(|cut| SupersededMarker {
            target_position: cut.point,
        });
    TranscriptRunStamp {
        run_id: turns.run_id,
        position: source.position,
        epoch: source.epoch,
        superseded,
        unseen: None,
    }
}

/// Where a turn boundary or a steer moves its run: to the position its payload supplies, which a
/// steer always carries, else the next.
pub fn standing_after_message_taken(
    standing: EpochPosition,
    payload: &Map<String, Value>,
) -> EpochPosition {
    let supplied = payload.get("position").and_then(whole_number_of);
    let position = SourcePosition(supplied.unwrap_or_else(|| {
        SafeInt::new(standing.position.0.get() + 1)
            .expect("a run's turns number far fewer than 2^53")
    }));
    EpochPosition {
        epoch: standing.epoch,
        position,
    }
}

/// Where an accepted rollback to `target_position` moves its run: the next epoch, at that
/// position.
pub fn standing_after_rollback(
    standing: EpochPosition,
    target_position: SourcePosition,
) -> EpochPosition {
    EpochPosition {
        epoch: SourceEpoch(
            SafeInt::new(standing.epoch.0.get() + 1)
                .expect("a run's rollbacks number far fewer than 2^53"),
        ),
        position: target_position,
    }
}

/// The epoch and run position a row appended after a cut is stamped with, or `None` for a row
/// delivered in time, which carries neither.
pub fn stamped_source_of(payload: &Map<String, Value>) -> Option<EpochPosition> {
    Some(EpochPosition {
        epoch: SourceEpoch(
            payload
                .get(SOURCE_EPOCH_PAYLOAD_KEY)
                .and_then(whole_number_of)?,
        ),
        position: SourcePosition(
            payload
                .get(SOURCE_POSITION_PAYLOAD_KEY)
                .and_then(whole_number_of)?,
        ),
    })
}

/// The tool call a row of `category` belongs to, or `None` for a row of no tool call.
pub fn transcript_tool_call_id_of(
    category: Option<EventCategory>,
    payload: &Map<String, Value>,
) -> Option<&str> {
    if category == Some(EventCategory::ToolActivity) {
        payload.get("toolCallId")?.as_str()
    } else {
        None
    }
}

/// The queue item whose sent row a row of `event_type` moves to the run it names, or `None` for a
/// row that moves none.
pub fn moved_message_id_of<'payload>(
    event_type: &str,
    payload: &'payload Map<String, Value>,
) -> Option<&'payload str> {
    if event_type == MESSAGE_MOVED_EVENT_TYPE {
        payload.get(QUEUE_ITEM_ID_PAYLOAD_KEY)?.as_str()
    } else {
        None
    }
}

/// A JSON number that is a whole number from 0 to 2^53 − 1.
fn whole_number_of(value: &Value) -> Option<SafeInt<0>> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|number| number.fract() == 0.0 && *number >= 0.0)
                .map(|number| {
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "a whole, non-negative double; SafeInt bounds it below"
                    )]
                    let whole = number as u64;
                    whole
                })
        })
        .and_then(SafeInt::new)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{Map, Value};

    use super::{
        EpochPosition, SupersededTurns, add_superseding_cut, moved_message_id_of,
        stamped_source_of, standing_after_message_taken, standing_after_rollback,
        transcript_run_stamp_at, transcript_tool_call_id_of,
    };
    use crate::event::envelope::{EventCategory, SourcePosition};
    use crate::transcript::row::TranscriptRunStamp;

    /// The table the stamping tests read.
    const CASES: &str = include_str!("../../tests/fixtures/transcript/turn-attribution.json");

    /// The step a case takes, as the cases write it.
    #[derive(Deserialize)]
    #[serde(
        tag = "step",
        rename_all = "camelCase",
        rename_all_fields = "camelCase",
        deny_unknown_fields
    )]
    enum TurnCase {
        AddSupersedingCut {
            note: String,
            turns: SupersededTurns,
            point: SourcePosition,
            expected: SupersededTurns,
        },
        TranscriptRunStampAt {
            note: String,
            turns: SupersededTurns,
            source: EpochPosition,
            expected: TranscriptRunStamp,
        },
        StandingAfterMessageTaken {
            note: String,
            standing: EpochPosition,
            payload: Map<String, Value>,
            expected: EpochPosition,
        },
        StandingAfterRollback {
            note: String,
            standing: EpochPosition,
            target_position: SourcePosition,
            expected: EpochPosition,
        },
        StampedSourceOf {
            note: String,
            payload: Map<String, Value>,
            expected: Option<EpochPosition>,
        },
        TranscriptToolCallIdOf {
            note: String,
            category: Option<EventCategory>,
            payload: Map<String, Value>,
            expected: Option<String>,
        },
        MovedMessageIdOf {
            note: String,
            event_type: String,
            payload: Map<String, Value>,
            expected: Option<String>,
        },
    }

    #[test]
    fn a_run_stamps_its_turns_as_the_client_stamps_them() {
        let cases: Vec<TurnCase> = serde_json::from_str(CASES).expect("the cases read");
        for case in cases {
            match case {
                TurnCase::AddSupersedingCut {
                    note,
                    turns,
                    point,
                    expected,
                } => {
                    assert_eq!(add_superseding_cut(&turns, point), expected, "{note}");
                }
                TurnCase::TranscriptRunStampAt {
                    note,
                    turns,
                    source,
                    expected,
                } => {
                    assert_eq!(transcript_run_stamp_at(&turns, source), expected, "{note}");
                }
                TurnCase::StandingAfterMessageTaken {
                    note,
                    standing,
                    payload,
                    expected,
                } => {
                    assert_eq!(
                        standing_after_message_taken(standing, &payload),
                        expected,
                        "{note}"
                    );
                }
                TurnCase::StandingAfterRollback {
                    note,
                    standing,
                    target_position,
                    expected,
                } => {
                    assert_eq!(
                        standing_after_rollback(standing, target_position),
                        expected,
                        "{note}"
                    );
                }
                TurnCase::StampedSourceOf {
                    note,
                    payload,
                    expected,
                } => {
                    assert_eq!(stamped_source_of(&payload), expected, "{note}");
                }
                TurnCase::TranscriptToolCallIdOf {
                    note,
                    category,
                    payload,
                    expected,
                } => {
                    assert_eq!(
                        transcript_tool_call_id_of(category, &payload),
                        expected.as_deref(),
                        "{note}"
                    );
                }
                TurnCase::MovedMessageIdOf {
                    note,
                    event_type,
                    payload,
                    expected,
                } => {
                    assert_eq!(
                        moved_message_id_of(&event_type, &payload),
                        expected.as_deref(),
                        "{note}"
                    );
                }
            }
        }
    }
}
