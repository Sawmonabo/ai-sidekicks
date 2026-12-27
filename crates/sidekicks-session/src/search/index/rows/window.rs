//! Search keys identify rows. Session cursors and damage cutoffs identify log positions.

use std::cmp::Reverse;
use std::collections::HashMap;

use rusqlite::OptionalExtension;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::MAX_SAFE_SIGNED_INTEGER;
use sidekicks_search::index::IndexRowKind;
use sidekicks_store::database::statement::json_list_value;
use sidekicks_store::database::stored_column::unsigned_integer_column;

use super::{INDEX_BATCH_ROW_LIMIT, IndexRowReader};
use crate::search::index::columns::{index_key_of, index_row_kind_of, source_rowid_of};

impl IndexRowReader<'_> {
    /// Keeps events strictly between the cursors and before damage, newest first for transcript
    /// searches. Across sessions, keep the index's relevance order and all non-event hits.
    pub(in crate::search) fn limit_event_keys(
        &self,
        session_id: &SessionId,
        keys: &mut Vec<u64>,
        before: Option<i64>,
        after: Option<i64>,
    ) -> rusqlite::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let before = self
            .read_bound
            .min(before.unwrap_or(MAX_SAFE_SIGNED_INTEGER));
        let session = session_id.text();
        let copied: bool = self.reader.query_row(
            "SELECT EXISTS (SELECT 1 FROM session_events WHERE session_id = ? AND historical = 1)",
            [session.as_str()],
            |row| row.get(0),
        )?;
        let event = |key| index_row_kind_of(key) == IndexRowKind::Event;
        if !copied {
            // Only appends. A seek in the sequence index finds each boundary even when the
            // cursor itself did not match the query. The index already has descending keys.
            if before == MAX_SAFE_SIGNED_INTEGER && after.is_none() {
                return Ok(());
            }
            let mut statement = self.reader.prepare_cached(
                "SELECT rowid FROM session_events WHERE session_id = ? AND sequence < ?
                 ORDER BY sequence DESC LIMIT 1",
            )?;
            let mut highest_before = |sequence| {
                let rowid = statement
                    .query_row((session.as_str(), sequence), |row| {
                        unsigned_integer_column(row, 0)
                    })
                    .optional()?;
                Ok::<_, rusqlite::Error>(
                    rowid.map_or(0, |id| index_key_of(id, IndexRowKind::Event)),
                )
            };
            let upper = highest_before(before)?;
            // The cursor codec bounds sequences to the safe integer range.
            let lower = after
                .map(|sequence| highest_before(sequence + 1))
                .transpose()?
                .unwrap_or(0);
            if self.is_transcript_search {
                keys.truncate(keys.partition_point(|&key| key > lower));
                keys.drain(..keys.partition_point(|&key| key > upper));
            } else {
                keys.retain(|&key| !event(key) || (lower < key && key <= upper));
            }
            return Ok(());
        }

        // Repair can insert an earlier event after a later one. Look up only matching rowids,
        // in bounded batches, without reading their bodies or walking the entire log.
        let mut positions = HashMap::new();
        let mut statement = self.reader.prepare(
            "SELECT event.rowid, event.sequence FROM json_each(?1) AS hit
             CROSS JOIN session_events AS event
             WHERE event.rowid = hit.value AND event.session_id = ?2
               AND event.sequence < ?3 AND (?4 IS NULL OR event.sequence > ?4)",
        )?;
        for batch in keys.chunks(INDEX_BATCH_ROW_LIMIT) {
            let ids: Vec<_> = batch
                .iter()
                .copied()
                .filter(|&key| event(key))
                .map(source_rowid_of)
                .collect();
            let mut matches =
                statement.query((json_list_value(&ids), session.as_str(), before, after))?;
            while let Some(row) = matches.next()? {
                let key = index_key_of(unsigned_integer_column(row, 0)?, IndexRowKind::Event);
                positions.insert(key, row.get::<_, i64>(1)?);
            }
        }
        if self.is_transcript_search {
            keys.retain(|key| positions.contains_key(key));
            keys.sort_unstable_by_key(|key| Reverse(positions[key]));
        } else {
            keys.retain(|&key| !event(key) || positions.contains_key(&key));
        }
        Ok(())
    }
}
