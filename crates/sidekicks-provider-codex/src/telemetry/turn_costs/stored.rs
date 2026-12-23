//! The unpriced readings survive a close, a switch and a restart. Their original account
//! and session come from the usage projection, never the service now answering the read.

use std::collections::HashMap;

use rusqlite::{OptionalExtension as _, params};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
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

use super::{BillingKey, Worker};
use crate::DESCRIPTOR;

pub(super) const PAGE: usize = 16;

pub(super) struct Charge {
    pub(super) session: Option<SessionId>,
    pub(super) row: RecordedUsage,
    pub(super) model: FreeFormText<EVENT_FIELD_MAX_LEN>,
    pub(super) native: bool,
    pub(super) settled: bool,
    pub(super) list_priced: bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct Coverage {
    pub(super) tokens: u64,
    pub(super) committed: u64,
}

impl Worker {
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
                    AND COUNT(*) FILTER (WHERE cost_usd_micros IS NULL AND is_held=0) > 0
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

    pub(super) async fn charge(&self, key: &BillingKey) -> Result<Option<Charge>, BoxedError> {
        let key = key.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                // The single MIN selects the first reading as the anchor for the whole turn.
                // A partial list handoff must finish even when a later export arrives.
                let mut statement = reader.prepare(
                    "SELECT session_id, turn_id, account_id, run_id, subagent_id, model_id,
                        lower(COALESCE(billing_account_plan,''))='ent26',
                        COUNT(*) FILTER (WHERE cost_source='providerReported') > 0,
                        COUNT(*) FILTER (WHERE is_held=1 OR cost_source='derivedExact') > 0,
                        MIN(rowid)
                 FROM provider_account_usage_turns
                 WHERE provider=?1 AND billing_thread_id=?2 AND billing_turn_id=?3
                 HAVING COUNT(DISTINCT account_id)=1
                   AND COUNT(DISTINCT COALESCE(session_id, ''))=1
                   AND COUNT(DISTINCT COALESCE(billing_account_plan, ''))=1",
                )?;
                let provider = DESCRIPTOR.provider_id();
                let params = params![
                    provider.as_str(),
                    key.thread_id.as_str(),
                    key.turn_id.as_str()
                ];
                Ok(statement
                    .query_row(params, |row| {
                        Ok(Charge {
                            session: optional_text_column(row, 0, closed_word)?,
                            row: RecordedUsage {
                                event_id: text_column(row, 1, closed_word)?,
                                provider_account_id: text_column(row, 2, closed_word)?,
                                run_id: optional_text_column(row, 3, closed_word)?,
                                subagent_id: optional_text_column(row, 4, closed_word)?,
                            },
                            model: text_column(row, 5, closed_word)?,
                            native: row.get(6)?,
                            settled: row.get(7)?,
                            list_priced: row.get(8)?,
                        })
                    })
                    .optional()?)
            })
            .await
    }

    // A cumulative reading is safe to subtract only with a complete prefix and a single
    // outstanding turn, under the same session and account throughout the thread.
    pub(super) async fn coverage(&self, key: &BillingKey) -> Result<Option<Coverage>, BoxedError> {
        let key = key.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare(
                    "WITH turns AS (
                        SELECT billing_turn_id AS turn, SUM(total_tokens) AS tokens,
                               COUNT(*) - COUNT(total_tokens) AS missing, SUM(cost_usd_micros) AS cost,
                               MAX(is_held OR COALESCE(cost_source <> 'providerReported', 0))
                                   AS estimated,
                               MIN(account_id) AS first_account, MAX(account_id) AS last_account,
                               MIN(COALESCE(session_id, '')) AS first_session,
                               MAX(COALESCE(session_id, '')) AS last_session,
                               MIN(COALESCE(billing_account_plan, '')) AS first_plan,
                               MAX(COALESCE(billing_account_plan, '')) AS last_plan
                          FROM provider_account_usage_turns
                         WHERE provider = ?1 AND billing_thread_id = ?2
                         GROUP BY billing_turn_id)
                     SELECT SUM(tokens), COALESCE(SUM(cost), 0) FROM turns
                     HAVING COUNT(*) = COUNT(turn) AND SUM(missing) = 0 AND MAX(estimated) = 0
                        AND COUNT(*) - COUNT(cost) = 1
                        AND MAX(CASE WHEN cost IS NULL THEN turn END) = ?3
                        AND MIN(first_account) = MAX(last_account)
                        AND MIN(first_session) = MAX(last_session)
                        AND MIN(first_plan) = MAX(last_plan)",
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
                                committed: unsigned_integer_column(row, 1)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    /// Only an unsupported provider operation releases a pending charge to list pricing.
    pub(super) async fn use_list(&self, key: &BillingKey) -> Result<(), BoxedError> {
        let mut last = 0;
        loop {
            let key = key.clone();
            let rows = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let mut statement = reader.prepare(
                        "SELECT provider, account_id, model_id, speed, processing_region, rowid, turn_id
                     FROM provider_account_usage_turns WHERE provider=?1 AND billing_thread_id=?2
                       AND billing_turn_id=?3 AND rowid>?4 AND cost_usd_micros IS NULL AND is_held=0
                     ORDER BY rowid LIMIT 64",
                    )?;
                    Ok::<_, BoxedError>(
                        statement
                            .query_map(
                                params![
                                    DESCRIPTOR.provider_id().as_str(),
                                    key.thread_id.as_str(),
                                    key.turn_id.as_str(),
                                    last
                                ],
                                |row| {
                                    Ok((
                                        row.get::<_, i64>(5)?,
                                        UnpricedUsageKey::read(row)?,
                                        text_column(row, 6, closed_word)?,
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
