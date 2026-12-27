//! The usage record's quota windows: each window a provider pushed or an account's own limits read
//! answered becomes one `usage.rateLimit.updated` row under the machine's sentinel session.

use sidekicks_contracts::event::usage::{UsageRateLimitUpdatedPayload, UsageRateLimitWindowKey};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, PROVIDER_QUOTA_DEFAULT_LIMIT_ID, PROVIDER_QUOTA_LABEL_MAX_LEN,
    ProviderAccountId,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeSignedInt;
use sidekicks_contracts::wire::number::Number;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::port::usage_sink::{ProviderQuotaWindow, QuotaCoverage, QuotaReport};
use sidekicks_provider::run::delivery::{InboundDelivery, MachineScopedRow};
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::usage_record::reads::{
    StoredQuotaWindow, read_credential_generation, read_stored_windows,
};
use crate::usage_record::{UsageRecord, UsageRecordError};

impl UsageRecord {
    // Keep the launch generation across the dispatch queue. A complete account read also
    // refreshes the account timestamp, so identical whole sets need no additional rows.
    pub(super) async fn record_windows(
        &self,
        provider: ProviderId,
        provider_account_id: ProviderAccountId,
        report: QuotaReport,
    ) -> Result<(), UsageRecordError> {
        let QuotaReport {
            credential,
            coverage,
            windows,
        } = report;
        let complete = coverage.replaces_set();
        if windows.is_empty() && !complete {
            return Ok(());
        }
        let whole_set_scope = match coverage {
            QuotaCoverage::Scoped(kind) => {
                Some(BoundedText::new(kind.to_owned()).ok_or_else(|| {
                    UsageRecordError::QuotaWindowUnfit {
                        limit_id: kind.to_owned(),
                    }
                })?)
            }
            QuotaCoverage::PartialProbe | QuotaCoverage::Sparse | QuotaCoverage::Whole => None,
        };
        let whole_set = if complete {
            Some(whole_set_keys(&windows)?)
        } else {
            None
        };
        let read_account_id = provider_account_id.clone();
        let (credential_generation, stored) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let stored = if coverage == QuotaCoverage::Whole {
                    Some(read_stored_windows(reader, &read_account_id)?)
                } else {
                    None
                };
                Ok::<_, UsageRecordError>((
                    read_credential_generation(reader, read_account_id)?,
                    stored,
                ))
            })
            .await?;
        if !credential.matches(credential_generation) {
            return Ok(());
        }
        let mut rows = windows
            .into_iter()
            .map(|window| {
                quota_window_row(
                    window,
                    provider.clone(),
                    provider_account_id.clone(),
                    credential_generation,
                    whole_set.clone(),
                    whole_set_scope.clone(),
                    coverage == QuotaCoverage::PartialProbe,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        if stored.is_some_and(|stored| is_stored_set(&rows, &stored)) {
            return Ok(());
        }
        // A changed empty set needs its own event so a rebuild retires the same windows.
        if rows.is_empty() {
            rows.push(UsageRateLimitUpdatedPayload {
                provider,
                provider_account_id,
                credential_generation,
                whole_set,
                whole_set_scope,
                partial_probe: false,
                limit_id: None,
                window_mins: None,
                label: None,
                used_percent: None,
                resets_at: None,
            });
        }
        for row in rows {
            self.dispatch
                .dispatch(InboundDelivery::MachineEvent {
                    row: MachineScopedRow::UsageRateLimitUpdated(row),
                })
                .await?;
        }
        Ok(())
    }
}

// Every window of a complete read, by its limit and its length or label.
fn whole_set_keys(
    windows: &[ProviderQuotaWindow],
) -> Result<Vec<UsageRateLimitWindowKey>, UsageRecordError> {
    windows
        .iter()
        .map(|window| {
            let unfit = || UsageRecordError::QuotaWindowUnfit {
                limit_id: window.limit_id.clone(),
            };
            let (window_mins, label) = window_name(window)?;
            Ok(UsageRateLimitWindowKey {
                limit_id: Some(BoundedText::new(window.limit_id.clone()).ok_or_else(unfit)?),
                window_mins,
                label,
            })
        })
        .collect()
}

// What names `window` within its limit on the wire: its length, and its label where it has one.
// Fails when either does not fit the wire.
fn window_name(
    window: &ProviderQuotaWindow,
) -> Result<
    (
        Option<SafeSignedInt>,
        Option<FreeFormText<PROVIDER_QUOTA_LABEL_MAX_LEN>>,
    ),
    UsageRecordError,
> {
    let unfit = || UsageRecordError::QuotaWindowUnfit {
        limit_id: window.limit_id.clone(),
    };
    let window_mins = window
        .window_mins
        .map(|window_mins| SafeSignedInt::new(window_mins).ok_or_else(unfit))
        .transpose()?;
    let label = window
        .label
        .as_ref()
        .map(|label| FreeFormText::new(label.clone()).ok().ok_or_else(unfit))
        .transpose()?;
    Ok((window_mins, label))
}

// Whether `rows`, an account's whole set, are the stored windows as they stand: the same windows,
// each with the same share used, reset and generation.
fn is_stored_set(rows: &[UsageRateLimitUpdatedPayload], stored: &[StoredQuotaWindow]) -> bool {
    rows.len() == stored.len()
        && rows.iter().all(|row| {
            let limit_id = row
                .limit_id
                .as_ref()
                .map_or(PROVIDER_QUOTA_DEFAULT_LIMIT_ID, BoundedText::as_str);
            stored.iter().any(|window| {
                window.limit_id == limit_id
                    && window.window_mins == row.window_mins.map(SafeSignedInt::get)
                    && window.label.as_deref() == row.label.as_ref().map(FreeFormText::as_str)
                    && row
                        .used_percent
                        .is_some_and(|used| window.used_percent.to_bits() == used.get().to_bits())
                    && window.resets_at.as_deref()
                        == row.resets_at.as_ref().map(WireInstant::as_str)
                    && window.credential_generation == row.credential_generation
            })
        })
}

// One window's `usage.rateLimit.updated` row.
fn quota_window_row(
    window: ProviderQuotaWindow,
    provider: ProviderId,
    provider_account_id: ProviderAccountId,
    credential_generation: CredentialGeneration,
    whole_set: Option<Vec<UsageRateLimitWindowKey>>,
    whole_set_scope: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    partial_probe: bool,
) -> Result<UsageRateLimitUpdatedPayload, UsageRecordError> {
    let (window_mins, label) = window_name(&window)?;
    let ProviderQuotaWindow {
        limit_id,
        used_percent,
        resets_at,
        ..
    } = window;
    let unfit = || UsageRecordError::QuotaWindowUnfit {
        limit_id: limit_id.clone(),
    };
    let resets_at = match resets_at {
        Some(resets_at) => Some(WireInstant::from_timestamp(resets_at).ok_or_else(unfit)?),
        None => None,
    };
    Ok(UsageRateLimitUpdatedPayload {
        provider,
        provider_account_id,
        credential_generation,
        window_mins,
        label,
        used_percent: Some(Number::new(used_percent).ok_or_else(unfit)?),
        resets_at,
        limit_id: Some(BoundedText::new(limit_id.clone()).ok_or_else(unfit)?),
        whole_set,
        whole_set_scope,
        partial_probe,
    })
}
