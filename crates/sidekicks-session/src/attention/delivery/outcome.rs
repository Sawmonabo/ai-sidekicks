//! The outcome row each delivery channel keeps: its last attempt, overwritten by every attempt and
//! removed with the channel's secret, and the count of messages given up on since its last
//! delivery, which a give-up before any attempt keeps on a row with no attempt yet. A test send
//! writes no row. The writes are statements, so a sender puts each in the write that settles its
//! message.

use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, Row};
use sidekicks_contracts::attention::{
    AttentionDeliveryChannel, AttentionDeliveryOutcome, AttentionDeliveryRefusalStage,
    AttentionDeliveryResult, AttentionDeliveryStoreUnavailableCause,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::{BoundedInt, SafeInt};
use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::sql_list::sql_list_of_every;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};

use crate::attention::projection::{binding, statement};

// An attempt overwrites the last one; a delivery also clears the count of messages given up on.
static RECORD_ATTEMPT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO attention_delivery_outcomes
    (channel, attempted_at, result, cause, http_status, undelivered, stage, smtp_code)
  VALUES (@channel, @attempted_at, @result, @cause, @http_status, 0, @stage, @smtp_code)
  ON CONFLICT (channel) DO UPDATE SET
    attempted_at = excluded.attempted_at,
    result = excluded.result,
    cause = excluded.cause,
    stage = excluded.stage,
    http_status = excluded.http_status,
    smtp_code = excluded.smtp_code,
    undelivered = CASE WHEN excluded.result = '{delivered}' THEN 0 ELSE undelivered END",
        delivered = <&'static str>::from(AttentionDeliveryResult::Delivered),
    )
});

// A give-up before any attempt keeps its count on a row with no attempt yet.
const COUNT_UNDELIVERED_SQL: &str =
    "INSERT INTO attention_delivery_outcomes (channel, undelivered) VALUES (@channel, 1)
  ON CONFLICT (channel) DO UPDATE SET undelivered = undelivered + 1";

const REMOVE_OUTCOME_SQL: &str = "DELETE FROM attention_delivery_outcomes WHERE channel = @channel";

const READ_OUTCOMES_SQL: &str =
    "SELECT channel, attempted_at, result, cause, http_status, undelivered, stage, smtp_code
  FROM attention_delivery_outcomes";

/// The outcome table's schema part, one row per channel.
pub(crate) fn delivery_outcome_schema_part() -> SchemaPart {
    let channels = sql_list_of_every::<AttentionDeliveryChannel>();
    let results = sql_list_of_every::<AttentionDeliveryResult>();
    let causes = sql_list_of_every::<AttentionDeliveryStoreUnavailableCause>();
    let stages = sql_list_of_every::<AttentionDeliveryRefusalStage>();
    let email = <&'static str>::from(AttentionDeliveryChannel::EmailDigest);
    let refused = <&'static str>::from(AttentionDeliveryResult::Refused);
    let sign_in_refused = <&'static str>::from(AttentionDeliveryResult::SignInRefused);
    let not_encrypted = <&'static str>::from(AttentionDeliveryResult::NotEncrypted);
    let store_unavailable = <&'static str>::from(AttentionDeliveryResult::StoreUnavailable);
    SchemaPart::new(
        "attention_delivery_outcomes",
        format!(
            "
-- Each delivery channel's last attempt, why its secret could not be used on a storeUnavailable
-- one, and the messages given up on since its last delivery.
CREATE TABLE attention_delivery_outcomes (
  channel       TEXT PRIMARY KEY CHECK(channel IN ({channels})),
  attempted_at  TEXT,
  result        TEXT CHECK(result IN ({results})),
  cause         TEXT CHECK(cause IN ({causes})),
  stage         TEXT CHECK(stage IN ({stages})),
  http_status   INTEGER CHECK(http_status BETWEEN 100 AND 599),
  smtp_code     INTEGER CHECK(smtp_code BETWEEN 200 AND 599),
  undelivered   INTEGER NOT NULL DEFAULT 0 CHECK(undelivered >= 0),
  CHECK((attempted_at IS NULL) = (result IS NULL)),
  CHECK((channel = '{email}' AND result IS '{refused}') = (stage IS NOT NULL)),
  CHECK(http_status IS NULL OR channel <> '{email}'),
  CHECK(smtp_code IS NULL OR (channel = '{email}' AND result IS NOT NULL AND
    result IN ('{refused}', '{sign_in_refused}', '{not_encrypted}'))),
  CHECK((result IS '{store_unavailable}') = (cause IS NOT NULL))
) STRICT;
"
        ),
    )
}

