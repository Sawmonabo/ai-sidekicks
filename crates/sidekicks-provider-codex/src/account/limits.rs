//! Codex's limits read of one account's home: `account/rateLimits/read` on the home's own service,
//! or on the transient service on that home, never on a service of another home. The read
//! answers its windows with the plan its reply named, the email and plan the home's account read
//! names, and the sign-in's last renewal from the home's `auth.json`, and keeps its reset credits
//! on the account's row. A read that answers no figures reads as a lost sign-in when the home's own
//! account read finds none signed in, or when it needed a renewal (an expired access token), the
//! usage server refused the sign-in, and the home's `auth.json` stayed unchanged, twice in a row; a
//! read the server never answered, as with no network, says nothing of the sign-in. A read in the
//! home of the account the switching service carries hands that service the home's tokens again
//! when the read left them renewed, and fails when that hand fails.

use std::path::Path;

use jiff::Timestamp;
use sidekicks_contracts::provider::account::label::plan_names_account;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccountId,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::sanitize_sign_in_failure_reason;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ObservedAccountIdentity, ProviderAccountFigures, ProviderObservation,
};
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_std::mutex_lock::lock;

use crate::account::auth_file::{CodexAuthFile, read_codex_auth_file};
use crate::account::{CodexAccountLegs, switch};
use crate::auth_status::{CODEX_ACCOUNT_READ_TIMEOUT, CodexAccountReading, read_codex_account};
use crate::rate_limits::{CodexRateLimitFiling, CodexRateLimitRead};
use crate::service::home::{CodexServiceHome, codex_account_home_kind};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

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
        refusal: Option<String>,
    },
}

