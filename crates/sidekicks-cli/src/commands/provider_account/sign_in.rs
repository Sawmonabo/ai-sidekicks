//! Follow only the attempt this command started. A second terminal can submit its
//! code or cancel it without starting another sign-in or consuming its completion.

use std::io::Write;

use anyhow::Context as _;
use futures::StreamExt as _;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_contracts::account::sign_in::ACCOUNT_SIGN_IN_CODE_MISMATCHED;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountSignIn, ProviderAccountSignInAttemptCancel, ProviderAccountSignInCodeSubmit,
    ProviderAccountSubscribe,
};
use sidekicks_contracts::provider::account::record::{
    ProviderAccountNotification, ProviderSignInOutcome,
};
use sidekicks_contracts::provider::account::sign_in::{
    NewAccountSignIn, PROVIDER_SIGN_IN_CODE_MAX_LEN, ProviderAccountSignInAttemptCancelRequest,
    ProviderAccountSignInAttemptCancelResponse, ProviderAccountSignInCodeSubmitRequest,
    ProviderAccountSignInRequest, ProviderAccountSignInResponse, ProviderSignInArm,
    RegisteredAccountSignIn,
};
use sidekicks_contracts::sign_in_attempt::SignInCodeSubmitStatus;
use sidekicks_platforms::{can_open_browser_here, open_address};

use super::{AttemptId, CommandClient, Target, credential};
use crate::commands::one_line;
use crate::exit_codes::ExitCode;

/// Subscribe before requesting the challenge so even immediate completion is visible.
/// On cancellation or a failed prompt, ask the broker to stop this attempt alone.
pub(super) async fn login(
    client: &CommandClient<'_>,
    target: &Target,
    no_browser: bool,
    prompt: &mut impl Write,
) -> anyhow::Result<(String, ExitCode)> {
    let local_browser = !no_browser && tokio::task::spawn_blocking(can_open_browser_here).await?;
    let arm = Some(if local_browser {
        ProviderSignInArm::Browser
    } else {
        ProviderSignInArm::DeviceCode
    });
    let request = match &target.account_id {
        Some(account_id) => ProviderAccountSignInRequest::Registered(RegisteredAccountSignIn {
            account_id: account_id.clone(),
            arm,
        }),
        None => ProviderAccountSignInRequest::New(NewAccountSignIn {
            provider: target
                .provider
                .clone()
                .expect("the target requires one selector"),
            arm,
        }),
    };
    let (_, mut updates) = tokio::select! {
        biased;
        () = client.cancel.cancelled() => return Err(ClientError::Canceled.into()),
        result = client.client.subscribe::<ProviderAccountSubscribe>(&EmptyPayload {}) => {
            CommandClient::received(result)?
        }
    };
    let challenge = client.call::<ProviderAccountSignIn>(&request).await?;
    let result = tokio::select! {
        biased;
        () = client.cancel.cancelled() => Err(ClientError::Canceled.into()),
        result = follow(&challenge, local_browser, &mut updates, prompt) => result,
    };
    let completion = match result {
        Ok(completion) => completion,
        Err(error) => {
            // Cleanup must still run after this command's own token was canceled.
            let cleanup = ProviderAccountSignInAttemptCancelRequest {
                attempt_id: challenge.attempt_id,
            };
            let reply = client
                .client
                .call::<ProviderAccountSignInAttemptCancel>(&cleanup)
                .await;
            if let Err(failure) = CommandClient::received(reply) {
                return Err(error.context(format!("Could not cancel this sign-in · {failure:#}")));
            }
            return Err(error);
        }
    };
    let ProviderAccountNotification::SignInCompleted {
        account_id,
        outcome,
        failure_reason,
        ..
    } = &completion
    else {
        anyhow::bail!("The sign-in ended without a result");
    };
    let exit = match outcome {
        ProviderSignInOutcome::Succeeded => ExitCode::Success,
        ProviderSignInOutcome::Failed => ExitCode::NoPermission,
        ProviderSignInOutcome::Expired | ProviderSignInOutcome::Canceled => {
            ExitCode::TemporaryFailure
        }
    };
    let line = client.render(&completion, |_| {
        let mut line = outcome_line(*outcome).to_owned();
        if *outcome == ProviderSignInOutcome::Succeeded {
            line.push_str(" · ");
            line.push_str(&one_line(account_id.as_str()));
        }
        if let Some(reason) = failure_reason {
            line.push_str(" · ");
            line.push_str(&one_line(reason.as_str()));
        }
        Ok(line)
    })?;
    Ok((line, exit))
}

