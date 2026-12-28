//! Portable checkpoint history and retirement of locally held captures on return.

use std::collections::{BTreeMap, HashMap};

use rusqlite::Connection;
use sidekicks_contracts::event::envelope::SourcePosition;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::run::control::AgentRunRolledBackEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::history::METADATA_BYTES;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio_util::sync::CancellationToken;

use super::{
    CopiedRuns, ForkError, TransferError, TransferIds, changed, check_cancel, files, invalid_field,
};
use crate::checkpoints::restore_cuts::retire_returned_points;
use crate::checkpoints::store::kept::visit_fork_checkpoints;
use crate::checkpoints::store::uncovered::transferred::{TransferredWork, WorkReader};
use crate::checkpoints::store::{Checkpoint, insert_checkpoint_statement};
use crate::run::superseded::SupersededTurnsReadError;

pub(super) type Anchor = (Checkpoint, Option<QueueItemId>, TransferredWork);

impl From<SupersededTurnsReadError> for TransferError {
    fn from(error: SupersededTurnsReadError) -> Self {
        Self::History(ForkError::from(error))
    }
}

// Bound the temporary run and rollback cache separately from the retained anchors.
// A skipped checkpoint can grow the cache without adding bytes to the transfer.
fn budget(cancel: &CancellationToken) -> impl FnMut(usize) -> Result<(), TransferError> + '_ {
    let mut remaining = METADATA_BYTES;
    move |bytes| {
        check_cancel(cancel)?;
        remaining = remaining.checked_sub(bytes).ok_or_else(files::too_large)?;
        Ok(())
    }
}

pub(super) fn capture(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    session: SessionId,
    cancel: &CancellationToken,
) -> Result<Vec<Anchor>, TransferError> {
    let mut work = WorkReader::new(reader)?;
    let mut charge = budget(cancel);
    let mut points = Vec::new();
    charge(2)?;
    // A steer may already have been undone. Choose the last surviving position
    // of each Git turn, even if its opening and steers were sent out of order.
    let mut last = HashMap::new();
    visit_fork_checkpoints(reader, damaged, session, budget(cancel), |stored| {
        let point = stored.checkpoint;
        if point.is_bring_back() {
            return Ok(());
        }
        // Reserve both separators now. WorkReader charges the report as it reads it.
        charge(json_utf8_byte_length(&(&point, &stored.turn_opening_id))? + 2)?;
        let position = (point.turn.position, point.message_sequence);
        let end = last
            .entry((point.run_id, point.turn_number))
            .or_insert(position);
        *end = (*end).max(position);
        points.push((point, stored.turn_opening_id));
        Ok(())
    })?;
    points
        .into_iter()
        .map(|(point, opening)| {
            let last_in_turn = last.get(&(point.run_id, point.turn_number))
                == Some(&(point.turn.position, point.message_sequence));
            let report = work.capture(&point, last_in_turn, &mut charge)?;
            Ok((point, opening, report))
        })
        .collect()
}

/// Only rollbacks in the verified suffix can newly supersede a retained point.
/// Every such cut reaches every epoch in the prefix, so the lowest target of
/// each run decides which of its previously kept positions have been cut away.
#[derive(Default)]
pub(super) struct ReturningCuts(HashMap<RunId, SourcePosition>);

impl ReturningCuts {
    pub(super) fn observe(&mut self, rollback: &AgentRunRolledBackEvent) {
        let target = rollback.target_position;
        let end = self.0.entry(rollback.run_id).or_insert(target);
        *end = (*end).min(target);
    }

    fn reaches(&self, point: &Checkpoint) -> bool {
        self.0
            .get(&point.run_id)
            .is_some_and(|end| point.turn.position > *end)
    }
}

pub(super) fn restore(
    restore: &super::Restore<'_>,
    ids: &mut TransferIds,
    runs: &CopiedRuns,
    sequences: &BTreeMap<i64, SafeInt<0>>,
    head: Option<i64>,
    cuts: &ReturningCuts,
    anchors: Vec<Anchor>,
) -> Result<Vec<WriteStatement>, TransferError> {
    let super::Restore {
        reader,
        damaged,
        cancel,
        ..
    } = *restore;
    let session = ids.destination;
    let mut statements = Vec::new();
    let mut charge = budget(cancel);
    if !cuts.0.is_empty() {
        let mut retired = Vec::new();
        charge(2)?;
        visit_fork_checkpoints(reader, damaged, session, budget(cancel), |stored| {
            let point = stored.checkpoint;
            if !point.is_bring_back() && cuts.reaches(&point) {
                charge(json_utf8_byte_length(&point.checkpoint_id)? + 1)?;
                retired.push(point.checkpoint_id);
            }
            Ok(())
        })?;
        if !retired.is_empty() {
            statements.extend(retire_returned_points(session, &retired));
        }
    }
    let mut work = WorkReader::new(reader)?;
    for (mut point, opening, mut report) in anchors {
        check_cancel(cancel)?;
        if point.session_id != ids.source || point.is_bring_back() {
            return Err(changed());
        }
        let sequence = sequences
            .get(&i64::from(point.message_sequence))
            .ok_or_else(changed)?;
        point.session_id = session;
        point.message_sequence = *sequence;
        point.run_id = RunId::new(&ids.map(&point.run_id)).map_err(invalid_field)?;
        if !runs.contains(point.run_id) {
            return Err(changed());
        }
        point.checkpoint_id =
            SnapshotId::new(ids.map(point.checkpoint_id.as_str())).ok_or_else(changed)?;
        if ids.copying() {
            report.remap(|run| ids.copied_run(run));
        }
        if head.is_some_and(|head| i64::from(*sequence) <= head) {
            if cuts.reaches(&point) {
                return Err(changed());
            }
            report = work.reconcile(&point, report, &mut charge)?;
        } else {
            let opening = opening
                .map(|item| QueueItemId::new(&ids.map(&item)).map_err(invalid_field))
                .transpose()?;
            statements.push(insert_checkpoint_statement(&point, opening));
        }
        statements.extend(report.statement(&point));
    }
    Ok(statements)
}