/// Reads `provider_account_id`'s limits in `folders`' Codex home, whatever its sign-in: Codex
/// answers a sign-in it reads no limits for, an API key with no usage address among them, with a
/// refusal that reads out of scope. The sign-in reads as gone when the home's account read finds
/// none signed in, or on the second read in a row that needed a renewal, had the sign-in refused
/// by the usage server and left the home's `auth.json` unchanged. Fails when the account cannot be
/// read from the registry, the home's `auth.json` cannot be read, the service cannot start, the
/// read gets no answer, its reset credits cannot be kept, or the switching service carrying the
/// account refuses or never answers the renewed sign-in handed to it.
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
    let mode = registered.observed_auth_mode;
    let codex_home = folders.configuration_folder;
    let before = read_codex_auth_file(&codex_home)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let home = CodexServiceHome {
        codex_home: codex_home.clone(),
        kind: codex_account_home_kind(provider_account_id.clone(), mode),
    };
    let read = legs
        .registry
        .read_on_home(home, |service| async move {
            read_limits(&legs.rate_limits, &service).await
        })
        .await?;
    let (observation, reset_credits, refusal) = match read {
        LimitsRead::Read { read, account } if !read.windows.is_empty() => (
            ProviderObservation::Figures(ProviderAccountFigures {
                identity: name_account(read.plan, account),
                refreshed_at: read_refreshed_at(&codex_home).await?,
                windows: read.windows,
            }),
            Some(read.reset_credits_available),
            None,
        ),
        LimitsRead::Read { read, .. } => (
            ProviderObservation::Unanswered,
            Some(read.reset_credits_available),
            None,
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
    // The read may have renewed the sign-in, which the switching service then takes again. A
    // hand that fails fails the read, so the account's status says so; the token it did not take
    // still reads as renewed, so the next read hands it again.
    switch::hand_switching_service_again(legs, &provider_account_id, &codex_home).await?;
    match (&observation, refusal) {
        (ProviderObservation::Figures(_), _) => {
            lock(&legs.dead_renewals).remove(&provider_account_id);
            Ok(observation)
        }
        // Only a refusal of the sign-in the usage server answered judges the renewal; a read it
        // never answered leaves the count as it was.
        (ProviderObservation::RefusedInBand | ProviderObservation::Unanswered, Some(message)) => {
            judge_renewal(
                legs,
                &registered,
                &codex_home,
                before,
                observation,
                &message,
            )
            .await
        }
        (ProviderObservation::RefusedInBand | ProviderObservation::Unanswered, None)
        | (
            ProviderObservation::SignInRefusedBeforeAnswer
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
    let (email, account_plan) = match account {
        CodexAccountReading::SignedIn { email, plan, .. } => (email, plan),
        CodexAccountReading::SignedOut | CodexAccountReading::Unreadable => (None, None),
    };
    ObservedAccountIdentity {
        email: email.and_then(|email| FreeFormText::new(email).ok()),
        plan: plan
            .into_iter()
            .chain(account_plan)
            .filter_map(|plan| FreeFormText::new(plan).ok())
            .min_by_key(|plan| !plan_names_account(plan.as_str())),
        ..ObservedAccountIdentity::default()
    }
}

// When Codex last renewed the home's sign-in, from its `auth.json`; `None` where the file or its
// mark is absent.
async fn read_refreshed_at(codex_home: &Path) -> Result<Option<WireInstant>, DriverError> {
    let auth_file = read_codex_auth_file(codex_home)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    Ok(auth_file
        .and_then(|auth_file| auth_file.last_refresh)
        .and_then(WireInstant::from_timestamp))
}

// Counts a read that answered no figures as a dead renewal when the access token in `before` had
// expired and the home's `auth.json` is unchanged after it, answering a lost sign-in at the count's
// second. A file absent before or after, or changed, clears the count; a read that needed no
// renewal leaves it.
async fn judge_renewal(
    legs: &CodexAccountLegs,
    account: &RegisteredAccount,
    codex_home: &Path,
    before: Option<CodexAuthFile>,
    observation: ProviderObservation,
    message: &str,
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
    let after = read_codex_auth_file(codex_home)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let is_unchanged = after.is_some_and(|after| {
        after.last_refresh == before.last_refresh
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
        sign_in_gone(message)
    } else {
        observation
    })
}

// Keep the provider's explanation, never an HTTP response body or its request address.
fn sign_in_gone(message: &str) -> ProviderObservation {
    let text = message
        .split_once("; body=")
        .map_or(message, |(text, _)| text);
    ProviderObservation::SignInGone {
        reason: bound_provider_words(&sanitize_sign_in_failure_reason(
            text,
            PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN,
        )),
    }
}

// What Codex's refusal of a limits read carries where the usage server answered it by refusing
// the sign-in: Codex writes the server's status into the message, a read that never reached the
// server carrying no status at all.
const CODEX_SIGN_IN_REFUSED_STATUS: &str = "failed: 401 Unauthorized;";

// Codex's refusal of a limits read for a sign-in it reads no limits for, an API key among them,
// where its provider names no usage address, as `get_account_rate_limits_response` in
// `codex-rs/app-server/src/request_processors/account_processor.rs` words it at `rust-v0.175.0`.
// Matched on its words: its code is the invalid-request code its other refusals share, and it
// carries no reason. Reworded, it falls to the other refusals' path.
const CODEX_NO_LIMITS_SIGN_IN_REFUSAL: &str = "chatgpt authentication required to read rate limits";

// Reads the account's limits on `service`, started, through `rate_limits` and the account that
// answered them, which names it where that read succeeds. Codex's refusal for a sign-in it reads
// no limits for is out of scope; on any other refusal it reads the home's sign-in without a
// refresh: none signed in is a lost sign-in, one signed in a refused or throttled read, and an
// unreadable answer neither.
async fn read_limits(
    rate_limits: &CodexRateLimitFiling,
    service: &CodexService,
) -> Result<LimitsRead, DriverError> {
    match rate_limits.read_whole(service).await {
        Ok(read) => Ok(LimitsRead::Read {
            read,
            account: read_naming_account(service).await,
        }),
        Err(CodexError::ProviderRequest { message, .. })
            if message.contains(CODEX_NO_LIMITS_SIGN_IN_REFUSAL) =>
        {
            Ok(LimitsRead::Refused {
                observation: ProviderObservation::OutOfScope,
                refusal: None,
            })
        }
        Err(CodexError::ProviderRequest { message, .. }) => {
            let account =
                read_codex_account(&*service.connection()?, CODEX_ACCOUNT_READ_TIMEOUT).await?;
            Ok(LimitsRead::Refused {
                observation: match account {
                    CodexAccountReading::SignedOut => sign_in_gone(&message),
                    CodexAccountReading::SignedIn { .. } => ProviderObservation::RefusedInBand,
                    CodexAccountReading::Unreadable => ProviderObservation::Unanswered,
                },
                refusal: message
                    .contains(CODEX_SIGN_IN_REFUSED_STATUS)
                    .then_some(message),
            })
        }
        Err(error) => Err(error.into()),
    }
}

// The account `service` names after its limits answered; a read that fails names no one, so the
// figures it follows are kept.
async fn read_naming_account(service: &CodexService) -> CodexAccountReading {
    let reading =
        async { read_codex_account(&*service.connection()?, CODEX_ACCOUNT_READ_TIMEOUT).await }
            .await;
    reading.unwrap_or_else(|error| {
        tracing::debug!(
            error = &error as &(dyn std::error::Error + 'static),
            "a Codex limits read's account read failed, so it names no one"
        );
        CodexAccountReading::Unreadable
    })
}

#[cfg(test)]
mod tests;
