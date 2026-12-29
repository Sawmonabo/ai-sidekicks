//! The unpriced readings survive a close, a switch and a restart. Their original account
//! and session come from the usage projection, never the service now answering the read.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{OptionalExtension as _, params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::usage_turns::unpriced::UnpricedUsageKey;
use sidekicks_provider::driver::ports::HeldRequest;
use sidekicks_provider::port::usage_sink::RecordedUsage;
use sidekicks_provider::pricing::BoxedError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, text_column, unsigned_integer_column,
};
use sidekicks_store::events::session::usage::COUNTED_SIGHTINGS_SQL;

use super::{BillingKey, TurnEffort, Worker};
use crate::DESCRIPTOR;

pub(super) const PAGE: usize = 16;

// Recover a missing sign-in only for an original named plan when that same credential
// generation confirms OAuth. Both whole-turn settlement and list handoff need this proof.
const TURN_READINGS: &str = "
    WITH readings AS (
        SELECT usage.rowid AS position, session_id, turn_id, account_id, run_id, subagent_id,
               provider, model_id, speed, processing_region, pricing_model_id, billing_account_plan,
               cost_usd_micros, cost_source, is_held,
               lower(trim(COALESCE(billing_account_plan,'')))='ent26' AS native,
               COALESCE(billing_uses_plan, CASE
                   WHEN lower(trim(billing_account_plan)) NOT IN ('','unknown') AND EXISTS (
                       SELECT 1 FROM provider_accounts AS account
                        WHERE account.account_id = usage.account_id
                          AND account.credential_generation = usage.observed_credential_generation
                          AND account.observed_auth_mode IN (?4,?5)
                          AND account.removal_intent=0 AND account.token_replacement_pending=0
                   ) THEN 1 END) AS uses_plan
          FROM provider_account_usage_turns AS usage
         WHERE provider=?1 AND billing_thread_id=?2 AND billing_turn_id=?3)";

// Keep a committed receipt first. A turn spanning payers has no attributable aggregate.
// Only a single payer can use the first reading (the single MIN) as an anchor.
static CHARGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{TURN_READINGS}
         SELECT session_id, turn_id, account_id, run_id, subagent_id, model_id, native,
                COUNT(*) FILTER (WHERE cost_source='providerReported') > 0,
                COUNT(DISTINCT account_id)>1 OR COUNT(DISTINCT uses_plan)>1
                    OR COUNT(*) FILTER (WHERE is_held=1 OR cost_source='derivedExact')>0,
                COUNT(*) = COUNT(*) FILTER (WHERE uses_plan=1)
                    AND COUNT(DISTINCT COALESCE(session_id,''))=1
                    AND COUNT(DISTINCT COALESCE(billing_account_plan,''))=1,
                MIN(position)
           FROM readings HAVING COUNT(*)>0"
    )
});

static LIST_ROWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{TURN_READINGS}
         SELECT provider, account_id, model_id, speed, processing_region, pricing_model_id,
                position, turn_id
           FROM readings WHERE position>?6 AND uses_plan=1 AND native=0
            AND cost_usd_micros IS NULL AND is_held=0
          ORDER BY position LIMIT 64"
    )
});

// Never ask for the latest run on a thread. The turn's original token
// rows must all identify one helper invocation and its exact native launch.
static TURN_OWNER: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH native AS (
          SELECT turn_id, run_id, session_id, subagent_id, account_id
            FROM provider_account_usage_turns
           WHERE provider = ?1 AND billing_thread_id = ?2 AND billing_turn_id = ?3),
        marked AS (
          SELECT * FROM ({COUNTED_SIGHTINGS_SQL})
           WHERE usage_row_id IN (SELECT turn_id FROM native WHERE run_id IS NULL)),
        owners AS (
          SELECT COALESCE(native.run_id, marked.run_id) AS run_id,
                 COALESCE(native.session_id, marked.session_id) AS session_id,
                 native.account_id,
                 COALESCE(native.subagent_id, marked.billing_thread_id) AS subagent_id
            FROM native LEFT JOIN marked ON marked.usage_row_id = native.turn_id
             AND marked.account_id = native.account_id
             AND (native.session_id IS NULL OR native.session_id = marked.session_id)
             AND marked.billing_thread_id = ?2 AND marked.billing_turn_id = ?3),
        matched AS (
        SELECT MIN(run_id) AS run_id, MIN(session_id) AS session_id,
               COUNT(*) > 0 AND COUNT(*) = COUNT(run_id) AS assigned,
               COUNT(*) = COUNT(run_id) AND MIN(run_id) = MAX(run_id)
                AND COUNT(*) = COUNT(session_id) AND MIN(session_id) = MAX(session_id)
                AND COUNT(*) = COUNT(*) FILTER (WHERE subagent_id = ?2)
                AND COUNT(*) = COUNT(*) FILTER (WHERE ?4 IS NULL OR account_id = ?4)
                   AS exact
          FROM owners)
     SELECT matched.assigned, run.run_id, run.run_version, run.state
       FROM matched LEFT JOIN runs AS run
         ON matched.exact AND run.run_id = matched.run_id AND run.session_id = matched.session_id
        AND EXISTS (SELECT 1 FROM session_events AS opening
                     WHERE opening.session_id = run.session_id AND opening.run_id = run.run_id
                       AND opening.type = '{}'
                       AND json_extract(opening.payload, '$.providerChild.provider') = ?1
                       AND json_extract(opening.payload, '$.providerChild.subagentId') = ?2)
        AND NOT EXISTS (SELECT 1 FROM provider_account_usage_turns AS other
                         WHERE other.provider = ?1 AND other.billing_thread_id = ?2
                           AND other.run_id = run.run_id AND other.billing_turn_id IS NOT ?3)
        AND NOT EXISTS (SELECT 1 FROM ({COUNTED_SIGHTINGS_SQL}) AS other
                         WHERE other.run_id = run.run_id AND other.billing_thread_id = ?2
                           AND other.billing_turn_id IS NOT ?3)",
        SessionEventType::AgentRunQueued.as_str(),
    )
});

