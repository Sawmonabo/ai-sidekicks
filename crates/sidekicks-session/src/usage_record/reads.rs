//! The usage record's reads of the log and the accounts: where a reading's row goes, an account's
//! generation and the quota windows kept for it, a run's tally seeded once per run, the turn a
//! provider's turn id opened, a thread's prior counts, whether a request's rows are held, the
//! thread tier live at an instant and the tokens of a sighting record's row.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::usage::UsageContainment;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::cost::TokensPerRun;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::turn_attribution::{EpochPosition, TURN_STARTED_EVENT_TYPE};
use sidekicks_provider::account::registry::credential_generation;
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_store::database::stored_column::{
    optional_safe_int_column, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};
use sidekicks_store::events::session::usage::{
    COUNTED_SIGHTINGS_SQL, attributed_usage_sql, token_count_sum_sql,
};

use crate::agent_tree::read::{CURRENT_HELPER_SQL, HELPER_ALIAS_JOIN};
use crate::run::engine::usage_tallies::{RunUsageTally, TokenLimitStop};
use crate::run::read::{RunStateReader, provider_lineage_sql};
use crate::transcript::turn_attribution::RunTurnReads;
use crate::usage_record::UsageRecordError;

const SELECT_CREDENTIAL_GENERATION_SQL: &str =
    "SELECT credential_generation FROM provider_accounts WHERE account_id = ?1";

const SELECT_STORED_WINDOWS_SQL: &str = "
  SELECT limit_id, window_mins, label, used_percent, resets_at, observed_credential_generation
    FROM provider_account_usage_windows
   WHERE account_id = ?1";

// Verify the original helper run for a delayed reading. Otherwise take its newest start.
static SELECT_HELPER_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    let started = SessionEventType::AgentSubagentStarted;
    format!(
        "SELECT json_extract(started.payload, '$.childRunId')
  FROM session_events AS started
  {HELPER_ALIAS_JOIN}
  WHERE started.session_id = @session_id
    AND category = '{started_category}'
    AND type = '{started}'
    AND json_extract(started.payload, '$.provider') = @provider
    AND {CURRENT_HELPER_SQL} = @subagent_id
    AND {readable}
    AND json_extract(started.payload, '$.childRunId') IS NOT NULL
    AND (@original IS NULL OR json_extract(started.payload, '$.childRunId') = @original)
  ORDER BY sequence DESC
  LIMIT 1",
        started = started.as_str(),
        readable =
            sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql("started"),
        started_category = started.category().as_str(),
    )
});

// The token limit admitted with the run: its own, else, for a provider subagent, that of the
// nearest run above it that carries one, whose admission its helper's run shares.
static SELECT_ADMITTED_TOKEN_LIMIT_SQL: LazyLock<String> = LazyLock::new(|| {
    let queued = SessionEventType::AgentRunQueued;
    format!(
        "WITH RECURSIVE {lineage}
  SELECT json_extract(queued.payload, '$.effectiveRunConfig.tokenLimit')
  FROM lineage JOIN session_events AS queued
    ON queued.session_id = @session_id
   AND queued.category = '{queued_category}'
   AND queued.type = '{queued}'
   AND queued.run_id = lineage.run_id
  WHERE json_extract(queued.payload, '$.effectiveRunConfig.tokenLimit') IS NOT NULL
  ORDER BY lineage.depth
  LIMIT 1",
        queued = queued.as_str(),
        queued_category = queued.category().as_str(),
        lineage = provider_lineage_sql("SELECT @run_id AS run_id"),
    )
});

// A run's token count: its own rows, the session's rows whose sighting records a later sighting
// counted toward the run, each through the record's link to its row, and the tokens of each row
// no session owns whose record a later sighting counted toward the run, kept on its record.
static SELECT_TOKEN_COUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    let recorded = SessionEventType::UsageTokenCountRecorded;
    format!(
        "SELECT
  (SELECT {tokens}
     FROM session_events
     WHERE session_id = @session_id
       AND type = '{recorded}'
       AND run_id = @run_id)
  + (SELECT {tokens}
       FROM session_events
       WHERE session_id = @session_id AND run_id IS NULL AND type = '{recorded}'
         AND id IN (SELECT event_id FROM ({assigned}) WHERE run_id = @run_id))
  + (SELECT COALESCE(SUM(token_count), 0) FROM ({COUNTED_SIGHTINGS_SQL})
      WHERE run_id = @run_id AND token_count IS NOT NULL)",
        assigned = attributed_usage_sql("@session_id", false),
        recorded = recorded.as_str(),
        tokens = token_count_sum_sql(),
    )
});

