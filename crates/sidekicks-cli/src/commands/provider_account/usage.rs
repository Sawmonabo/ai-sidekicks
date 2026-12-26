//! Quota comes from stored observations. Spend and billing totals come from one ledger read.

use std::fmt::Write as _;

use anyhow::Context as _;
use sidekicks_contracts::provider::account::methods::{
    AccountUsageScope, ProviderAccountList, ProviderAccountUsageGrouping, ProviderAccountUsageList,
    ProviderAccountUsageListRequest, ProviderAccountUsageScope, ProviderUsageScope,
};
use sidekicks_contracts::provider::account::record::{
    ProviderAccount, ProviderAccountId, ProviderAccountListRequest,
};
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::number::LocalNumberFormat;

use super::registration::billing;
use super::{CommandClient, Target};
use crate::commands::one_line;
use crate::local::LocalClock;

/// The account selector scopes readiness only. Keep sibling accounts out of both outputs.
/// Fail if the selected account disappeared during the read or the clock is unavailable.
pub(super) async fn quota(
    client: &CommandClient<'_>,
    account_id: &ProviderAccountId,
) -> anyhow::Result<String> {
    let request = ProviderAccountListRequest {
        account_id: Some(account_id.clone()),
        provider: None,
    };
    let mut result = client.call::<ProviderAccountList>(&request).await?;
    result
        .accounts
        .retain(|account| account.account_id() == account_id);
    result
        .usage_windows
        .retain(|window| &window.account_id == account_id);
    let account = result
        .accounts
        .first()
        .context("Account removed while reading quota")?;
    let generation = match account {
        ProviderAccount::Observed(row) => row.credential_generation,
        ProviderAccount::Undecided(row) => row.credential_generation,
    };
    client.render(&result, |result| {
        if result.usage_windows.is_empty() {
            return Ok("No quota readings".into());
        }
        let clock = LocalClock::read()?;
        let now = jiff::Timestamp::now();
        let mut lines = Vec::new();
        for window in &result.usage_windows {
            let mut parts = vec![one_line(window.limit_id.as_str())];
            if let Some(label) = &window.label {
                parts.push(one_line(label.as_str()));
            }
            if let Some(minutes) = window.window_mins {
                parts.push(format!("{} min", minutes.get()));
            }
            parts.push(format!("{}% used", window.used_percent.get()));
            parts.push(format!("Read {}", clock.date_and_time(&window.observed_at)));
            if let Some(at) = &window.resets_at {
                let reset = if at.timestamp().is_some_and(|time| time <= now) {
                    "Reset"
                } else {
                    "Resets"
                };
                parts.push(format!("{reset} {}", clock.date_and_time(at)));
            }
            if window.observed_credential_generation != generation {
                parts.push("Stale".into());
            }
            lines.push(parts.join(" · "));
        }
        Ok(lines.join("\n"))
    })
}

/// Report committed amounts exactly. A group without a priced request is unpriced, even
/// when its tokens are known. Propagate failures of the selected scope or interval.
pub(super) async fn spend(
    client: &CommandClient<'_>,
    target: &Target,
    from: Option<WireInstant>,
    to: Option<WireInstant>,
    group_by: Option<ProviderAccountUsageGrouping>,
) -> anyhow::Result<String> {
    let scope = match &target.account_id {
        Some(account_id) => ProviderAccountUsageScope::Account(AccountUsageScope {
            account_id: account_id.clone(),
        }),
        None => ProviderAccountUsageScope::Provider(ProviderUsageScope {
            provider: target
                .provider
                .clone()
                .expect("the target requires one selector"),
        }),
    };
    let request = ProviderAccountUsageListRequest {
        scope,
        from,
        to,
        group_by,
    };
    let result = client.call::<ProviderAccountUsageList>(&request).await?;
    client.render(&result, |result| {
        let numbers = LocalNumberFormat::read();
        let mut text = String::new();
        for account in &result.accounts {
            writeln!(
                text,
                "{} · {} · {} tokens · {}",
                one_line(account.account_id.as_str()),
                billing(account.billing_mode),
                numbers.count(account.tokens.get()),
                cost(account.cost_usd_micros)
            )?;
        }
        for row in &result.rows {
            let group = match group_by {
                Some(ProviderAccountUsageGrouping::Day) => row
                    .day
                    .as_ref()
                    .map_or("Unknown day", |day| day.as_str())
                    .to_owned(),
                Some(ProviderAccountUsageGrouping::Model) => row
                    .model
                    .as_ref()
                    .map_or_else(|| "Unknown model".into(), |model| one_line(model.as_str())),
                None => {
                    if row.cost_usd_micros.is_none() {
                        writeln!(text, "No priced requests")?;
                    }
                    continue;
                }
            };
            let amount = row.cost_usd_micros.map_or_else(|| "Unpriced".into(), cost);
            writeln!(
                text,
                "{group} · {} tokens · {amount}",
                numbers.count(row.tokens.get())
            )?;
        }
        if result.by_billing_mode.len() > 1 {
            for total in &result.by_billing_mode {
                writeln!(
                    text,
                    "{} · {}",
                    billing(total.billing_mode),
                    cost(total.cost_usd_micros)
                )?;
            }
        }
        write!(text, "Total committed · {}", cost(result.cost_usd_micros))?;
        Ok(text)
    })
}

fn cost(amount: UsdMicros) -> String {
    let micros = amount.0.get();
    format!("${}.{:06}", micros / 1_000_000, micros % 1_000_000)
}
