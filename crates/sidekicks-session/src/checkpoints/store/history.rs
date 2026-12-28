//! The exact writes selected before publication, shared by stored and live comparisons.

use rusqlite::Row;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::stored_column::{
    optional_text_column, safe_int_column, text_column,
};

use super::predecessor::Predecessor;
use super::{Checkpoint, CommandWindowId, snapshot_id};

/// A shared result can displace this session's own write until that result is retired.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(in crate::checkpoints) struct WriteHistory {
    pub(super) latest: CheckpointWrite,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) earlier_own_writes: Vec<CheckpointWrite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) predecessor: Option<Box<Predecessor>>,
}

/// A checkpoint sequence can be reused. The owner, caller and recording identify its write.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(in crate::checkpoints) struct CheckpointWrite {
    pub(super) session_id: SessionId,
    checkpoint_id: SnapshotId,
    sequence: SafeInt<0>,
    recorded_at: WireInstant,
    pub(super) window_id: Option<CommandWindowId>,
    tool_call_id: Option<ToolCallId>,
    executing_run_id: Option<RunId>,
    /// Live recovery also checks for an in-place retirement of the stored result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::checkpoints) stored_result: Option<Sha256Hex>,
}

impl WriteHistory {
    /// Select the author of the last result without claiming any preceding writes.
    pub(in crate::checkpoints) fn new(latest: CheckpointWrite) -> Self {
        Self {
            latest,
            earlier_own_writes: Vec::new(),
            predecessor: None,
        }
    }

    /// Follow the writes in order. Only a helper can retire all its own versions.
    pub(in crate::checkpoints) fn record(&mut self, write: CheckpointWrite, point: &Checkpoint) {
        let prior = std::mem::replace(&mut self.latest, write);
        if !point.is_helper() && self.latest.session_id == point.session_id {
            self.earlier_own_writes.clear();
        } else if prior.session_id == point.session_id {
            self.earlier_own_writes.push(prior);
        }
    }
}

impl CheckpointWrite {
    /// Read the six columns starting at checkpoint_id. A null id excludes this row.
    pub(in crate::checkpoints) fn read(
        row: &Row<'_>,
        offset: usize,
        session_id: SessionId,
    ) -> rusqlite::Result<Option<Self>> {
        let Some(checkpoint_id) = optional_text_column(row, offset, snapshot_id)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            session_id,
            checkpoint_id,
            sequence: safe_int_column(row, offset + 1)?,
            recorded_at: text_column(row, offset + 2, WireInstant::try_from)?,
            window_id: optional_text_column(row, offset + 3, |text| CommandWindowId::parse(&text))?,
            tool_call_id: optional_text_column(row, offset + 4, ToolCallId::new)?,
            executing_run_id: optional_text_column(row, offset + 5, |text| RunId::new(&text))?,
            stored_result: None,
        }))
    }
}
