//! A provider can finish a public summary while the daemon is down. The live pieces
//! already on disk are not execution anchors. Compare only the open row each draft would
//! join and admit only a proven extension before counting steps or replaying a pending import.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordReading, ReorderItemId,
};
use sidekicks_session::run::conversation_anchors::RecoveryPrefix;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::SessionEventReads;
use sidekicks_store::transcript::rejoin::RowReads;

use super::{RecoveryDecisionError, RecoveryDecisions};

impl RecoveryDecisions {
    /// Return the remaining drafts and any summaries whose held frames are already accounted
    /// for, including those covered by an earlier pending import. Fails on a database error.
    pub(super) async fn reconcile_reasoning(
        &self,
        mut reading: RecordReading,
        params: &ReadRecordParams,
        prefix: &RecoveryPrefix,
    ) -> Result<(RecordReading, HashSet<ReorderItemId>), RecoveryDecisionError> {
        let run = params.run_id;
        let session = params.session_id;
        let mut covered = HashSet::new();
        let Some(&through) = prefix.live_thinking.get(&run) else {
            return Ok((reading, covered));
        };
        let candidate = move |step: &ProviderStep| {
            step.item.run_id == run
                && step
                    .rows
                    .iter()
                    .any(|row| row.event_type() == SessionEventType::AgentThinkingUpdated)
        };
        if !reading.provider_steps.iter().any(candidate) {
            return Ok((reading, covered));
        }
        self.reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let reads = SessionEventReads::new(&snapshot, |_| Some(through + 1));
                let rows = RowReads::new(&reads, &snapshot, &session);
                let mut remaining = Vec::with_capacity(reading.provider_steps.len());
                for mut step in reading.provider_steps {
                    if candidate(&step) && trim_blocks(&snapshot, &rows, &mut step, through)? {
                        covered.insert(step.item.clone());
                        if step.rows.is_empty() {
                            continue;
                        }
                    }
                    remaining.push(step);
                }
                reading.provider_steps = remaining;
                Ok((reading, covered))
            })
            .await
    }
}

// A single Claude message may carry multiple blocks and a long block may span drafts.
// Match native text across draft boundaries, then retain the original metadata on each suffix.
fn trim_blocks(
    reader: &Connection,
    rows: &RowReads<'_, '_, impl Fn(&SessionId) -> Option<i64>>,
    step: &mut ProviderStep,
    through: i64,
) -> rusqlite::Result<bool> {
    let mut blocks = HashMap::<i64, Vec<(usize, &str)>>::new();
    for (index, draft) in step.rows.iter().enumerate() {
        if let Some((anchor, text)) = draft.open_thinking_piece(reader)?
            && anchor <= through
        {
            blocks.entry(anchor).or_default().push((index, text));
        }
    }
    let mut changes = HashMap::new();
    for (anchor, parts) in blocks {
        let text: String = parts.iter().map(|(_, part)| *part).collect();
        let bound = i64::try_from(text.len()).expect("a string's length fits in i64");
        let Some(pieces) = rows.row_members(&[anchor], through, bound)?.remove(&anchor) else {
            continue;
        };
        // As in live delivery, committed pieces stand if the completion differs. The
        // bounded read also withholds text when the stored row is longer than the snapshot.
        // Neither case supplies a suffix, but both still need the held replay guard.
        let rest = pieces
            .iter()
            .try_fold(text.as_str(), |rest, piece| {
                rest.strip_prefix(piece.text.as_deref()?)
            })
            .unwrap_or_default();
        let mut skip = text.len() - rest.len();
        for (index, part) in parts {
            if skip == 0 {
                break;
            }
            if skip >= part.len() {
                changes.insert(index, None);
                skip -= part.len();
            } else {
                changes.insert(index, Some(part[skip..].to_owned()));
                break;
            }
        }
    }
    if changes.is_empty() {
        return Ok(false);
    }
    step.rows = std::mem::take(&mut step.rows)
        .into_iter()
        .enumerate()
        .filter_map(|(index, draft)| match changes.remove(&index) {
            Some(Some(body)) => Some(draft.with_content_body(body)),
            Some(None) => None,
            None => Some(draft),
        })
        .collect();
    Ok(true)
}
