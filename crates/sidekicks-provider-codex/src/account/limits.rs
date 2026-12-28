//! Read `account/rateLimits/read` on the selected home's own or transient service.
//! Codex reports the windows, reset credits and account identity. Only a file-backed login
//! supplies renewal details or hands renewed tokens to the switching service.

use jiff::Timestamp;
use sidekicks_contracts::provider::account::label::plan_names_account;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountId, ProviderAccountUsageWindow, ProviderAuthMode,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ObservedAccountIdentity, ProviderAccountFigures, ProviderObservation, QuotaPeriod,
};
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::port::usage_sink::QuotaCoverage;
use sidekicks_std::mutex_lock::lock;

use crate::account::auth_file::{CodexAuthFile, read_codex_auth_file};
use crate::account::{CodexAccountLegs, switch};
use crate::auth_status::{
    CODEX_ACCOUNT_READ_TIMEOUT, CodexAccountReading, read_codex_account_state, read_codex_auth_mode,
};
use crate::rate_limits::CodexRateLimitRead;
use crate::rate_limits::reading::{THROTTLED, UNAUTHORIZED};
use crate::service::home::{CodexHomeKind, CodexServiceHome, codex_account_home_kind};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::usage_limit_signal::CODEX_DEFAULT_LIMIT_ID;

/// Dead renewals in a row that read as a lost sign-in.
const DEAD_RENEWALS_FOR_SIGN_IN_GONE: u8 = 2;

// What the read on the home's service answered: its reply with the home's account read, or Codex's
// refusal as judged by that read, and whether the usage server answered it by refusing the
// sign-in.
enum LimitsRead {
    Read {
        read: CodexRateLimitRead,
        account: CodexAccountReading,
    },
    Refused {
        observation: ProviderObservation,
        refusal: bool,
    },
}

/// Reads the registered account's limits and checks its sign-in on a refusal.
/// Fails on registry, credential, service, reset credit storage or renewed login errors.
pub(super) async fn observe_codex_limits(
    legs: &CodexAccountLegs,
    provider_account_id: ProviderAccountId,
    folders: ProviderAccountFolders,
) -> Result<ProviderObservation, DriverError> {
    // An API-key account's read runs on its own kind of home, whose service is handed the key.
    let registered = legs
        .accounts()?
        .read(provider_account_id.clone())
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let home = CodexServiceHome {
        codex_home: folders.configuration_folder.clone(),
        kind: codex_account_home_kind(provider_account_id.clone(), registered.observed_auth_mode),
    };
    // A pasted key lives in memory. Any auth.json on that home belongs to another login.
    let token_home = matches!(home.kind, CodexHomeKind::Account(_)).then_some(&folders);
    let before = read_renewal(token_home).await?;
    let workspace = before.as_ref().and_then(|home| home.workspace.as_deref());
    // A managed subscription's workspace is stable across provider-side label changes.
    // A different workspace must come through sign-in before it can supply this slot's usage.
    let expected = token_home
        .and(registered.signed_in_at.as_ref())
        .and(registered.observed_identity.org_id.as_ref())
        .map(FreeFormText::as_str);
    if expected
        .zip(workspace)
        .is_some_and(|(expected, actual)| expected != actual)
    {
        return Ok(ProviderObservation::Unanswered);
    }
    let workspace = workspace.or(expected);
    let read = {
        let held = legs
            .registry
            .hold_credential_service(home, &folders)
            .await?;
        let selected = &held;
        let account = &registered;
        selected
            .access(|service| async move {
                let limits = legs
                    .rate_limits
                    .read_whole(&service, account, workspace)
                    .await;
                // A second account request must still use the selected home.
                selected.verify().await?;
                finish_limits_read(limits, &service).await
            })
            .await?
    };
    if let LimitsRead::Read {
        account: CodexAccountReading::SignedIn {
            kind, email, scope, ..
        },
        ..
    } = &read
    {
        let mode = read_codex_auth_mode(kind);
        let mode_changed = registered.observed_auth_mode.is_some_and(|expected| {
            expected != ProviderAuthMode::Unknown
                && mode != ProviderAuthMode::Unknown
                && expected != mode
        });
        let user_changed = token_home
            .and(registered.signed_in_at.as_ref())
            .and(registered.observed_identity.email.as_ref())
            .zip(email.as_deref())
            .is_some_and(|(expected, actual)| !expected.as_str().eq_ignore_ascii_case(actual));
        if mode_changed
            || user_changed
            || workspace
                .zip(scope.account.as_deref())
                .is_some_and(|(expected, actual)| expected != actual)
        {
            return Ok(ProviderObservation::Unanswered);
        }
    }
    let (observation, reset_credits, refusal) = match read {
        LimitsRead::Read { read, account } if !read.windows.is_empty() => (
            ProviderObservation::Figures(ProviderAccountFigures {
                identity: name_account(read.plan, account),
                refreshed_at: read_renewal(token_home)
                    .await?
                    .and_then(|file| file.last_refresh)
                    .and_then(WireInstant::from_timestamp),
                windows: read.windows,
                coverage: QuotaCoverage::default(),
            }),
            Some(read.reset_credits.map(|summary| summary.available_count)),
            false,
        ),
        LimitsRead::Read { read, .. } => (
            ProviderObservation::Unanswered,
            Some(read.reset_credits.map(|summary| summary.available_count)),
            false,
        ),
        LimitsRead::Refused {
            observation,
            refusal,
        } => (observation, None, refusal),
    };
    if let Some(reset_credits) = reset_credits {
        legs.accounts()?
            .record_reset_credits(&registered, reset_credits)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
    }
    let Some(token_home) = token_home else {
        return Ok(observation);
    };
    // The read may have renewed the sign-in, which the switching service then takes again. A
    // hand that fails fails the read, so the account's status says so; the token it did not take
    // still reads as renewed, so the next read hands it again.
    if let Err(error) =
        switch::hand_switching_service_again(legs, &provider_account_id, token_home).await
    {
        if !matches!(observation, ProviderObservation::Throttled { .. }) {
            return Err(error);
        }
        // Keep the usage operation's own throttle even if the secondary hand failed.
        tracing::debug!("Codex could not update the switching service after throttling usage");
    }
    match (&observation, refusal) {
        (ProviderObservation::Figures(_), _) => {
            lock(&legs.dead_renewals).remove(&provider_account_id);
            Ok(observation)
        }
        // Only a refusal of the sign-in the usage server answered judges the renewal; a read it
        // never answered leaves the count as it was.
        (ProviderObservation::Unanswered, true) => {
            judge_renewal(legs, &registered, token_home, before, observation).await
        }
        (ProviderObservation::Unanswered, false)
        | (
            ProviderObservation::SignInRefusedBeforeAnswer
            | ProviderObservation::Throttled { .. }
            | ProviderObservation::SignInGone { .. }
            | ProviderObservation::OutOfScope,
            _,
        ) => Ok(observation),
    }
}