pub(super) enum StoredTurn {
    Charged,
    ByRequest,
    Pending(Charge),
}

#[derive(PartialEq, Eq)]
pub(super) struct Charge {
    pub(super) session: Option<SessionId>,
    pub(super) row: RecordedUsage,
    pub(super) model: FreeFormText<EVENT_FIELD_MAX_LEN>,
    pub(super) native: bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct Coverage {
    pub(super) tokens: u64,
    pub(super) turn_tokens: u64,
    pub(super) committed: Option<u64>,
}

impl Worker {
    /// A missing reading can still land. A conflicting assignment cannot identify the run.
    pub(super) async fn record_effort(
        &self,
        key: &BillingKey,
        effort: &TurnEffort,
    ) -> Result<bool, BoxedError> {
        let key = key.clone();
        let account = effort.account.clone();
        let (assigned, owner) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare(&TURN_OWNER)?;
                Ok::<_, BoxedError>(statement.query_row(
                    params![
                        DESCRIPTOR.provider_id().as_str(),
                        key.thread_id.as_str(),
                        key.turn_id.as_str(),
                        account.as_ref().map(ProviderAccountId::as_str),
                    ],
                    |row| {
                        let owner = optional_text_column(row, 1, |id| RunId::new(&id))?
                            .map(|id| {
                                Ok::<_, rusqlite::Error>((
                                    id,
                                    row.get::<_, i64>(2)?,
                                    text_column(row, 3, closed_word::<RunState>)?,
                                ))
                            })
                            .transpose()?;
                        Ok((row.get::<_, bool>(0)?, owner))
                    },
                )?)
            })
            .await?;
        let Some((run_id, version, state)) = owner else {
            return Ok(assigned);
        };
        if !state.is_terminal() {
            return Ok(false);
        }
        self.engine
            .require_port()?
            .record_turn_effort(run_id, version, effort.value.clone())
            .await?;
        Ok(true)
    }

    pub(super) async fn pending(
        &self,
        after: Option<BillingKey>,
    ) -> Result<Vec<BillingKey>, BoxedError> {
        self.pool
            .read(ReadLength::Long, move |reader| {
                let (thread, turn) = after.as_ref().map_or(("", ""), |key| {
                    (key.thread_id.as_str(), key.turn_id.as_str())
                });
                let mut statement = reader.prepare(
                    "SELECT billing_thread_id,billing_turn_id
                 FROM provider_account_usage_turns
                 WHERE provider=?1 AND billing_thread_id IS NOT NULL AND billing_turn_id IS NOT NULL
                   AND (billing_thread_id,billing_turn_id)>(?2,?3)
                 GROUP BY billing_thread_id,billing_turn_id
                 HAVING COUNT(*) FILTER (WHERE cost_source='providerReported') = 0
                    AND COUNT(*) FILTER (
                        WHERE billing_uses_plan IS NOT 0 AND cost_usd_micros IS NULL AND is_held=0
                    ) > 0
                 ORDER BY billing_thread_id,billing_turn_id LIMIT ?4",
                )?;
                Ok(statement
                    .query_map(
                        params![
                            DESCRIPTOR.provider_id().as_str(),
                            thread,
                            turn,
                            i64::try_from(PAGE)?
                        ],
                        |row| {
                            Ok(BillingKey {
                                thread_id: text_column(row, 0, closed_word)?,
                                turn_id: text_column(row, 1, closed_word)?,
                            })
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    pub(super) async fn charge(&self, key: &BillingKey) -> Result<Option<StoredTurn>, BoxedError> {
        let key = key.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare(&CHARGE_SQL)?;
                let provider = DESCRIPTOR.provider_id();
                let params = params![
                    provider.as_str(),
                    key.thread_id.as_str(),
                    key.turn_id.as_str(),
                    <&'static str>::from(ProviderAuthMode::OauthSubscription),
                    <&'static str>::from(ProviderAuthMode::OauthToken)
                ];
                Ok(statement
                    .query_row(params, |row| {
                        if row.get(7)? {
                            return Ok(Some(StoredTurn::Charged));
                        }
                        if row.get(8)? {
                            return Ok(Some(StoredTurn::ByRequest));
                        }
                        if !row.get::<_, bool>(9)? {
                            return Ok(None);
                        }
                        Ok(Some(StoredTurn::Pending(Charge {
                            session: optional_text_column(row, 0, closed_word)?,
                            row: RecordedUsage {
                                event_id: text_column(row, 1, closed_word)?,
                                provider_account_id: text_column(row, 2, closed_word)?,
                                run_id: optional_text_column(row, 3, closed_word)?,
                                subagent_id: optional_text_column(row, 4, closed_word)?,
                            },
                            model: text_column(row, 5, closed_word)?,
                            native: row.get(6)?,
                        })))
                    })
                    .optional()?
                    .flatten())
            })
            .await
    }

    // Both kinds of report need complete thread tokens. Only a cumulative subtraction needs
    // one payer and one price source across the thread, with exactly one outstanding turn.
    // For a direct report, charge() checks the payer and session on the named turn itself.
    // That same check confirms the outstanding turn's sign-in before and after a status read.
    pub(super) async fn coverage(&self, key: &BillingKey) -> Result<Option<Coverage>, BoxedError> {
        let key = key.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare(
                    "WITH turns AS (
                        SELECT billing_turn_id AS turn, SUM(total_tokens) AS tokens,
                               COUNT(*) - COUNT(total_tokens) AS missing, SUM(cost_usd_micros) AS cost,
                               MAX(billing_uses_plan IS 0 OR is_held
                                    OR COALESCE(cost_source <> 'providerReported', 0))
                                   AS estimated,
                               MIN(account_id) AS first_account, MAX(account_id) AS last_account,
                               MIN(COALESCE(session_id, '')) AS first_session,
                               MAX(COALESCE(session_id, '')) AS last_session,
                               MIN(COALESCE(billing_account_plan, '')) AS first_plan,
                               MAX(COALESCE(billing_account_plan, '')) AS last_plan
                          FROM provider_account_usage_turns
                         WHERE provider = ?1 AND billing_thread_id = ?2
                         GROUP BY billing_turn_id)
                     SELECT SUM(tokens), SUM(tokens) FILTER (WHERE turn = ?3),
                            COALESCE(SUM(cost), 0),
                            COUNT(*) - COUNT(cost) = 1 AND MAX(estimated) = 0
                                AND MIN(first_account) = MAX(last_account)
                                AND MIN(first_session) = MAX(last_session)
                                AND MIN(first_plan) = MAX(last_plan)
                       FROM turns
                     HAVING COUNT(*) = COUNT(turn) AND SUM(missing) = 0
                        AND COUNT(*) FILTER (WHERE turn = ?3 AND cost IS NULL) = 1",
                )?;
                Ok(statement
                    .query_row(
                        params![
                            DESCRIPTOR.provider_id().as_str(),
                            key.thread_id.as_str(),
                            key.turn_id.as_str()
                        ],
                        |row| {
                            Ok(Coverage {
                                tokens: unsigned_integer_column(row, 0)?,
                                turn_tokens: unsigned_integer_column(row, 1)?,
                                committed: row.get::<_, bool>(3)?
                                    .then(|| unsigned_integer_column(row, 2))
                                    .transpose()?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    /// Release only pending estimates. Ent26 requires a native figure even when an operation
    /// is unavailable. API keys are already on the live or held list path.
    pub(super) async fn use_list(&self, key: &BillingKey) -> Result<(), BoxedError> {
        let mut last = 0;
        loop {
            let key = key.clone();
            let rows = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let mut statement = reader.prepare(&LIST_ROWS_SQL)?;
                    Ok::<_, BoxedError>(
                        statement
                            .query_map(
                                params![
                                    DESCRIPTOR.provider_id().as_str(),
                                    key.thread_id.as_str(),
                                    key.turn_id.as_str(),
                                    <&'static str>::from(ProviderAuthMode::OauthSubscription),
                                    <&'static str>::from(ProviderAuthMode::OauthToken),
                                    last
                                ],
                                |row| {
                                    Ok((
                                        row.get::<_, i64>(6)?,
                                        UnpricedUsageKey::read(row)?,
                                        text_column(row, 7, closed_word)?,
                                    ))
                                },
                            )?
                            .collect::<rusqlite::Result<Vec<_>>>()?,
                    )
                })
                .await?;
            if rows.is_empty() {
                return Ok(());
            }
            let mut requests = HashMap::new();
            for (position, key, row_id) in rows {
                requests.entry(key).or_insert_with(Vec::new).push(row_id);
                last = position;
            }
            for (key, row_ids) in requests {
                self.held
                    .require_port()?
                    .request_held(HeldRequest { key, row_ids })
                    .await?;
            }
        }
    }
}
