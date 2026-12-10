//! How a handed-back item's reason is kept in its row: its kind in `handed_back_reason` and the
//! provider's limit and the message's length in `handed_back_length` as their JSON; the read that
//! pairs them back with the item's state, refusing a row whose columns do not pair, as the table's
//! checks refuse to write one; and the move of a taken message to handed back.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::Row;
use rusqlite::types::Value as SqlValue;
use sidekicks_contracts::run::queue::hand_back::{QueueItemHandBackKind, QueueItemHandBackReason};
use sidekicks_contracts::run::queue::refusals::SessionMessageTooLargeDetails;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column};

use super::{QueueItemExit, QueueItemOutcome};

// A message the run took, which its provider refused and which goes back to the person.
static HAND_BACK_ADMITTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE queue_items
    SET state = '{}', handed_back_reason = @handed_back_reason,
      handed_back_length = @handed_back_length, updated_at = @now
  WHERE id = @id AND state = '{}'",
        <&'static str>::from(QueueItemState::HandedBack),
        <&'static str>::from(QueueItemState::Admitted)
    )
});

/// A stored state paired with a hand-back reason only a handed-back item carries, a handed-back
/// item with none, or a reason paired with a length only another kind carries or lacking its own,
/// which the table's checks refuse to write.
#[derive(Debug, thiserror::Error)]
#[error("the stored queue item state and its hand-back reason do not pair")]
struct UnpairedHandBackReason;

/// The statement that hands back `id`, a message its run took, for `reason`; refused unless it
/// reads taken.
pub fn hand_back_admitted_statement(
    id: &QueueItemId,
    reason: &QueueItemHandBackReason,
    now: &WireInstant,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(HAND_BACK_ADMITTED_SQL.as_str()),
        bindings: StatementBindings::Named(
            [
                text_binding("@id", id.text().as_str()),
                text_binding("@now", now.as_str()),
            ]
            .into_iter()
            .chain(hand_back_bindings(Some(reason)))
            .collect(),
        ),
        expected_row_count: Some(1),
    }
}

impl QueueItemExit {
    /// Why the provider refused the message this exit hands back; `None` for any other exit.
    pub(super) fn hand_back_reason(&self) -> Option<&QueueItemHandBackReason> {
        match self {
            Self::Outcome(QueueItemOutcome::HandedBack { reason }) => Some(reason),
            Self::Outcome(
                QueueItemOutcome::Admitted { .. }
                | QueueItemOutcome::Canceled
                | QueueItemOutcome::NotDelivered { .. },
            )
            | Self::Superseded => None,
        }
    }
}

/// The bindings `@handed_back_reason` and `@handed_back_length` of `reason`, both null for none.
pub(super) fn hand_back_bindings(
    reason: Option<&QueueItemHandBackReason>,
) -> [(Cow<'static, str>, SqlValue); 2] {
    let kind = reason.map(|reason| <&'static str>::from(QueueItemHandBackKind::from(reason)));
    let length = match reason {
        Some(QueueItemHandBackReason::MessageTooLarge { length }) => Some(
            serde_json::to_string(length)
                .expect("a provider's limit and a message's length serialize to JSON"),
        ),
        Some(
            QueueItemHandBackReason::ContextWindowExceeded {}
            | QueueItemHandBackReason::CutWithEarlierTooLongTurn {},
        )
        | None => None,
    };
    [
        nullable_text_binding("@handed_back_reason", kind),
        nullable_text_binding("@handed_back_length", length.as_deref()),
    ]
}

/// The hand-back reason a row of `COLUMNS` read as `state` keeps, `None` on an item not handed
/// back; fails with `rusqlite::Error::FromSqlConversionFailure` when its columns do not pair with
/// each other or with `state`.
pub(super) fn read_hand_back_reason(
    row: &Row<'_>,
    state: QueueItemState,
) -> rusqlite::Result<Option<QueueItemHandBackReason>> {
    let kind: Option<QueueItemHandBackKind> = optional_text_column(row, 14, closed_word)?;
    let length = optional_text_column(row, 15, |text| {
        serde_json::from_str::<SessionMessageTooLargeDetails>(&text)
    })?;
    let reason = match (kind, length) {
        (None, None) => None,
        (Some(QueueItemHandBackKind::ContextWindowExceeded), None) => {
            Some(QueueItemHandBackReason::ContextWindowExceeded {})
        }
        (Some(QueueItemHandBackKind::CutWithEarlierTooLongTurn), None) => {
            Some(QueueItemHandBackReason::CutWithEarlierTooLongTurn {})
        }
        (Some(QueueItemHandBackKind::MessageTooLarge), Some(length)) => {
            Some(QueueItemHandBackReason::MessageTooLarge { length })
        }
        (
            Some(
                QueueItemHandBackKind::ContextWindowExceeded
                | QueueItemHandBackKind::CutWithEarlierTooLongTurn,
            )
            | None,
            Some(_),
        )
        | (Some(QueueItemHandBackKind::MessageTooLarge), None) => {
            return Err(unpaired_hand_back());
        }
    };
    if reason.is_some() == (state == QueueItemState::HandedBack) {
        Ok(reason)
    } else {
        Err(unpaired_hand_back())
    }
}

fn unpaired_hand_back() -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        14,
        rusqlite::types::Type::Text,
        Box::new(UnpairedHandBackReason),
    )
}