/// Keeps the account's email and plan when they fit the identity fields.
/// Prefer the first named plan, limits first. An explicit unknown still
/// replaces a stale plan when neither read can name a better one.
pub(super) fn name_account(
    plan: Option<String>,
    account: CodexAccountReading,
) -> ObservedAccountIdentity {
    let (email, account_plan, workspace, workspace_name) = match account {
        CodexAccountReading::SignedIn {
            email,
            plan,
            scope,
            workspace_name,
            ..
        } => (email, plan, scope.account, workspace_name),
        CodexAccountReading::SignedOut | CodexAccountReading::Unreadable => {
            (None, None, None, None)
        }
    };
    ObservedAccountIdentity {
        email: email.and_then(|email| FreeFormText::new(email).ok()),
        plan: plan
            .into_iter()
            .chain(account_plan)
            .filter_map(|plan| FreeFormText::new(plan).ok())
            .min_by_key(|plan| !plan_names_account(plan.as_str())),
        org_id: workspace.and_then(|id| FreeFormText::new(id).ok()),
        org_name: workspace_name.and_then(|name| FreeFormText::new(name).ok()),
    }
}

/// An additional limit can name its model by alias. Without a label an
/// unrecognized key proves neither pressure on this model nor a safe recovery.
pub(crate) fn applies_to_model(limit_id: &str, label: Option<&str>, model: &str) -> Option<bool> {
    if limit_id == CODEX_DEFAULT_LIMIT_ID || limit_id == model {
        Some(true)
    } else {
        label.map(|alias| alias == model)
    }
}

/// A refusal with an ambiguous scope stays in force.
pub(crate) fn quota_applies(limit_id: &str, label: Option<&str>, model: &str) -> bool {
    applies_to_model(limit_id, label, model).unwrap_or(true)
}

/// Only a matching, recognized period establishes pressure on this model.
pub(super) fn quota_period(
    window: &ProviderAccountUsageWindow,
    model: &str,
) -> Option<QuotaPeriod> {
    if !applies_to_model(
        window.limit_id.as_str(),
        window.label.as_ref().map(FreeFormText::as_str),
        model,
    )? {
        return None;
    }
    rolling_period(window.window_mins?.get())
}

