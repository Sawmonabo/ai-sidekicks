//! Session and workflow receipts attach the first committed price to each
//! original token event. Account removal never removes the event or its price.

use sidekicks_contracts::event::registry::SessionEventType;

use super::skipped_ranges::outside_skipped_ranges_sql;

/// The reported input and output. Cached and reasoning tokens are not added again.
const TOKEN_COUNT_SQL: &str = "COALESCE(json_extract(payload, '$.inputTokens'), 0)
      + COALESCE(json_extract(payload, '$.outputTokens'), 0)";

/// Input and output across event payloads, including zero over an empty set.
pub fn token_count_sum_sql() -> String {
    format!("COALESCE(SUM({TOKEN_COUNT_SQL}), 0)")
}

/// One row per usage event for the named sessions, including unpriced requests
/// and requests without a run. The caller supplies a bound parameter or a query
/// selecting session ids. Rows skipped during recovery contribute nothing.
pub fn request_charges_sql(sessions: &'static str) -> String {
    format!(
        "WITH priced AS (
            SELECT cost.session_id, json_extract(pair.value, '$.eventId') AS event_id,
                   json_extract(pair.value, '$.costUsdMicros') AS figure,
                   ROW_NUMBER() OVER (PARTITION BY cost.session_id, json_extract(pair.value, '$.eventId')
                                      ORDER BY cost.sequence, pair.key) AS place
              FROM session_events AS cost
              JOIN json_each(cost.payload, '$.pricedEvents') AS pair
             WHERE cost.session_id IN ({sessions}) AND cost.type = '{cost_updated}'
               AND {outside_cost})
         SELECT token.session_id, token.run_id, token.sequence, priced.figure,
                json_extract(token.payload, '$.providerName') AS provider_name,
                json_extract(token.payload, '$.providerAccountId') AS charged_account,
                account.billing_mode, {TOKEN_COUNT_SQL} AS tokens
           FROM session_events AS token
           LEFT JOIN priced ON token.session_id = priced.session_id
                AND token.id = priced.event_id AND priced.place = 1
           LEFT JOIN provider_accounts AS account
             ON account.account_id = json_extract(token.payload, '$.providerAccountId')
          WHERE token.session_id IN ({sessions}) AND token.type = '{recorded}' AND {outside_token}",
        cost_updated = SessionEventType::UsageCostUpdated.as_str(),
        recorded = SessionEventType::UsageTokenCountRecorded.as_str(),
        outside_cost = outside_skipped_ranges_sql("cost"),
        outside_token = outside_skipped_ranges_sql("token"),
    )
}
