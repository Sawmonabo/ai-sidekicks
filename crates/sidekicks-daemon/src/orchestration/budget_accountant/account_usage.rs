//! The account view of committed spend. The per-turn projection retains charges across session
//! purges and includes work outside a session. No request is priced here.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Connection, named_params};
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountBillingTotal, ProviderAccountUsageGrouping, ProviderAccountUsageListRequest,
    ProviderAccountUsageListResponse, ProviderAccountUsageRow, ProviderAccountUsageScope,
    ProviderAccountUsageSummary,
};
use sidekicks_contracts::provider::account::record::{
    BillingMode, CREDENTIAL_GENERATION_MIN, ProviderAccountId,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::observer::window_store::query_usage_windows;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_safe_int_column, safe_int_column, text_column,
};

// A provider total already includes cached input and reasoning output. Where no total was
// reported the normalized input excludes cache reads and writes. Reasoning is part of output.
const READ_USAGE: &str = "
WITH turns AS (
    SELECT account_id, occurred_at, model_id, cost_usd_micros,
           COALESCE(total_tokens, COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0)
               + COALESCE(cache_read_tokens, 0) + COALESCE(cache_write_tokens, 0)) AS tokens
      FROM provider_account_usage_turns
     WHERE occurred_at >= @first AND occurred_at < @end
)
SELECT accounts.account_id, accounts.billing_mode, accounts.credential_generation,
       CASE @grouping WHEN 'day' THEN date(occurred_at, 'localtime')
                       WHEN 'model' THEN model_id END AS bucket,
       COUNT(occurred_at), COALESCE(SUM(tokens), 0), SUM(cost_usd_micros),
       COALESCE(SUM(tokens) FILTER (WHERE occurred_at >= @today), 0),
       COALESCE(SUM(tokens) FILTER (WHERE occurred_at >= @monday), 0),
       COALESCE(SUM(cost_usd_micros) FILTER (WHERE occurred_at >= @today), 0),
       COALESCE(SUM(cost_usd_micros) FILTER (WHERE occurred_at >= @monday), 0)
  FROM provider_accounts AS accounts
  LEFT JOIN turns USING (account_id)
 WHERE accounts.removal_intent = 0
   AND (@provider IS NULL OR accounts.provider = @provider)
   AND (@account IS NULL OR accounts.account_id = @account)
 GROUP BY accounts.account_id, bucket
 ORDER BY accounts.created_at, accounts.account_id";

