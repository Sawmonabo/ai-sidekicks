//! The per-turn usage rows each `usage.tokenCount.recorded` event projects: one row per event,
//! keyed by its id, charged to the account and credential generation the event itself names, which
//! is the account the run's binding held when the turn was metered. A turn that spans a switch
//! therefore lands as one row per account. A live append's row carries the daemon start that wrote
//! it, and a rebuilt row none, so the repricing reads only rows no live request still meters. Rows
//! written for a request no session owns, the observer's window-start turns and the requests a
//! driver hands the repricing as an account's spend outside any session, carry no session, so a
//! session's rebuild never clears them, are charged to the generation the account holds at the
//! write. A plan's readings await a whole-turn charge. Individually priced readings keep their
//! turn identity too, so a handover cannot hide a second payer. A second sighting can identify
//! the original row's turn without writing the request twice.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value;
use serde::Deserialize as _;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::usage::{
    UsageBillingTurn, UsageCostSource, UsageCostUpdatedPayload, UsageSighting,
    UsageTokenCountRecordedPayload,
};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::projection::{
    ProjectionContradiction, SessionProjection, SessionProjectionFold,
};
use sidekicks_store::events::session::appender::UnsequencedEventEnvelope;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

use crate::driver::contract::account::WindowTurnSpend;

pub mod sightings;
pub mod unpriced;

// The provider column is the account's own, so a row is written only while its account is held:
// a rebuild after the account's removal writes nothing for it, as the removal's cascade left it.
const INSERT_USAGE_TURN_SQL: &str = "INSERT INTO provider_account_usage_turns
  (turn_id, account_id, provider, occurred_at, session_id, run_id, model_id, input_tokens,
   output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, request_key, speed,
   processing_region, cache_write_extended_tokens, web_search_requests, thread_speed, subagent_id,
   observed_credential_generation, daemon_started_at, billing_thread_id, billing_turn_id,
   billing_account_plan, billing_uses_plan, total_tokens, pricing_model_id, is_held)
SELECT @turn_id, account.account_id, account.provider, @occurred_at, @session_id, @run_id, @model_id,
  @input_tokens, @output_tokens, @cache_read_tokens, @cache_write_tokens, @reasoning_tokens,
  @request_key, @speed, @processing_region, @cache_write_extended_tokens, @web_search_requests,
  @thread_speed, @subagent_id, @observed_credential_generation, @daemon_started_at,
  @billing_thread,
  COALESCE(@billing_turn, (SELECT mark.billing_turn_id FROM usage_sightings AS mark
                           WHERE mark.record_id = opener.record_id
                             AND mark.billing_thread_id = @billing_thread
                             AND mark.billing_turn_id IS NOT NULL
                           ORDER BY mark.sighting_id LIMIT 1)),
  CASE WHEN @billing_thread IS NOT NULL THEN
    CASE WHEN opener.usage_row_id IS NULL THEN account.observed_account_plan
         ELSE opener.billing_account_plan END
  END, @billing_uses_plan, @total_tokens, pending.pricing_model_id, COALESCE(pending.is_held, 0)
FROM provider_accounts AS account
LEFT JOIN usage_sightings AS opener ON opener.usage_row_id = @turn_id
LEFT JOIN usage_rebuild_pricing AS pending ON @daemon_started_at IS NULL
  AND pending.turn_id = @turn_id AND pending.account_id = account.account_id
  AND pending.session_id = @session_id AND pending.model_id = @model_id
WHERE account.account_id = @account_id";

// A sessionless request enters repricing unless already priced or awaiting a plan charge.
const INSERT_SESSIONLESS_USAGE_TURN_SQL: &str = "INSERT INTO provider_account_usage_turns
  (turn_id, account_id, provider, occurred_at, model_id, input_tokens, output_tokens,
   cache_read_tokens, cache_write_tokens, reasoning_tokens, speed, processing_region,
   cache_write_extended_tokens, web_search_requests, observed_credential_generation,
   daemon_started_at, is_held,
   billing_thread_id, billing_turn_id, billing_account_plan, billing_uses_plan, total_tokens,
   pricing_model_id, cost_usd_micros, cost_source)