// The token count of the row a sighting record's first sighting priced: a session's row, or one
// no session owns, whose tokens its record keeps.
static SELECT_RECORD_TOKEN_COUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT
  (SELECT {tokens}
     FROM session_events
     WHERE id IN (SELECT usage_row_id FROM usage_sightings
                   WHERE record_id = @record_id AND session_id IS NOT NULL))
  + (SELECT COALESCE(SUM(token_count), 0) FROM usage_sightings
      WHERE record_id = @record_id AND token_count IS NOT NULL)",
        tokens = token_count_sum_sql()
    )
});

// The newest turn of the run the provider opened under its own turn id, through the log's
// run-and-type index.
static SELECT_TURN_OPENING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sequence FROM session_events AS event
  WHERE session_id = @session_id AND type = '{TURN_STARTED_EVENT_TYPE}' AND run_id = @run_id
    AND json_extract(payload, '$.providerTurnId') = @provider_turn_id AND {}
  ORDER BY sequence DESC
  LIMIT 1",
        readable_event_sql("event")
    )
});

// The thread tier of a session's latest row carrying one at or before an instant, found by the
// session and time index; the stored instants share one fixed-width form, so text orders them.
const SELECT_THREAD_SPEED_AT_SQL: &str = "SELECT thread_speed FROM provider_account_usage_turns
   WHERE session_id = @session_id AND occurred_at <= @at AND thread_speed IS NOT NULL
   ORDER BY occurred_at DESC LIMIT 1";

// The run of a session's latest row of its own, a helper's aside, at or before an instant, found
// by the session and time index; NULL where that row has no run.
const SELECT_RUN_AT_SQL: &str = "SELECT run_id FROM provider_account_usage_turns
   WHERE session_id = @session_id AND occurred_at <= @at AND subagent_id IS NULL
   ORDER BY occurred_at DESC LIMIT 1";

// One thread's counters, independent of its parent and siblings. Runtime bindings identify
// standalone runs. Helpers name their own thread at creation. A billing thread, when reported,
// must agree: a run can carry requests from another conversation. Keep each unseen axis NULL.
static SELECT_PRIOR_EMITTED_SQL: LazyLock<String> = LazyLock::new(|| {
    let recorded = SessionEventType::UsageTokenCountRecorded;
    let subtracted = serde_json::to_value(UsageContainment::ConfirmedSubtracted)
        .expect("a closed enum serializes");
    let subtracted = subtracted
        .as_str()
        .expect("a unit variant serializes to its name");
    format!(
        "WITH threads AS (
    SELECT binding.run_id, binding.provider_name, NULL AS helper
      FROM runs JOIN runtime_bindings AS binding ON binding.run_id = runs.run_id
     WHERE runs.session_id = @session_id AND binding.resume_handle = @thread_id
    UNION
    SELECT queued.run_id, json_extract(queued.payload, '$.providerChild.provider'), @thread_id
      FROM session_events AS queued
     WHERE queued.session_id = @session_id AND queued.type = '{queued}'
       AND json_extract(queued.payload, '$.providerChild.subagentId') = @thread_id
       AND {queued_readable}
  ), marked AS (
    SELECT sighting.*, threads.provider_name
      FROM threads JOIN ({COUNTED_SIGHTINGS_SQL}) AS sighting ON sighting.run_id = threads.run_id
     WHERE sighting.session_id = @session_id
       AND (sighting.billing_thread_id IS NULL OR sighting.billing_thread_id = @thread_id)
  ), events AS (
    SELECT token.payload FROM threads JOIN session_events AS token ON token.run_id = threads.run_id
     WHERE token.session_id = @session_id AND token.type = '{recorded}' AND {readable}
       AND json_extract(token.payload, '$.providerName') = threads.provider_name
       AND json_extract(token.payload, '$.subagentId') IS threads.helper
    UNION ALL
    SELECT token.payload FROM ({assigned}) AS assigned
      JOIN threads ON threads.run_id = assigned.run_id
      JOIN session_events AS token ON token.id = assigned.event_id
     WHERE token.session_id = @session_id AND token.type = '{recorded}' AND {readable}
       AND token.run_id IS NULL AND json_extract(token.payload, '$.providerName') = threads.provider_name
  ), axes AS (
    SELECT json_extract(payload, '$.inputTokens')
           + CASE WHEN json_extract(payload, '$.containment') = '{subtracted}'
               THEN COALESCE(json_extract(payload, '$.cacheReadTokens'), 0)
                  + COALESCE(json_extract(payload, '$.cacheWriteTokens'), 0)
               ELSE 0 END AS input,
           json_extract(payload, '$.cacheReadTokens') AS cached,
           json_extract(payload, '$.cacheWriteTokens') AS written,
           json_extract(payload, '$.outputTokens') AS output,
           json_extract(payload, '$.reasoningTokens') AS reasoning,
           json_extract(payload, '$.tokenCount') AS total
      FROM events WHERE COALESCE(json_extract(payload, '$.billingTurn.threadId'), @thread_id) = @thread_id
    UNION ALL
    SELECT CASE WHEN total_tokens = input_tokens + output_tokens
                                   + COALESCE(cache_read_tokens, 0) + COALESCE(cache_write_tokens, 0)
                THEN total_tokens - output_tokens ELSE input_tokens END,
           cache_read_tokens, cache_write_tokens, output_tokens, reasoning_tokens, total_tokens
      FROM marked JOIN provider_account_usage_turns AS usage ON usage.turn_id = marked.usage_row_id
     WHERE marked.token_count IS NOT NULL AND usage.session_id IS NULL
       AND usage.account_id = marked.account_id AND usage.provider = marked.provider_name
       AND COALESCE(usage.billing_thread_id, marked.billing_thread_id) = @thread_id
  )
  SELECT SUM(input), SUM(cached), SUM(written), SUM(output), SUM(reasoning), SUM(total) FROM axes",
        queued = SessionEventType::AgentRunQueued.as_str(),
        assigned = attributed_usage_sql("@session_id", true),
        queued_readable = readable_event_sql("queued"),
        readable = readable_event_sql("token"),
        recorded = recorded.as_str(),
    )
});

