//! The unpriced readings survive a close, a switch and a restart. Their original account
//! and session come from the usage projection, never the service now answering the read.

use rusqlite::{OptionalExtension as _, params};
use sidekicks_contracts::event::usage::UsageBillingTurn;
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

use super::Worker;
use crate::DESCRIPTOR;

pub(super) const PAGE: usize = 16;

pub(super) struct Charge {
    pub(super) session: SessionId,
    pub(super) row: RecordedUsage,
    pub(super) model: FreeFormText<EVENT_FIELD_MAX_LEN>,
    pub(super) native: bool,
    pub(super) settled: bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct Coverage {
    pub(super) tokens: u64,
    pub(super) committed: u64,
}

impl Worker {
    pub(super) async fn pending(
        &self,
        after: Option<UsageBillingTurn>,
    ) -> Result<Vec<UsageBillingTurn>, BoxedError> {
        self.pool
            .read(ReadLength::Long, move |reader| {
                let (thread, turn) = after.as_ref().map_or(("", ""), |key| {
                    (key.thread_id.as_str(), key.turn_id.as_str())
                });
                let mut statement = reader.prepare(
                    "SELECT billing_thread_id,billing_turn_id
                 FROM provider_account_usage_turns
                 WHERE provider=?1 AND billing_turn_id IS NOT NULL
                   AND (billing_thread_id,billing_turn_id)>(?2,?3)
                 GROUP BY billing_thread_id,billing_turn_id
                 HAVING COUNT(cost_usd_micros)=0 AND MAX(is_held)=0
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
                            Ok(UsageBillingTurn {
                                thread_id: text_column(row, 0, closed_word)?,
                                turn_id: text_column(row, 1, closed_word)?,
                            })
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    pub(super) async fn charge(
        &self,
        key: &UsageBillingTurn,
    ) -> Result<Option<Charge>, BoxedError> {
        let key = key.clone();
        self.pool.read(ReadLength::Short,move |reader|{
            // Only a turn billed on one account in one session can use this whole-turn price.
            let mut statement=reader.prepare(
                "SELECT u.session_id, u.turn_id, u.account_id, u.run_id, u.subagent_id, u.model_id,
                        lower(COALESCE(a.observed_account_plan,''))='ent26',
                        COUNT(u.cost_usd_micros)>0 OR SUM(u.is_held)>0, MIN(u.rowid)
                 FROM provider_account_usage_turns u JOIN provider_accounts a ON a.account_id=u.account_id
                 WHERE u.provider=?1 AND u.billing_thread_id=?2 AND u.billing_turn_id=?3
                 HAVING COUNT(DISTINCT u.account_id)=1 AND COUNT(DISTINCT u.session_id)=1"
            )?;
            Ok(statement.query_row(params![DESCRIPTOR.provider_id().as_str(),key.thread_id.as_str(),key.turn_id.as_str()], |row|
                Ok(Charge{
                    session:text_column(row,0,closed_word)?,
                    row:RecordedUsage{
                        event_id:text_column(row,1,closed_word)?,
                        provider_account_id:text_column(row,2,closed_word)?,
                        run_id:optional_text_column(row,3,closed_word)?,
                        subagent_id:optional_text_column(row,4,closed_word)?,
                    },
                    model:text_column(row,5,closed_word)?,
                    native:row.get(6)?,
                    settled:row.get(7)?,
                })
            ).optional()?)
        }).await
    }

    // A cumulative reading is safe to subtract only with a complete prefix and a single
    // outstanding turn, under the same session and account throughout the thread.
    pub(super) async fn coverage(
        &self,
        key: &UsageBillingTurn,
    ) -> Result<Option<Coverage>, BoxedError> {
        let key = key.clone();
        self.pool.read(ReadLength::Short,move |reader|{
            let mut statement=reader.prepare(
                "WITH turns AS (
                    SELECT billing_turn_id AS turn, SUM(total_tokens) AS tokens,
                           COUNT(*)-COUNT(total_tokens) AS missing, SUM(cost_usd_micros) AS cost,
                           MAX(is_held OR COALESCE(cost_source <> 'providerReported', 0)) AS estimated,
                           MIN(account_id) AS first_account, MAX(account_id) AS last_account,
                           MIN(session_id) AS first_session, MAX(session_id) AS last_session
                    FROM provider_account_usage_turns
                    WHERE provider=?1 AND billing_thread_id=?2 AND billing_turn_id IS NOT NULL
                    GROUP BY billing_turn_id)
                 SELECT SUM(tokens), COALESCE(SUM(cost),0) FROM turns
                 HAVING SUM(missing)=0 AND MAX(estimated)=0 AND COUNT(*)-COUNT(cost)=1
                   AND MAX(CASE WHEN cost IS NULL THEN turn END)=?3
                   AND MIN(first_account)=MAX(last_account) AND MIN(first_session)=MAX(last_session)"
            )?;
            Ok(statement.query_row(params![DESCRIPTOR.provider_id().as_str(),key.thread_id.as_str(),key.turn_id.as_str()],|row|Ok(Coverage{
                tokens: unsigned_integer_column(row,0)?,
                committed:unsigned_integer_column(row,1)?,
            })).optional()?)
        }).await
    }

    /// Only an unsupported provider operation releases a pending charge to list pricing.
    pub(super) async fn use_list(&self, key: &UsageBillingTurn) -> Result<(), BoxedError> {
        let mut last = 0;
        loop {
            let key = key.clone();
            let rows = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let mut statement = reader.prepare(
                        "SELECT rowid,turn_id,account_id,model_id,speed,processing_region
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
                                        row.get::<_, i64>(0)?,
                                        HeldRequest {
                                            key: UnpricedUsageKey {
                                                provider: DESCRIPTOR.provider_id(),
                                                account_id: text_column(row, 2, closed_word)?,
                                                model_id: optional_text_column(
                                                    row,
                                                    3,
                                                    closed_word,
                                                )?,
                                                speed: optional_text_column(row, 4, closed_word)?,
                                                processing_region: optional_text_column(
                                                    row,
                                                    5,
                                                    closed_word,
                                                )?,
                                            },
                                            row_ids: vec![text_column(row, 1, closed_word)?],
                                        },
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
            for (position, request) in rows {
                self.held.require_port()?.request_held(request).await?;
                last = position;
            }
        }
    }
}
