//! The service owns credential checks, names, current account selection and session moves.

use std::fmt::Write as _;
use std::io::Write;

use sidekicks_contracts::provider::account::label::account_label;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountCurrentUpdate, ProviderAccountCurrentUpdateRequest, ProviderAccountDelete,
    ProviderAccountDeleteRequest, ProviderAccountList, ProviderAccountProbe,
    ProviderAccountProbeOutcome, ProviderAccountProbeRequest, ProviderAccountRegister,
    ProviderAccountUpdate, ProviderAccountUpdateRequest,
};
use sidekicks_contracts::provider::account::record::{
    BillingMode, DisplayLabel, ObservedHealthState, ProviderAccount, ProviderAccountHealthState,
    ProviderAccountId, ProviderAccountListRequest,
};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_NON_INTERACTIVE_TOKEN_MAX_LEN, ProviderAccountRegisterRequest, SignInRegistration,
    TokenRegistration, TokenResupply,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{ProviderList, ProviderListRequest};

use super::{CommandClient, Registration, credential};
use crate::commands::one_line;
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::local::LocalClock;

/// Read cached provider names for human labels only. Fail on either service read.
pub(super) async fn list(
    client: &CommandClient<'_>,
    provider: Option<ProviderId>,
) -> anyhow::Result<String> {
    let request = ProviderAccountListRequest {
        provider,
        account_id: None,
    };
    let result = client.call::<ProviderAccountList>(&request).await?;
    let mut sections = Vec::new();
    if !client.json && !result.accounts.is_empty() {
        sections = client
            .call::<ProviderList>(&ProviderListRequest::default())
            .await?
            .providers;
    }
    client.render(&result, |result| {
        if result.accounts.is_empty() {
            return Ok("No provider accounts".into());
        }
        let mut lines = Vec::new();
        for account in &result.accounts {
            let (provider, mode, state) = match account {
                ProviderAccount::Observed(row) => {
                    let state = match row.health_state {
                        ObservedHealthState::Authenticated => {
                            ProviderAccountHealthState::Authenticated
                        }
                        ObservedHealthState::ReauthRequired => {
                            ProviderAccountHealthState::ReauthRequired
                        }
                        ObservedHealthState::HomeMissing => ProviderAccountHealthState::HomeMissing,
                    };
                    (&row.provider, row.billing_mode, state)
                }
                ProviderAccount::Undecided(row) => (
                    &row.provider,
                    row.billing_mode,
                    ProviderAccountHealthState::Indeterminate,
                ),
            };
            let mut parts = vec![
                provider.to_string(),
                one_line(account.account_id().as_str()),
            ];
            let (name, words) = sections
                .iter()
                .find(|section| section.provider == *provider)
                .map_or((provider.as_str(), &[][..]), |section| {
                    (section.name.as_str(), section.plan_words.as_slice())
                });
            if let Some(label) = account_label(&account.label_fields(), name, words) {
                parts.push(one_line(&label));
            }
            if account.is_default() {
                parts.push("Current".into());
            }
            parts.push(health(state).into());
            parts.push(billing(mode).into());
            lines.push(parts.join(" · "));
        }
        Ok(lines.join("\n"))
    })
}

/// Register once. Only token supply reads a credential and the result never contains one.
pub(super) async fn register(
    client: &CommandClient<'_>,
    args: &Registration,
    prompt: &mut impl Write,
) -> anyhow::Result<String> {
    let provider = args.provider.clone();
    let billing_mode = args.billing;
    let make_default = args.make_default.then_some(true);
    let request = if args.token {
        let non_interactive_token = credential::read(
            "token or API key",
            PROVIDER_NON_INTERACTIVE_TOKEN_MAX_LEN,
            prompt,
            client.cancel,
        )
        .await?;
        if let Some(account_id) = &args.replace {
            ProviderAccountRegisterRequest::Resupply(TokenResupply {
                provider,
                billing_mode,
                make_default,
                non_interactive_token,
                account_id: account_id.clone(),
                display_label: args.name.clone(),
            })
        } else {
            ProviderAccountRegisterRequest::Token(TokenRegistration {
                provider,
                billing_mode,
                make_default,
                non_interactive_token,
                display_label: args.name.clone().expect("a new token requires a name"),
                account_id: None,
            })
        }
    } else {
        ProviderAccountRegisterRequest::SignIn(SignInRegistration {
            provider,
            billing_mode,
            make_default,
            display_label: None,
            account_id: None,
            non_interactive_token: None,
        })
    };
    let result = client.call::<ProviderAccountRegister>(&request).await?;
    client.render(&result, |result| {
        let action = if args.replace.is_some() {
            "Credential replaced"
        } else {
            "Registered"
        };
        let current = if result.account.is_default() {
            " · Current"
        } else {
            ""
        };
        Ok(format!(
            "{action} · {}{current}",
            one_line(result.account.account_id().as_str())
        ))
    })
}