SELECT @turn_id, account_id, provider, @occurred_at, @model_id, @input_tokens, @output_tokens,
  @cache_read_tokens, @cache_write_tokens, @reasoning_tokens, @speed, @processing_region,
  @cache_write_extended_tokens, @web_search_requests,
  COALESCE(@generation, credential_generation), @daemon_started_at,
  @cost_usd_micros IS NULL AND (@billing_thread IS NULL OR @billing_uses_plan IS 0),
  @billing_thread, @billing_turn,
  CASE WHEN @billing_thread IS NOT NULL THEN observed_account_plan END,
  @billing_uses_plan, @total_tokens, @pricing_model_id, @cost_usd_micros, @cost_source
FROM provider_accounts WHERE account_id = @account_id AND removal_intent = 0";

// As a turn no session owns above, written only where its sighting is not passed over.
static INSERT_SIGHTED_SESSIONLESS_USAGE_TURN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{INSERT_SESSIONLESS_USAGE_TURN_SQL}
  AND NOT {}",
        sightings::SIGHTING_PASSED_OVER_CONDITION
    )
});

// A turn's figure is set once: a priced row keeps its figure, and a row its account's removal
// took is gone, so the row count is not checked.
const SET_USAGE_TURN_COST_SQL: &str = "UPDATE provider_account_usage_turns
   SET cost_usd_micros = @cost_usd_micros, cost_source = @cost_source
 WHERE turn_id = @turn_id AND cost_usd_micros IS NULL";

// As the figure above, on a turn no session owns, which no cost event names.
const SET_SESSIONLESS_USAGE_TURN_COST_SQL: &str = "UPDATE provider_account_usage_turns
   SET cost_usd_micros = @cost_usd_micros, cost_source = @cost_source
 WHERE turn_id = @turn_id AND session_id IS NULL AND cost_usd_micros IS NULL";

// A result's pricing name arrives after its token event. Move pending names in
// the clear transaction and consume each in its replay page. After interruption
// a second clear keeps both unread names and those already restored.
const KEEP_PENDING_PRICING_SQL: &str = "
  INSERT INTO usage_rebuild_pricing
    (turn_id, account_id, session_id, model_id, pricing_model_id, is_held)
  SELECT usage.turn_id, usage.account_id, usage.session_id, usage.model_id,
         usage.pricing_model_id, usage.is_held
    FROM provider_account_usage_turns AS usage
    JOIN session_events AS event ON event.id = usage.turn_id AND event.session_id = usage.session_id
   WHERE usage.session_id = ? AND usage.cost_usd_micros IS NULL
     AND usage.model_id IS NOT NULL AND usage.pricing_model_id IS NOT NULL
  ON CONFLICT(turn_id) DO NOTHING";

// A repair can permanently skip a damaged range after an interrupted replay.
// Retire those names after saving pending rows so this clear covers both sets.
static DROP_SKIPPED_PRICING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "DELETE FROM usage_rebuild_pricing AS pending
          WHERE pending.session_id = ? AND EXISTS (
            SELECT 1 FROM session_events AS event
             WHERE event.id = pending.turn_id AND event.session_id = pending.session_id
               AND NOT {})",
        outside_skipped_ranges_sql("event")
    )
});

// Only the session's own rows: a turn no session owns has no session and survives.
const CLEAR_USAGE_TURNS_SQL: &str = "DELETE FROM provider_account_usage_turns WHERE session_id = ?";

const USAGE_TURN_EVENT_TYPES: [SessionEventType; 2] = [
    SessionEventType::UsageTokenCountRecorded,
    SessionEventType::UsageCostUpdated,
];

/// The `provider_account_usage_turns` rows of each session's usage events, as a rebuild replaces
/// them, each with no daemon start, so the repricing reads it. Its fold keeps no state, so the
/// projection is its own fold.
#[derive(Clone, Copy, Debug)]
pub struct UsageTurnsProjection;

