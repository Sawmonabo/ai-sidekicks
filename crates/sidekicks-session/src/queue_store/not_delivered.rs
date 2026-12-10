//! How a not-delivered item's reason is kept in its row: its kind in `not_delivered_reason`, a
//! hook's words, where it gave any, in `not_delivered_words`, and a held compaction's own refusal
//! or failure in `not_compacted` as its JSON; and the read that pairs them back, refusing a row
//! whose columns do not pair, as the table's checks refuse to write one.

use std::borrow::Cow;

use rusqlite::Row;
use rusqlite::types::Value as SqlValue;
use sidekicks_contracts::provider::driver::compaction::CompactionNotApplied;
use sidekicks_contracts::run::queue::{QueueItemNotDeliveredKind, QueueItemNotDeliveredReason};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::statement::nullable_text_binding;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column};

/// A stored state paired with a reason only a not-delivered item carries, or a reason paired with
/// a member only another kind carries, or one lacking its own, which the table's checks refuse to
/// write.
#[derive(Debug, thiserror::Error)]
#[error("the stored queue item state and its not-delivered reason do not pair")]
struct UnpairedNotDeliveredReason;

/// The bindings `@reason`, `@words` and `@not_compacted` of `reason`, all null for none.
pub(super) fn reason_bindings(
    reason: Option<&QueueItemNotDeliveredReason>,
) -> [(Cow<'static, str>, SqlValue); 3] {
    let kind = reason.map(|reason| <&'static str>::from(QueueItemNotDeliveredKind::from(reason)));
    let (words, compaction) = match reason {
        Some(QueueItemNotDeliveredReason::RefusedByHook { words }) => {
            (words.as_ref().map(|words| words.as_str().to_owned()), None)
        }
        Some(QueueItemNotDeliveredReason::NotCompacted { compaction }) => (
            None,
            Some(
                serde_json::to_string(compaction)
                    .expect("a compaction's answer of typed members serializes to JSON"),
            ),
        ),
        Some(QueueItemNotDeliveredReason::TimedOut {} | QueueItemNotDeliveredReason::Failed {})
        | None => (None, None),
    };
    [
        nullable_text_binding("@reason", kind),
        nullable_text_binding("@words", words.as_deref()),
        nullable_text_binding("@not_compacted", compaction.as_deref()),
    ]
}

/// The reason a row of `COLUMNS` keeps, `None` on an item never not delivered; fails with
/// `rusqlite::Error::FromSqlConversionFailure` when its columns do not pair.
pub(super) fn read_reason(row: &Row<'_>) -> rusqlite::Result<Option<QueueItemNotDeliveredReason>> {
    let kind: Option<QueueItemNotDeliveredKind> = optional_text_column(row, 3, closed_word)?;
    let words = optional_text_column(row, 12, FreeFormText::new)?;
    let compaction = optional_text_column(row, 13, |text| {
        serde_json::from_str::<CompactionNotApplied>(&text)
    })?;
    Ok(match (kind, words, compaction) {
        (None, None, None) => None,
        (Some(QueueItemNotDeliveredKind::TimedOut), None, None) => {
            Some(QueueItemNotDeliveredReason::TimedOut {})
        }
        (Some(QueueItemNotDeliveredKind::Failed), None, None) => {
            Some(QueueItemNotDeliveredReason::Failed {})
        }
        (Some(QueueItemNotDeliveredKind::RefusedByHook), words, None) => {
            Some(QueueItemNotDeliveredReason::RefusedByHook { words })
        }
        (Some(QueueItemNotDeliveredKind::NotCompacted), None, Some(compaction)) => {
            Some(QueueItemNotDeliveredReason::NotCompacted { compaction })
        }
        (
            Some(
                QueueItemNotDeliveredKind::TimedOut
                | QueueItemNotDeliveredKind::Failed
                | QueueItemNotDeliveredKind::RefusedByHook
                | QueueItemNotDeliveredKind::NotCompacted,
            )
            | None,
            Some(_) | None,
            Some(_) | None,
        ) => return Err(unpaired_reason()),
    })
}

/// The read of a stored state, reason and members that do not pair.
pub(super) fn unpaired_reason() -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        3,
        rusqlite::types::Type::Text,
        Box::new(UnpairedNotDeliveredReason),
    )
}