/// Change only supplied settings. The registry refuses a rename of a provider-named account.
pub(super) async fn correct(
    client: &CommandClient<'_>,
    account_id: &ProviderAccountId,
    billing_mode: Option<BillingMode>,
    display_label: Option<DisplayLabel>,
) -> anyhow::Result<String> {
    let request = ProviderAccountUpdateRequest {
        account_id: account_id.clone(),
        billing_mode,
        display_label,
    };
    let result = client.call::<ProviderAccountUpdate>(&request).await?;
    client.render(&result, |result| {
        Ok(format!(
            "Updated · {}",
            one_line(result.account.account_id().as_str())
        ))
    })
}

/// Remove the selected registration only on confirmation. Fail on a prompt or service error.
pub(super) async fn remove(
    client: &CommandClient<'_>,
    account_id: &ProviderAccountId,
    confirmation: &ConfirmationArgs,
    prompt: &mut impl Write,
) -> anyhow::Result<Option<String>> {
    let question = format!(
        "Remove provider account {} and its saved sign-in from this computer?",
        one_line(account_id.as_str()),
    );
    if !confirm(&question, confirmation, prompt, client.cancel).await? {
        return Ok(None);
    }
    let request = ProviderAccountDeleteRequest {
        account_id: account_id.clone(),
    };
    let result = client.call::<ProviderAccountDelete>(&request).await?;
    client
        .render(&result, |result| {
            Ok(format!(
                "Removed · {}",
                one_line(result.account_id.as_str())
            ))
        })
        .map(Some)
}

/// Report the sessions the service is moving without claiming they already moved.
pub(super) async fn switch(
    client: &CommandClient<'_>,
    account_id: &ProviderAccountId,
) -> anyhow::Result<String> {
    let request = ProviderAccountCurrentUpdateRequest {
        account_id: account_id.clone(),
    };
    let result = client
        .call::<ProviderAccountCurrentUpdate>(&request)
        .await?;
    client.render(&result, |result| {
        let mut line = format!(
            "Current · {}",
            one_line(result.account.account_id().as_str())
        );
        for moving in &result.moving_sessions {
            write!(line, "\nMoving session · {}", moving.session_id)?;
        }
        Ok(line)
    })
}

/// Distinguish fresh results from stored health when the provider could not answer.
pub(super) async fn probe(
    client: &CommandClient<'_>,
    account_id: &ProviderAccountId,
) -> anyhow::Result<String> {
    let request = ProviderAccountProbeRequest {
        account_id: account_id.clone(),
    };
    let result = client.call::<ProviderAccountProbe>(&request).await?;
    client.render(&result, |result| {
        let state = health(result.health_state);
        let status = match result.outcome {
            ProviderAccountProbeOutcome::Checked => state.to_owned(),
            ProviderAccountProbeOutcome::Busy => format!("Account busy · Last status · {state}"),
            ProviderAccountProbeOutcome::Held => format!("Checks paused · Last status · {state}"),
            ProviderAccountProbeOutcome::Unanswered => format!("No reply · Last status · {state}"),
            ProviderAccountProbeOutcome::Unavailable => {
                format!("Quota unavailable · Last status · {state}")
            }
        };
        let mut line = format!("{} · {status}", one_line(result.account_id.as_str()));
        if let Some(until) = &result.held_until {
            write!(
                line,
                " · Try again {}",
                LocalClock::read()?.date_and_time(until)
            )?;
        }
        Ok(line)
    })
}

fn health(state: ProviderAccountHealthState) -> &'static str {
    match state {
        ProviderAccountHealthState::Authenticated => "Signed in",
        ProviderAccountHealthState::ReauthRequired => "Sign in again",
        ProviderAccountHealthState::HomeMissing => "Sign-in folder missing",
        ProviderAccountHealthState::Indeterminate => "Unknown status",
    }
}

/// Name the billing mode the service reports, even for unclassified accounts.
pub(super) fn billing(mode: BillingMode) -> &'static str {
    match mode {
        BillingMode::Subscription => "Subscription",
        BillingMode::Metered => "Metered",
        BillingMode::Unknown => "Billing unknown",
    }
}