/// The statements that write a usage event's rows in the append's own write: the row of a
/// `usage.tokenCount.recorded` event, marked with `daemon_started_at`, the running daemon's start
/// in the stored form, with the link of the sighting record its write opened to the event, the
/// figure a `usage.cost.updated` event sets on each row it names, and none for any other event.
/// Fails when the stored payload does not read as its variant, which the append's own checks rule
/// out.
pub fn usage_turn_projection_statements(
    envelope: &UnsequencedEventEnvelope,
    daemon_started_at: &WireInstant,
) -> Result<Vec<WriteStatement>, serde_json::Error> {
    let event_type = envelope.event_type();
    if event_type == SessionEventType::UsageTokenCountRecorded {
        let recorded = UsageTokenCountRecordedPayload::deserialize(envelope.payload())?;
        let link = recorded.sighting.as_ref().map(|sighting| {
            sightings::link_sighting_record_statement(
                sighting,
                &recorded.provider_account_id,
                envelope.id.as_str(),
            )
        });
        let row = insert_usage_turn_statement(
            envelope.id.as_str(),
            envelope.occurred_at.as_str(),
            envelope.session_id(),
            &recorded,
            Some(daemon_started_at),
        );
        return Ok(std::iter::once(row).chain(link).collect());
    }
    if event_type == SessionEventType::UsageCostUpdated {
        let cost = UsageCostUpdatedPayload::deserialize(envelope.payload())?;
        return Ok(usage_cost_statements(&cost).collect());
    }
    Ok(Vec::new())
}

/// A new id for a turn no session owns, which its row is keyed by.
pub fn mint_sessionless_turn_id() -> FreeFormText<EVENT_FIELD_MAX_LEN> {
    FreeFormText::new(mint_uuid_v7().to_string()).expect("a UUID is a usage row id")
}

/// Writes an account's sessionless request, holding it for list pricing unless priced
/// or awaiting a turn price. Use the original credential generation when the caller held it for
/// the request. A repeated sighting or removed account writes no row.
#[expect(
    clippy::too_many_arguments,
    reason = "each is one column of the row, and a struct for them would be built at its one call"
)]
pub fn sessionless_usage_turn_statement(
    turn_id: &FreeFormText<EVENT_FIELD_MAX_LEN>,
    provider_account_id: &ProviderAccountId,
    generation: Option<CredentialGeneration>,
    occurred_at: &WireInstant,
    daemon_started_at: &WireInstant,
    spend: &WindowTurnSpend,
    sighting: Option<&UsageSighting>,
    billing_turn: Option<&UsageBillingTurn>,
    billing_uses_plan: Option<bool>,
    total_tokens: Option<SafeInt<0>>,
) -> WriteStatement {
    let mut bindings = vec![
        text_binding("@turn_id", turn_id.as_str()),
        generation.map_or((Cow::Borrowed("@generation"), Value::Null), |generation| {
            credential_generation_binding("@generation", generation)
        }),
        text_binding("@occurred_at", occurred_at.as_str()),
        model_binding(spend.model_id.as_ref()),
        nullable_text_binding(
            "@pricing_model_id",
            spend.pricing_model_id.as_ref().map(FreeFormText::as_str),
        ),
        count_binding("@cost_usd_micros", spend.reported_cost.map(|cost| cost.0)),
        nullable_text_binding(
            "@cost_source",
            spend
                .reported_cost
                .map(|_| UsageCostSource::ProviderReported.into()),
        ),
        count_binding("@input_tokens", spend.input_tokens),
        count_binding("@output_tokens", spend.output_tokens),
        count_binding("@cache_read_tokens", spend.cache_read_tokens),
        count_binding("@cache_write_tokens", spend.cache_write_tokens),
        count_binding("@reasoning_tokens", spend.reasoning_tokens),
        nullable_text_binding("@speed", spend.speed.as_ref().map(BoundedText::as_str)),
        nullable_text_binding(
            "@processing_region",
            spend.processing_region.as_ref().map(BoundedText::as_str),
        ),
        count_binding(
            "@cache_write_extended_tokens",
            spend.cache_write_extended_tokens,
        ),
        count_binding("@web_search_requests", spend.web_search_requests),
        count_binding("@total_tokens", total_tokens),
        text_binding("@daemon_started_at", daemon_started_at.as_str()),
    ];
    bindings.extend(billing_bindings(billing_turn));
    bindings.push(billing_plan_binding(billing_uses_plan));
    let Some(sighting) = sighting else {
        bindings.push(text_binding("@account_id", provider_account_id.as_str()));
        return WriteStatement {
            sql: Cow::Borrowed(INSERT_SESSIONLESS_USAGE_TURN_SQL),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: None,
        };
    };
    bindings.extend(sightings::sighting_bindings(sighting, provider_account_id));
    WriteStatement {
        sql: Cow::Borrowed(INSERT_SIGHTED_SESSIONLESS_USAGE_TURN_SQL.as_str()),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: None,
    }
}