/// Records the attempt. The database owns the undelivered count and resets it on delivery.
pub(crate) fn attempt_outcome_statement(
    channel: AttentionDeliveryChannel,
    outcome: &AttentionDeliveryOutcome,
) -> WriteStatement {
    statement(
        &RECORD_ATTEMPT_SQL,
        vec![
            channel_binding(channel),
            binding("@attempted_at", Value::Text(outcome.at.as_str().to_owned())),
            binding(
                "@result",
                Value::Text(<&'static str>::from(outcome.result).to_owned()),
            ),
            binding(
                "@cause",
                Value::from(
                    outcome
                        .cause
                        .map(|cause| <&'static str>::from(cause).to_owned()),
                ),
            ),
            binding(
                "@stage",
                Value::from(
                    outcome
                        .stage
                        .map(|stage| <&'static str>::from(stage).to_owned()),
                ),
            ),
            binding(
                "@http_status",
                Value::from(outcome.http_status.map(BoundedInt::get)),
            ),
            binding(
                "@smtp_code",
                Value::from(outcome.smtp_code.map(BoundedInt::get)),
            ),
        ],
    )
}

/// The write that counts one more message of `channel` given up on.
pub(crate) fn undelivered_count_statement(channel: AttentionDeliveryChannel) -> WriteStatement {
    statement(COUNT_UNDELIVERED_SQL, vec![channel_binding(channel)])
}

/// The write that removes `channel`'s outcome row, with the channel's secret.
pub(crate) fn outcome_removal_statement(channel: AttentionDeliveryChannel) -> WriteStatement {
    statement(REMOVE_OUTCOME_SQL, vec![channel_binding(channel)])
}

/// What one channel's row holds: its last attempt, `None` before any, and the messages given up on
/// since its last delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChannelOutcome {
    /// The last attempt, or `None`.
    pub(crate) last_outcome: Option<AttentionDeliveryOutcome>,
    /// The messages given up on since the last delivery.
    pub(crate) undelivered: SafeInt<0>,
}

/// Both channels' rows, a channel with no row reading as no attempt and nothing given up on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeliveryOutcomes {
    /// The web address's.
    pub(crate) web_address: ChannelOutcome,
    /// The email digest's.
    pub(crate) email_digest: ChannelOutcome,
}

/// Reads both channels' rows on `reader`. Fails when the read fails or a stored value does not read
/// as its column's.
pub(crate) fn read_delivery_outcomes(reader: &Connection) -> rusqlite::Result<DeliveryOutcomes> {
    let none = || ChannelOutcome {
        last_outcome: None,
        undelivered: SafeInt::ZERO,
    };
    let mut outcomes = DeliveryOutcomes {
        web_address: none(),
        email_digest: none(),
    };
    let mut statement = reader.prepare_cached(READ_OUTCOMES_SQL)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let (channel, outcome) = channel_outcome_of_row(row)?;
        match channel {
            AttentionDeliveryChannel::WebAddress => outcomes.web_address = outcome,
            AttentionDeliveryChannel::EmailDigest => outcomes.email_digest = outcome,
        }
    }
    Ok(outcomes)
}

fn channel_outcome_of_row(
    row: &Row<'_>,
) -> rusqlite::Result<(AttentionDeliveryChannel, ChannelOutcome)> {
    let channel = text_column(row, 0, closed_word)?;
    let undelivered = safe_int_column(row, 5)?;
    let attempted_at: Option<WireInstant> = optional_text_column(row, 1, WireInstant::try_from)?;
    let last_outcome = match attempted_at {
        None => None,
        Some(at) => Some(AttentionDeliveryOutcome {
            at,
            result: text_column(row, 2, closed_word)?,
            cause: optional_text_column(row, 3, closed_word)?,
            stage: optional_text_column(row, 6, closed_word)?,
            http_status: reply_code(row, 4)?,
            smtp_code: reply_code(row, 7)?,
            undelivered,
        }),
    };
    Ok((
        channel,
        ChannelOutcome {
            last_outcome,
            undelivered,
        },
    ))
}

fn reply_code<const MIN: i64, const MAX: i64>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<BoundedInt<MIN, MAX>>> {
    row.get::<_, Option<i64>>(index)?
        .map(|code| {
            BoundedInt::new(code).ok_or(rusqlite::Error::IntegralValueOutOfRange(index, code))
        })
        .transpose()
}

fn channel_binding(channel: AttentionDeliveryChannel) -> (std::borrow::Cow<'static, str>, Value) {
    binding(
        "@channel",
        Value::Text(<&'static str>::from(channel).to_owned()),
    )
}