#[derive(Debug, thiserror::Error)]
enum UsageReadError {
    #[error("the account is not registered")]
    Missing,
    #[error("the usage read could not borrow a connection")]
    Pool(#[from] DatabaseReadError),
    #[error("the stored account usage could not be read")]
    Query(#[from] rusqlite::Error),
    #[error("invalid usage bucket")]
    Bucket(#[from] serde_json::Error),
    #[error("a usage total exceeds the supported range")]
    Overflow,
    #[error("the usage interval is outside the supported calendar")]
    Calendar,
    #[error("the account usage day could not be determined")]
    Clock(#[from] jiff::Error),
}

impl From<UsageReadError> for HandlerError {
    fn from(error: UsageReadError) -> Self {
        match error {
            UsageReadError::Missing => ProviderAccountRegistryError::NotFound.into(),
            UsageReadError::Pool(_)
            | UsageReadError::Query(_)
            | UsageReadError::Bucket(_)
            | UsageReadError::Overflow
            | UsageReadError::Calendar
            | UsageReadError::Clock(_) => Self::Internal(Box::new(error)),
        }
    }
}

/// Returns usage and the tightest current window in one database snapshot. The account scope
/// refuses a removed account even when there are no usage rows.
pub(crate) async fn read_account_usage(
    pool: &DatabaseReadPool,
    request: ProviderAccountUsageListRequest,
) -> Result<ProviderAccountUsageListResponse, HandlerError> {
    pool.read(ReadLength::Long, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        let reply = read_summary(&snapshot, &request)?;
        snapshot.commit()?;
        Ok::<_, UsageReadError>(reply)
    })
    .await
    .map_err(Into::into)
}

fn read_summary(
    reader: &Connection,
    request: &ProviderAccountUsageListRequest,
) -> Result<ProviderAccountUsageListResponse, UsageReadError> {
    let (account, provider) = match &request.scope {
        ProviderAccountUsageScope::Account(scope) => (Some(&scope.account_id), None),
        ProviderAccountUsageScope::Provider(scope) => (None, Some(&scope.provider)),
    };
    let now = jiff::Zoned::now();
    let today = now.start_of_day()?;
    let monday =
        today.checked_sub(jiff::Span::new().days(today.weekday().to_monday_zero_offset()))?;
    let grouping = match request.group_by {
        Some(ProviderAccountUsageGrouping::Day) => Some("day"),
        Some(ProviderAccountUsageGrouping::Model) => Some("model"),
        None => None,
    };
    let first = request
        .from
        .as_ref()
        .map(boundary)
        .transpose()?
        .unwrap_or_default();
    let end = match &request.to {
        Some(end) => boundary(end)?,
        // Include every turn already committed in the current millisecond.
        None => stored_time(
            now.timestamp()
                .checked_add(jiff::SignedDuration::from_millis(1))?,
        )?,
    };
    let mut statement = reader.prepare(READ_USAGE)?;
    let mut rows = statement.query(named_params! {
        "@account": account.map(ProviderAccountId::as_str),
        "@provider": provider.map(ProviderId::as_str),
        "@grouping": grouping,
        "@first": first,
        "@end": end,
        "@today": stored_time(today.timestamp())?,
        "@monday": stored_time(monday.timestamp())?,
    })?;
    let mut summary = ProviderAccountUsageListResponse {
        accounts: Vec::new(),
        cost_usd_micros: UsdMicros(SafeInt::ZERO),
        by_billing_mode: Vec::new(),
        today_tokens: SafeInt::ZERO,
        today_cost_usd_micros: UsdMicros(SafeInt::ZERO),
        tightest: None,
        rows: Vec::new(),
    };
    let mut generations = HashMap::new();
    let mut grouped = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let id: ProviderAccountId = text_column(row, 0, closed_word)?;
        let mode: BillingMode = text_column(row, 1, closed_word)?;
        if summary
            .accounts
            .last()
            .is_none_or(|account| account.account_id != id)
        {
            generations.insert(
                id.clone(),
                safe_int_column::<CREDENTIAL_GENERATION_MIN>(row, 2)?,
            );
            summary.accounts.push(ProviderAccountUsageSummary {
                account_id: id,
                billing_mode: mode,
                cost_usd_micros: UsdMicros(SafeInt::ZERO),
                tokens: SafeInt::ZERO,
                today_tokens: SafeInt::ZERO,
                today_cost_usd_micros: UsdMicros(SafeInt::ZERO),
                this_week_tokens: SafeInt::ZERO,
                this_week_cost_usd_micros: UsdMicros(SafeInt::ZERO),
            });
        }
        let current = summary.accounts.last_mut().expect("the row has an account");
        let cost = optional_safe_int_column::<0>(row, 6)?;
        let tokens = safe_int_column(row, 5)?;
        let today_tokens = safe_int_column(row, 7)?;
        let today_cost = safe_int_column(row, 9)?;
        add(&mut current.tokens, tokens)?;
        add(&mut current.today_tokens, today_tokens)?;
        add(&mut current.today_cost_usd_micros.0, today_cost)?;
        add(
            &mut current.this_week_cost_usd_micros.0,
            safe_int_column(row, 10)?,
        )?;
        add(&mut current.this_week_tokens, safe_int_column(row, 8)?)?;
        add(&mut summary.today_tokens, today_tokens)?;
        add(&mut summary.today_cost_usd_micros.0, today_cost)?;
        if let Some(cost) = cost {
            add(&mut current.cost_usd_micros.0, cost)?;
            add(&mut summary.cost_usd_micros.0, cost)?;
        }
        if row.get::<_, i64>(4)? == 0 {
            continue;
        }
        let bucket = row.get::<_, Option<String>>(3)?;
        let group = grouped.entry(bucket).or_insert_with(empty_row);
        add(&mut group.tokens, tokens)?;
        if let Some(cost) = cost {
            let figure = group
                .cost_usd_micros
                .get_or_insert(UsdMicros(SafeInt::ZERO));
            add(&mut figure.0, cost)?;
        }
    }
    if account.is_some() && summary.accounts.is_empty() {
        return Err(UsageReadError::Missing);
    }
    for account in &summary.accounts {
        if let Some(total) = summary
            .by_billing_mode
            .iter_mut()
            .find(|total| total.billing_mode == account.billing_mode)
        {
            add(&mut total.cost_usd_micros.0, account.cost_usd_micros.0)?;
        } else {
            summary.by_billing_mode.push(ProviderAccountBillingTotal {
                billing_mode: account.billing_mode,
                cost_usd_micros: account.cost_usd_micros,
            });
        }
    }
    for (bucket, mut row) in grouped {
        match request.group_by {
            Some(ProviderAccountUsageGrouping::Day) => {
                row.day = bucket.map(closed_word).transpose()?;
            }
            Some(ProviderAccountUsageGrouping::Model) => {
                row.model = bucket.map(closed_word).transpose()?;
            }
            None => {}
        }
        summary.rows.push(row);
    }
    if request.group_by.is_none() && summary.rows.is_empty() {
        summary.rows.push(ProviderAccountUsageRow {
            cost_usd_micros: Some(UsdMicros(SafeInt::ZERO)),
            ..empty_row()
        });
    }
    summary.tightest = query_usage_windows(reader, provider, account)?
        .into_iter()
        .filter(|window| {
            generations
                .get(&window.account_id)
                .is_some_and(|generation| {
                    generation.get() == window.observed_credential_generation.get()
                })
                && window.resets_at.as_ref().is_none_or(|reset| {
                    reset.timestamp().is_some_and(|time| time > now.timestamp())
                })
        })
        .max_by(|left, right| left.used_percent.get().total_cmp(&right.used_percent.get()));
    Ok(summary)
}

fn empty_row() -> ProviderAccountUsageRow {
    ProviderAccountUsageRow {
        day: None,
        model: None,
        tokens: SafeInt::ZERO,
        cost_usd_micros: None,
    }
}

fn add(total: &mut SafeInt<0>, part: SafeInt<0>) -> Result<(), UsageReadError> {
    *total = SafeInt::new(total.get() + part.get()).ok_or(UsageReadError::Overflow)?;
    Ok(())
}

// Stored instants have millisecond resolution. Both inclusive and exclusive bounds round up.
fn boundary(instant: &WireInstant) -> Result<String, UsageReadError> {
    let timestamp = instant.timestamp().ok_or(UsageReadError::Calendar)?;
    let rounded = timestamp.round(
        jiff::TimestampRound::new()
            .smallest(jiff::Unit::Millisecond)
            .mode(jiff::RoundMode::Ceil),
    )?;
    stored_time(rounded)
}

fn stored_time(timestamp: jiff::Timestamp) -> Result<String, UsageReadError> {
    WireInstant::from_timestamp(timestamp)
        .map(|instant| instant.as_str().to_owned())
        .ok_or(UsageReadError::Calendar)
}