/// The statement that sets the figure of the turn `turn_id` no session owns, as the repricing
/// prices it directly: in whole micro-dollars, from `cost_source`. A turn already priced keeps its
/// figure, and one its account's removal took is gone, so neither is refused.
pub fn sessionless_usage_cost_statement(
    turn_id: &str,
    cost_usd_micros: UsdMicros,
    cost_source: UsageCostSource,
) -> WriteStatement {
    usage_cost_statement(
        SET_SESSIONLESS_USAGE_TURN_COST_SQL,
        turn_id,
        cost_usd_micros,
        cost_source,
    )
}

impl SessionProjection for UsageTurnsProjection {
    fn name(&self) -> &'static str {
        "providerAccountUsageTurns"
    }

    fn event_types(&self) -> &[SessionEventType] {
        &USAGE_TURN_EVENT_TYPES
    }

    fn clear_statements(&self, session_id: &SessionId) -> Vec<WriteStatement> {
        [
            KEEP_PENDING_PRICING_SQL,
            DROP_SKIPPED_PRICING_SQL.as_str(),
            CLEAR_USAGE_TURNS_SQL,
        ]
        .into_iter()
        .map(|sql| WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Positional(vec![Value::Text(
                session_id.text().as_str().to_owned(),
            )]),
            expected_row_count: None,
        })
        .collect()
    }

    fn fold(&self, _session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        Box::new(*self)
    }
}

impl SessionProjectionFold for UsageTurnsProjection {
    fn apply(
        &mut self,
        envelope: &EventEnvelope,
        event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        if let SessionEvent::UsageTokenCountRecorded(recorded) = event {
            statements.push(insert_usage_turn_statement(
                envelope.id.as_str(),
                envelope.occurred_at.as_str(),
                envelope.session_id,
                recorded,
                None,
            ));
            statements.push(WriteStatement {
                sql: Cow::Borrowed("DELETE FROM usage_rebuild_pricing WHERE turn_id = ?"),
                bindings: StatementBindings::Positional(vec![Value::Text(
                    envelope.id.as_str().to_owned(),
                )]),
                expected_row_count: None,
            });
        } else if let SessionEvent::UsageCostUpdated(cost) = event {
            statements.extend(usage_cost_statements(cost));
        }
        Ok(())
    }
}

