//! Session and workflow receipts attach the first committed price to each
//! original token event. Account removal never removes the event or its price.

use sidekicks_contracts::event::registry::SessionEventType;

use super::read::readable_event_sql;
use super::skipped_ranges::outside_skipped_ranges_sql;

/// Requests first priced without a run and attributed to one by a later sighting.
/// One mark per record names the run. Only its opener links to a usage row, which
/// is a session event when it has a session. Callers narrow by run or usage row.
pub const COUNTED_SIGHTINGS_SQL: &str = "
    SELECT counted.run_id, counted.session_id, counted.account_id,
           counted.billing_thread_id, counted.billing_turn_id,
           opener.usage_row_id,
           opener.token_count
      FROM usage_sightings AS counted
      JOIN usage_sightings AS opener ON opener.record_id = counted.record_id
       AND opener.account_id = counted.account_id AND opener.match_key = counted.match_key
       AND (opener.session_id IS NULL OR opener.session_id = counted.session_id)
     WHERE counted.run_id IS NOT NULL
       AND (opener.usage_row_id IS NOT NULL OR opener.token_count IS NOT NULL)";

/// The reported input and output. Cached and reasoning tokens are not added again.
const TOKEN_COUNT_SQL: &str = "COALESCE(json_extract(payload, '$.inputTokens'), 0)
      + COALESCE(json_extract(payload, '$.outputTokens'), 0)";

/// Input and output across event payloads, including zero over an empty set.
pub fn token_count_sum_sql() -> String {
    format!("COALESCE(SUM({TOKEN_COUNT_SQL}), 0)")
}

/// A session's durable assignments, one per original request even when the same assignment
/// is replayed. A conflict cannot identify the owner. Callers reading a partial history bind
/// `@read_bound`; receipt reads use all readable events for the selected sessions.
pub fn attributed_usage_sql(sessions: &'static str, bounded: bool) -> String {
    let readable = if bounded {
        readable_event_sql("assigned")
    } else {
        outside_skipped_ranges_sql("assigned")
    };
    format!(
        "SELECT assigned.session_id, json_extract(assigned.payload, '$.eventId') AS event_id,
                MIN(assigned.run_id) AS run_id
           FROM session_events AS assigned
           JOIN runs AS owner ON owner.run_id = assigned.run_id
                AND owner.session_id = assigned.session_id
          WHERE assigned.session_id IN ({sessions}) AND assigned.type = '{}'
            AND {readable}
          GROUP BY assigned.session_id, event_id
         HAVING MIN(assigned.run_id) = MAX(assigned.run_id)",
        SessionEventType::UsageRunAttributed.as_str()
    )
}

/// The run charged for a single usage event aliased as `token`. A direct owner always wins.
pub fn charged_run_sql() -> String {
    format!(
        "COALESCE(token.run_id, (
            SELECT run_id FROM ({}) WHERE event_id = token.id))",
        attributed_usage_sql("token.session_id", false)
    )
}

/// One row per usage event for the named sessions, including unpriced requests
/// and requests without a run. The caller supplies a bound parameter or a query
/// selecting session ids. Rows skipped during recovery contribute nothing.
pub fn request_charges_sql(sessions: &'static str) -> String {
    format!(
        "WITH assigned AS ({assigned}), priced AS (
            SELECT cost.session_id, json_extract(pair.value, '$.eventId') AS event_id,
                   json_extract(pair.value, '$.costUsdMicros') AS figure,
                   ROW_NUMBER() OVER (
                       PARTITION BY cost.session_id, json_extract(pair.value, '$.eventId')
                       ORDER BY cost.sequence, pair.key) AS place
              FROM session_events AS cost
              JOIN json_each(cost.payload, '$.pricedEvents') AS pair
             WHERE cost.session_id IN ({sessions}) AND cost.type = '{cost_updated}'
               AND {outside_cost})
         SELECT token.session_id, COALESCE(token.run_id, assigned.run_id) AS run_id,
                token.sequence, priced.figure,
                json_extract(token.payload, '$.providerName') AS provider_name,
                json_extract(token.payload, '$.providerAccountId') AS charged_account,
                account.billing_mode, {TOKEN_COUNT_SQL} AS tokens
           FROM session_events AS token
           LEFT JOIN assigned ON token.session_id = assigned.session_id
                AND token.id = assigned.event_id
           LEFT JOIN priced ON token.session_id = priced.session_id
                AND token.id = priced.event_id AND priced.place = 1
           LEFT JOIN provider_accounts AS account
             ON account.account_id = json_extract(token.payload, '$.providerAccountId')
          WHERE token.session_id IN ({sessions}) AND token.type = '{recorded}' AND {outside_token}",
        assigned = attributed_usage_sql(sessions, false),
        cost_updated = SessionEventType::UsageCostUpdated.as_str(),
        recorded = SessionEventType::UsageTokenCountRecorded.as_str(),
        outside_cost = outside_skipped_ranges_sql("cost"),
        outside_token = outside_skipped_ranges_sql("token"),
    )
}