/// Where a metered reading's row goes: the binding's run or a helper's own run, none for the
/// session's own spend, and the account it is charged to with that account's generation.
pub(super) struct MeteredTarget {
    /// The run the row is recorded on and counted toward, `None` for the session's own spend.
    pub(super) run_id: Option<RunId>,
    /// The account the reading is charged to.
    pub(super) provider_account_id: ProviderAccountId,
    /// That account's credential generation as the accounts table holds it now.
    pub(super) credential_generation: CredentialGeneration,
}

/// The target of a reading on `binding_id` that is `owner`'s, a helper's own run read from the log
/// only where `kept_helper_run` does not already name it, charged to `ran_on`, the account the
/// reading ran on, else to the binding's. Fails as the binding, the helper's start or the account
/// is missing, or a read fails.
pub(super) fn read_metered_target(
    reader: &Connection,
    session_id: SessionId,
    binding_id: Option<&RuntimeBindingId>,
    owner: &MeteredUsageOwner,
    kept_helper_run: Option<RunId>,
    ran_on: Option<ProviderAccountId>,
) -> Result<MeteredTarget, UsageRecordError> {
    // An isolated pass may run on another provider or before the first session turn.
    // Its usage has an explicit account and no run binding to look up.
    if let (MeteredUsageOwner::Session, Some(account)) = (owner, &ran_on) {
        return Ok(MeteredTarget {
            run_id: None,
            provider_account_id: account.clone(),
            credential_generation: read_credential_generation(reader, account.clone())?,
        });
    }
    let binding_id = binding_id.ok_or(UsageRecordError::MissingBinding)?;
    let binding =
        read_binding(reader, binding_id)?.ok_or_else(|| UsageRecordError::BindingNotFound {
            binding_id: binding_id.clone(),
        })?;
    let provider_account_id = ran_on.unwrap_or(binding.spawn_config.provider_account_id);
    let run_id = match owner {
        MeteredUsageOwner::Run => Some(binding.run_id),
        MeteredUsageOwner::Helper(subagent_id) => match kept_helper_run {
            Some(helper_run_id) => Some(helper_run_id),
            None => Some(read_helper_run(
                reader,
                session_id,
                &binding.provider_name,
                subagent_id,
                None,
            )?),
        },
        MeteredUsageOwner::HelperRun {
            subagent_id,
            run_id,
        } => Some(read_helper_run(
            reader,
            session_id,
            &binding.provider_name,
            subagent_id,
            Some(*run_id),
        )?),
        MeteredUsageOwner::Session => None,
    };
    let credential_generation = read_credential_generation(reader, provider_account_id.clone())?;
    Ok(MeteredTarget {
        run_id,
        provider_account_id,
        credential_generation,
    })
}