// The row of the event `event_id`, on `session_id`'s log at `occurred_at`, with its cost unpriced,
// written by the daemon started at `daemon_started_at`, `None` for a rebuild.
fn insert_usage_turn_statement(
    event_id: &str,
    occurred_at: &str,
    session_id: SessionId,
    recorded: &UsageTokenCountRecordedPayload,
    daemon_started_at: Option<&WireInstant>,
) -> WriteStatement {
    let [billing_thread, billing_turn] = billing_bindings(recorded.billing_turn.as_ref());
    WriteStatement {
        sql: Cow::Borrowed(INSERT_USAGE_TURN_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@turn_id", event_id),
            count_binding("@total_tokens", recorded.token_count),
            billing_thread,
            billing_turn,
            billing_plan_binding(recorded.billing_uses_plan),
            text_binding("@account_id", recorded.provider_account_id.as_str()),
            text_binding("@occurred_at", occurred_at),
            text_binding("@session_id", session_id.text().as_str()),
            (
                Cow::Borrowed("@run_id"),
                Value::from(
                    recorded
                        .run_id
                        .map(|run_id| run_id.text().as_str().to_owned()),
                ),
            ),
            model_binding(recorded.model_id.as_ref()),
            count_binding("@input_tokens", recorded.input_tokens),
            count_binding("@output_tokens", recorded.output_tokens),
            count_binding("@cache_read_tokens", recorded.cache_read_tokens),
            count_binding("@cache_write_tokens", recorded.cache_write_tokens),
            count_binding("@reasoning_tokens", recorded.reasoning_tokens),
            nullable_text_binding(
                "@request_key",
                recorded.request_key.as_ref().map(BoundedText::as_str),
            ),
            nullable_text_binding("@speed", recorded.speed.as_ref().map(BoundedText::as_str)),
            nullable_text_binding(
                "@processing_region",
                recorded.processing_region.as_ref().map(BoundedText::as_str),
            ),
            count_binding(
                "@cache_write_extended_tokens",
                recorded.cache_write_extended_tokens,
            ),
            count_binding("@web_search_requests", recorded.web_search_requests),
            nullable_text_binding(
                "@thread_speed",
                recorded.thread_speed.as_ref().map(BoundedText::as_str),
            ),
            nullable_text_binding(
                "@subagent_id",
                recorded.subagent_id.as_ref().map(SubagentId::as_str),
            ),
            credential_generation_binding(
                "@observed_credential_generation",
                recorded.credential_generation,
            ),
            nullable_text_binding(
                "@daemon_started_at",
                daemon_started_at.map(WireInstant::as_str),
            ),
        ]),
        expected_row_count: None,
    }
}

// One statement per token event the cost names, setting that row's own share once.
fn usage_cost_statements(
    cost: &UsageCostUpdatedPayload,
) -> impl Iterator<Item = WriteStatement> + '_ {
    cost.priced_events.as_slice().iter().map(|priced| {
        usage_cost_statement(
            SET_USAGE_TURN_COST_SQL,
            priced.event_id.as_str(),
            priced.cost_usd_micros,
            cost.cost_source,
        )
    })
}

fn usage_cost_statement(
    sql: &'static str,
    turn_id: &str,
    cost_usd_micros: UsdMicros,
    cost_source: UsageCostSource,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![
            text_binding("@turn_id", turn_id),
            (
                Cow::Borrowed("@cost_usd_micros"),
                Value::Integer(i64::from(cost_usd_micros.0)),
            ),
            // The source's wire word, which the table's check lists.
            text_binding("@cost_source", cost_source.into()),
        ]),
        expected_row_count: None,
    }
}

/// The binding of `generation`, a credential generation, as the integer its column stores.
pub(crate) fn credential_generation_binding(
    name: &'static str,
    generation: CredentialGeneration,
) -> (Cow<'static, str>, Value) {
    (Cow::Borrowed(name), Value::Integer(i64::from(generation)))
}

fn billing_bindings(turn: Option<&UsageBillingTurn>) -> [(Cow<'static, str>, Value); 2] {
    [
        nullable_text_binding("@billing_thread", turn.map(|turn| turn.thread_id.as_str())),
        nullable_text_binding(
            "@billing_turn",
            turn.and_then(|turn| turn.turn_id.as_ref())
                .map(BoundedText::as_str),
        ),
    ]
}

fn billing_plan_binding(uses_plan: Option<bool>) -> (Cow<'static, str>, Value) {
    (
        Cow::Borrowed("@billing_uses_plan"),
        Value::from(uses_plan.map(i64::from)),
    )
}

fn model_binding(
    model_id: Option<&FreeFormText<EVENT_FIELD_MAX_LEN>>,
) -> (Cow<'static, str>, Value) {
    (
        Cow::Borrowed("@model_id"),
        Value::from(model_id.map(|model_id| model_id.as_str().to_owned())),
    )
}

// A count the provider reported, or NULL where it reported none.
fn count_binding(name: &'static str, count: Option<SafeInt<0>>) -> (Cow<'static, str>, Value) {
    (
        Cow::Borrowed(name),
        count.map_or(Value::Null, |count| Value::Integer(i64::from(count))),
    )
}

#[cfg(test)]
pub(crate) mod tests;