async fn follow(
    challenge: &ProviderAccountSignInResponse,
    local_browser: bool,
    updates: &mut Subscription<ProviderAccountNotification>,
    prompt: &mut impl Write,
) -> anyhow::Result<ProviderAccountNotification> {
    let attempt = one_line(challenge.attempt_id.as_str());
    writeln!(prompt, "Sign-in attempt · {attempt}")?;
    writeln!(
        prompt,
        "Open {}",
        one_line(challenge.verification_uri.as_str())
    )?;
    if let Some(code) = &challenge.user_code {
        writeln!(
            prompt,
            "Enter this code there · {}",
            one_line(code.as_str())
        )?;
    }
    prompt.flush()?;
    if local_browser && !challenge.is_browser_opened_by_provider && challenge.user_code.is_none() {
        let address = challenge.verification_uri.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || open_address(address.as_str())).await?
        {
            writeln!(
                prompt,
                "Could not open the browser · {}",
                one_line(&error.to_string())
            )?;
            prompt.flush()?;
        }
    }
    loop {
        let next = updates
            .next()
            .await
            .context("The service stopped reporting sign-in")?;
        let notification = CommandClient::received(next)?;
        match &notification {
            ProviderAccountNotification::SignInCompleted { attempt_id, .. } => {
                if *attempt_id == challenge.attempt_id {
                    return Ok(notification);
                }
            }
            ProviderAccountNotification::SignInCodeRequested { attempt_id } => {
                if *attempt_id == challenge.attempt_id {
                    writeln!(
                        prompt,
                        "In another terminal run sidekicks provider account code {attempt}"
                    )?;
                    writeln!(prompt, "Enter the code from the sign-in page when prompted")?;
                    prompt.flush()?;
                }
            }
            ProviderAccountNotification::AccountChanged { .. }
            | ProviderAccountNotification::AccountRemoved { .. }
            | ProviderAccountNotification::UsageWindowUpdated { .. } => {}
        }
    }
}

/// Submit a pasted sign-in code once. Only the provider may accept it for this attempt.
pub(super) async fn code(
    client: &CommandClient<'_>,
    attempt_id: &AttemptId,
    prompt: &mut impl Write,
) -> anyhow::Result<(String, ExitCode)> {
    let code = credential::read(
        "sign-in code",
        PROVIDER_SIGN_IN_CODE_MAX_LEN,
        prompt,
        client.cancel,
    )
    .await?;
    let request = ProviderAccountSignInCodeSubmitRequest {
        attempt_id: attempt_id.clone(),
        code,
    };
    let result = client
        .call::<ProviderAccountSignInCodeSubmit>(&request)
        .await?;
    let (line, exit) = match result.status {
        SignInCodeSubmitStatus::Submitted => ("Code submitted", ExitCode::Success),
        SignInCodeSubmitStatus::Mismatched => {
            (ACCOUNT_SIGN_IN_CODE_MISMATCHED, ExitCode::DataError)
        }
        SignInCodeSubmitStatus::NotFound => ("No sign-in waiting for this code", ExitCode::NoInput),
    };
    Ok((client.render(&result, |_| Ok(line.into()))?, exit))
}

/// Report the broker's actual answer when cancellation races completion.
pub(super) async fn cancel(
    client: &CommandClient<'_>,
    attempt_id: &AttemptId,
) -> anyhow::Result<String> {
    let request = ProviderAccountSignInAttemptCancelRequest {
        attempt_id: attempt_id.clone(),
    };
    let result = client
        .call::<ProviderAccountSignInAttemptCancel>(&request)
        .await?;
    client.render(&result, |result| {
        Ok(match result {
            ProviderAccountSignInAttemptCancelResponse::Canceled {} => "Sign-in canceled".into(),
            ProviderAccountSignInAttemptCancelResponse::Settling {} => "Sign-in finishing".into(),
            ProviderAccountSignInAttemptCancelResponse::Completed { outcome } => {
                format!("Already finished · {}", outcome_line(*outcome))
            }
            ProviderAccountSignInAttemptCancelResponse::NotFound {} => {
                "Sign-in attempt not found · Outcome unknown".into()
            }
        })
    })
}

fn outcome_line(outcome: ProviderSignInOutcome) -> &'static str {
    match outcome {
        ProviderSignInOutcome::Succeeded => "Signed in",
        ProviderSignInOutcome::Failed => "Sign-in did not finish",
        ProviderSignInOutcome::Expired => "Sign-in expired",
        ProviderSignInOutcome::Canceled => "Sign-in canceled",
    }
}
