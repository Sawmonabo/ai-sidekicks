//! Codex keeps a live item's id across notifications but renumbers the item in history.
//! Pair the two views by run, native turn and ordinal, for either lead or helper.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::record_reading::ReorderItemId;

use crate::delivery::memory::CodexDeliveryMemory;
use crate::session::history::record::compaction_occurrence;
use crate::session::inbound::CodexNotification;
use crate::transport::connection::read_codex_object;

use super::{CompactionItemFrame, FrameItem};

/// One current turn per registered thread, plus the bounded suffix of a resume hold.
#[derive(Default)]
pub(crate) struct CompactionOccurrences {
    turns: HashMap<String, Turn>,
    held: HashMap<(String, String), usize>,
}

struct Turn {
    id: String,
    run_id: RunId,
    ordinal: usize,
    completed: HashSet<String>,
}

impl CompactionOccurrences {
    /// Count distinct buffered completions through each thread's scan. Codex
    /// regenerates history ids without a boundary timestamp, so a new completion
    /// during the listing can still be indistinguishable from a replay.
    pub(crate) fn resume<'a>(&mut self, completions: impl Iterator<Item = &'a CodexNotification>) {
        let mut held = HashMap::new();
        for frame in completions {
            if let Some(frame) = read_codex_object::<CompactionItemFrame>(frame.params.get())
                && let Some(item) = frame.item.filter(FrameItem::is_compaction_item)
                && let (Some(thread), Some(turn), Some(id)) =
                    (frame.thread_id, frame.turn_id, item.id)
                && !id.is_empty()
            {
                held.entry((thread, turn))
                    .or_insert_with(HashSet::new)
                    .insert(id);
            }
        }
        self.turns.clear();
        self.held = held
            .into_iter()
            .map(|(key, ids)| (key, ids.len()))
            .collect();
    }

    /// Release this thread's last deduplication set when its registration ends.
    pub(crate) fn forget(&mut self, thread: &str) {
        self.turns.remove(thread);
    }

    /// Repeated starts and completions of the same native item have no new effect.
    pub(super) fn completed(&self, thread: &str, turn: &str, run_id: RunId, item: &str) -> bool {
        self.turns.get(thread).is_some_and(|current| {
            current.id == turn && current.run_id == run_id && current.completed.contains(item)
        })
    }
}

impl CodexDeliveryMemory {
    fn compaction_turn(&mut self, thread: &str, turn: &str, run_id: RunId) -> &mut Turn {
        if self
            .compaction_occurrences
            .turns
            .get(thread)
            .is_none_or(|current| current.id != turn || current.run_id != run_id)
        {
            let held = self
                .compaction_occurrences
                .held
                .remove(&(thread.to_owned(), turn.to_owned()))
                .unwrap_or_default();
            let ordinal = self.prior_compactions(run_id, turn, held);
            self.compaction_occurrences.turns.insert(
                thread.to_owned(),
                Turn {
                    id: turn.to_owned(),
                    run_id,
                    ordinal,
                    completed: HashSet::new(),
                },
            );
        }
        self.compaction_occurrences
            .turns
            .get_mut(thread)
            .expect("inserted the observed turn")
    }

    /// Skip a start whose completed boundary is already visible after the comparison.
    pub(super) fn imported_compaction(&mut self, thread: &str, turn: &str, run_id: RunId) -> bool {
        let ordinal = self.compaction_turn(thread, turn, run_id).ordinal;
        let occurrence = compaction_occurrence(turn, ordinal);
        let key = ReorderItemId::new(run_id, occurrence.as_str());
        self.has_written_row(&key, SessionEventType::SessionContextCompacted)
    }

    /// Consume an overlapping imported boundary once, otherwise identify the live row.
    pub(super) fn complete_compaction(
        &mut self,
        thread: &str,
        turn: &str,
        run_id: RunId,
        id: String,
    ) -> Option<Sha256Hex> {
        let current = self.compaction_turn(thread, turn, run_id);
        if !current.completed.insert(id) {
            return None;
        }
        let occurrence = compaction_occurrence(turn, current.ordinal);
        current.ordinal += 1;
        let key = ReorderItemId::new(run_id, occurrence.as_str());
        (!self.take_written_row(&key, SessionEventType::SessionContextCompacted))
            .then_some(occurrence)
    }
}