/// Only periods supported by the account window reader can establish a rolling limit.
pub(crate) fn rolling_period(minutes: u64) -> Option<QuotaPeriod> {
    match minutes {
        300 => Some(QuotaPeriod::Short),
        10_080 => Some(QuotaPeriod::Weekly),
        _ => None,
    }
}

async fn read_renewal(
    token_home: Option<&ProviderAccountFolders>,
) -> Result<Option<CodexAuthFile>, DriverError> {
    let Some(folders) = token_home else {
        return Ok(None);
    };
    read_codex_auth_file(folders)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))
}

// Counts a read that answered no figures as a dead renewal when the access token in `before` had
// expired and the home's `auth.json` is unchanged after it, answering a lost sign-in at the count's
// second. A file absent before or after, or changed, clears the count; a read that needed no
// renewal leaves it.
async fn judge_renewal(
    legs: &CodexAccountLegs,
    account: &RegisteredAccount,
    folders: &ProviderAccountFolders,
    before: Option<CodexAuthFile>,
    observation: ProviderObservation,
) -> Result<ProviderObservation, DriverError> {
    let Some(before) = before else {
        lock(&legs.dead_renewals).remove(&account.account_id);
        return Ok(observation);
    };
    let needed_renewal = before
        .access_token_expiry
        .is_some_and(|expiry| expiry <= Timestamp::now());
    if !needed_renewal {
        return Ok(observation);
    }
    let after = read_renewal(Some(folders)).await?;
    let is_unchanged = after.is_some_and(|after| {
        after.workspace == before.workspace
            && after.last_refresh == before.last_refresh
            && after.access_token_expiry == before.access_token_expiry
    });
    let mut dead_renewals = lock(&legs.dead_renewals);
    if !is_unchanged {
        dead_renewals.remove(&account.account_id);
        return Ok(observation);
    }
    let (generation, count) = dead_renewals
        .entry(account.account_id.clone())
        .or_insert((account.credential_generation, 0));
    if *generation != account.credential_generation {
        *generation = account.credential_generation;
        *count = 0;
    }
    *count = count.saturating_add(1);
    Ok(if *count >= DEAD_RENEWALS_FOR_SIGN_IN_GONE {
        ProviderObservation::SignInGone {
            reason: bound_provider_words(UNAUTHORIZED),
        }
    } else {
        observation
    })
}

// A follow-up account read may itself fail on an expired credential. It must
// never erase an actual usage refusal or turn that refusal into a throttle.
async fn finish_limits_read(
    limits: Result<CodexRateLimitRead, CodexError>,
    service: &CodexService,
) -> Result<LimitsRead, DriverError> {
    let result = match limits {
        Err(CodexError::ProviderRequest { message, .. }) if message == THROTTLED => {
            return Ok(LimitsRead::Refused {
                observation: ProviderObservation::Throttled { retry_after: None },
                refusal: false,
            });
        }
        Err(CodexError::ProviderRequest { message, .. }) => Err(message == UNAUTHORIZED),
        Err(error) => return Err(error.into()),
        Ok(read) => Ok(read),
    };
    let (account, requires_auth) = async {
        read_codex_account_state(&*service.connection()?, CODEX_ACCOUNT_READ_TIMEOUT).await
    }
    .await
    .unwrap_or_else(|_| {
        tracing::debug!("Codex did not name the account for this usage reading");
        (CodexAccountReading::Unreadable, None)
    });
    if matches!(account, CodexAccountReading::SignedOut) && requires_auth == Some(true) {
        return Ok(LimitsRead::Refused {
            observation: ProviderObservation::SignInGone {
                reason: if matches!(result, Err(true)) {
                    bound_provider_words(UNAUTHORIZED)
                } else {
                    None
                },
            },
            refusal: false,
        });
    }
    Ok(match result {
        Ok(read) => LimitsRead::Read { read, account },
        Err(refusal) => LimitsRead::Refused {
            observation: match account {
                CodexAccountReading::SignedIn { kind, .. }
                    if read_codex_auth_mode(&kind) == ProviderAuthMode::ApiKey =>
                {
                    ProviderObservation::OutOfScope
                }
                CodexAccountReading::SignedIn { .. }
                | CodexAccountReading::SignedOut
                | CodexAccountReading::Unreadable => ProviderObservation::Unanswered,
            },
            refusal,
        },
    })
}

#[cfg(test)]
mod tests;