// The own run of `subagent_id`, which its rows are recorded on and counted toward.
fn read_helper_run(
    reader: &Connection,
    session_id: SessionId,
    provider: &ProviderId,
    subagent_id: &SubagentId,
    original: Option<RunId>,
) -> Result<RunId, UsageRecordError> {
    let found = reader
        .prepare_cached(&SELECT_HELPER_RUN_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@provider": provider.as_str(),
                "@subagent_id": subagent_id.as_str(),
                "@original": original.map(|run| run.text().as_str().to_owned()),
            },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )
        .optional()?;
    found.ok_or_else(|| UsageRecordError::HelperNotStarted {
        subagent_id: subagent_id.clone(),
    })
}

/// The account's credential generation as the accounts table holds it now. Fails with
/// [`UsageRecordError::AccountNotRegistered`] for an account the table does not hold.
pub(super) fn read_credential_generation(
    reader: &Connection,
    provider_account_id: ProviderAccountId,
) -> Result<CredentialGeneration, UsageRecordError> {
    reader
        .prepare_cached(SELECT_CREDENTIAL_GENERATION_SQL)?
        .query_row([provider_account_id.as_str()], |row| {
            credential_generation(0, row.get(0)?)
        })
        .optional()?
        .ok_or(UsageRecordError::AccountNotRegistered {
            provider_account_id,
        })
}

/// One quota window of an account as the window projection keeps it.
#[derive(Debug)]
pub(super) struct StoredQuotaWindow {
    /// The provider's name for the limit, the reserved one where the reading named none.
    pub(super) limit_id: String,
    /// The window's length in minutes, `None` where the reading named none.
    pub(super) window_mins: Option<i64>,
    /// The label that names a window with no length.
    pub(super) label: Option<String>,
    /// The share of the window used, in percent.
    pub(super) used_percent: f64,
    /// When the window resets, as the reading wrote it.
    pub(super) resets_at: Option<String>,
    /// The account's generation when it was read.
    pub(super) credential_generation: CredentialGeneration,
}

/// Every quota window the projection keeps for `provider_account_id`, none for an account it
/// keeps none of. Fails when the stored windows cannot be read.
pub(super) fn read_stored_windows(
    reader: &Connection,
    provider_account_id: &ProviderAccountId,
) -> Result<Vec<StoredQuotaWindow>, UsageRecordError> {
    let windows = reader
        .prepare_cached(SELECT_STORED_WINDOWS_SQL)?
        .query_map([provider_account_id.as_str()], |row| {
            Ok(StoredQuotaWindow {
                limit_id: row.get(0)?,
                window_mins: row.get(1)?,
                label: row.get(2)?,
                used_percent: row.get(3)?,
                resets_at: row.get(4)?,
                credential_generation: credential_generation(5, row.get(5)?)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(windows)
}

/// An explicit session change, including a switch back to Unlimited.
pub(super) struct ChangedTokenLimit(pub(super) Option<TokensPerRun>);

// A provider-native helper inherits its parent's admission, even if it started after the edit.
static SELECT_CHANGED_TOKEN_LIMIT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT tokens_per_run FROM session_budgets
        WHERE session_id = @session_id AND tokens_changed_through IS NOT NULL
          AND EXISTS (WITH RECURSIVE {}
            SELECT 1 FROM lineage JOIN session_events queued ON queued.run_id = lineage.run_id
            WHERE queued.session_id = @session_id AND queued.type = '{}'
              AND queued.sequence <= tokens_changed_through)",
        provider_lineage_sql("SELECT @run_id AS run_id"),
        SessionEventType::AgentRunQueued.as_str()
    )
});

/// The session change that supersedes this run's admission, absent while its own override applies.
pub(super) fn changed_token_limit(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
) -> rusqlite::Result<Option<ChangedTokenLimit>> {
    reader
        .prepare_cached(&SELECT_CHANGED_TOKEN_LIMIT_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
            },
            |row| {
                Ok(ChangedTokenLimit(
                    optional_safe_int_column(row, 0)?.map(TokensPerRun),
                ))
            },
        )
        .optional()
}

/// `run_id`'s tally as its log stands, read at its first report: the token limit admitted with it
/// and the count of its rows so far with the session's rows its sightings counted
/// toward it; `None` for a run that has ended or that the daemon has no row for, which no limit
/// stops.
pub(super) fn read_tally_seed(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
) -> Result<Option<RunUsageTally>, UsageRecordError> {
    let is_live = RunStateReader::new(reader)
        .read_run(&run_id)?
        .is_some_and(|run| !run.state.is_terminal());
    if !is_live {
        return Ok(None);
    }
    let session = session_id.text();
    let token_limit = reader
        .prepare_cached(&SELECT_ADMITTED_TOKEN_LIMIT_SQL)?
        .query_row(
            named_params! {
                "@session_id": session.as_str(),
                "@run_id": run_id.text().as_str(),
            },
            |row| safe_int_column::<1>(row, 0),
        )
        .optional()?
        .map(TokensPerRun);
    // A run without a limit can gain one later, including after a restart.
    let token_count = {
        let count: i64 = reader.prepare_cached(&SELECT_TOKEN_COUNT_SQL)?.query_row(
            named_params! {
                "@session_id": session.as_str(),
                "@run_id": run_id.text().as_str(),
            },
            |row| row.get(0),
        )?;
        token_count_of(count)?
    };
    Ok(Some(RunUsageTally {
        token_limit,
        token_count,
        limit_stop: TokenLimitStop::Unasked,
        turn_opening: None,
    }))
}

/// The token count of the row that opened the sighting record `record_id`, a session's or one no
/// session owns, 0 where the record names no row. Fails as the read fails.
pub(super) fn read_counted_record_tokens(
    reader: &Connection,
    record_id: i64,
) -> Result<u64, UsageRecordError> {
    let count: i64 = reader
        .prepare_cached(&SELECT_RECORD_TOKEN_COUNT_SQL)?
        .query_row(named_params! { "@record_id": record_id }, |row| row.get(0))?;
    Ok(token_count_of(count)?)
}

// A summed token count as stored, which is never negative.
fn token_count_of(count: i64) -> rusqlite::Result<u64> {
    u64::try_from(count).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

/// The epoch and run position of `run_id`'s newest turn the provider opened under
/// `provider_turn_id`, as the run stood once that turn started; `None` when no such turn is in the
/// readable log.
pub(super) fn read_turn_opening(
    reader: &Connection,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: RunId,
    provider_turn_id: &str,
) -> Result<Option<EpochPosition>, UsageRecordError> {
    let read_bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    let opening: Option<i64> = reader
        .prepare_cached(&SELECT_TURN_OPENING_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@provider_turn_id": provider_turn_id,
                "@read_bound": read_bound,
            },
            |row| row.get(0),
        )
        .optional()?;
    let Some(opening) = opening else {
        return Ok(None);
    };
    let standing = RunTurnReads::new(reader, read_damaged_from_sequence).read_standing_before(
        &session_id,
        &run_id,
        opening + 1,
    )?;
    Ok(Some(standing))
}

/// The cumulative counts the rows of `thread_id`'s own runs on `session_id` carry, each axis as
/// the provider counted it.
pub(super) fn read_prior_emitted(
    reader: &Connection,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
    thread_id: &str,
) -> Result<UsageAxisCounts, UsageRecordError> {
    let read_bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    let sums = reader
        .prepare_cached(&SELECT_PRIOR_EMITTED_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@thread_id": thread_id,
                "@read_bound": read_bound,
            },
            |row| {
                let sum = |index: usize| -> rusqlite::Result<Option<u64>> {
                    row.get::<_, Option<i64>>(index)?
                        .map(|sum| {
                            u64::try_from(sum).map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    index,
                                    rusqlite::types::Type::Integer,
                                    Box::new(error),
                                )
                            })
                        })
                        .transpose()
                };
                Ok(UsageAxisCounts {
                    input: sum(0)?,
                    cached_input: sum(1)?,
                    cache_write_input: sum(2)?,
                    output: sum(3)?,
                    reasoning_output: sum(4)?,
                    total: sum(5)?,
                })
            },
        )?;
    Ok(sums)
}

/// The thread tier of `session_id`'s latest row that carries one at or before `at`, in the stored
/// form; `None` where no such row carries one.
pub(super) fn read_thread_speed_at(
    reader: &Connection,
    session_id: SessionId,
    at: &str,
) -> Result<Option<String>, UsageRecordError> {
    let thread_speed = reader
        .prepare_cached(SELECT_THREAD_SPEED_AT_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@at": at,
            },
            |row| row.get(0),
        )
        .optional()?;
    Ok(thread_speed)
}

/// The run of `session_id`'s latest row of its own at or before `at`, a stored instant, a helper's
/// rows aside: the run that held the session's turn then; `None` where that row has no run, or no
/// row is stored by then.
pub(super) fn read_run_at(
    reader: &Connection,
    session_id: SessionId,
    at: &str,
) -> Result<Option<RunId>, UsageRecordError> {
    let run_id = reader
        .prepare_cached(SELECT_RUN_AT_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@at": at,
            },
            |row| optional_text_column(row, 0, |text| RunId::new(&text)),
        )
        .optional()?;
    Ok(run_id.flatten())
}
