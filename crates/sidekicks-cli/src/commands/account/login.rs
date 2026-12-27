//! One sign-in may finish in the browser or with a pasted code. The service owns both paths.

use std::io::Write;
use std::pin::pin;

use anyhow::Context as _;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_contracts::account::sign_in::{
    ACCOUNT_SIGN_IN_CODE_MAX_LEN, ACCOUNT_SIGN_IN_CODE_MISMATCHED, ACCOUNT_SIGN_IN_CODE_RETRY,
    ACCOUNT_SIGN_IN_UNFINISHED, AccountSignIn, AccountSignInAddress, AccountSignInAttemptCancel,
    AccountSignInAttemptCancelRequest, AccountSignInAttemptId, AccountSignInCodeSubmit,
    AccountSignInCodeSubmitRequest, AccountSignInLastAttempt, AccountSignInRequest,
    AccountSignInResponse, AccountSignInSource, AccountSignInState, AccountSignInStep,
    AccountSignInSubscribe, AccountSignInWay,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::sign_in_attempt::SignInCodeSubmitStatus;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{can_open_browser_here, open_address};
use tokio_util::sync::CancellationToken;

use super::next_state;
use super::show::signed_in_as;
use crate::exit_codes::CommandFailure;
use crate::input::read_line;

/// Returns the signed-in name or no line after cancellation elsewhere. A Ctrl-C or terminal error
/// cancels only the attempt this command started.
pub(super) async fn login(
    client: &JsonRpcClient,
    no_browser: bool,
    stderr: &mut impl Write,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<String>> {
    let way = if no_browser || !tokio::task::spawn_blocking(can_open_browser_here).await? {
        AccountSignInWay::PastedCode
    } else {
        AccountSignInWay::Browser
    };
    let attempt_id = start(client, way, stderr, cancel).await?;
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ClientError::Canceled.into()),
        result = follow(client, attempt_id, stderr) => result,
    };
    if let Err(error) = &result
        && !matches!(
            error.downcast_ref::<CommandFailure>(),
            Some(CommandFailure::SignInExpired | CommandFailure::SignInFailed { .. })
        )
        && !matches!(
            error.downcast_ref::<ClientError>(),
            Some(ClientError::Unavailable { .. })
        )
    {
        // A replacement started in another window must survive this command's cancellation.
        client
            .call::<AccountSignInAttemptCancel>(&AccountSignInAttemptCancelRequest { attempt_id })
            .await
            .with_context(|| format!("could not cancel sign-in after {error:#}"))?;
    }
    result
}

async fn start(
    client: &JsonRpcClient,
    way: AccountSignInWay,
    stderr: &mut impl Write,
    cancel: &CancellationToken,
) -> anyhow::Result<AccountSignInAttemptId> {
    let mut request = AccountSignInRequest {
        started_from: AccountSignInSource::CommandLine,
        way,
        relay_address: None,
    };
    loop {
        if cancel.is_cancelled() {
            return Err(ClientError::Canceled.into());
        }
        // Even after Ctrl-C we need the id to cancel an attempt the service accepted.
        match client.call::<AccountSignIn>(&request).await {
            Ok(AccountSignInResponse::Started { attempt_id, .. }) => return Ok(attempt_id),
            _ if cancel.is_cancelled() => return Err(ClientError::Canceled.into()),
            Ok(AccountSignInResponse::Failed { reason }) => {
                return Err(CommandFailure::SignInFailed { reason }.into());
            }
            Err(ClientError::Remote(error))
                if request.relay_address.is_none()
                    && error.is_refusal(RefusalCode::AccountRelayNotConfigured) =>
            {
                write!(stderr, "Relay address: ")?;
                stderr.flush()?;
                let address = tokio::select! {
                    () = cancel.cancelled() => return Err(ClientError::Canceled.into()),
                    address = read_field("relay address") => address?,
                };
                request.relay_address =
                    Some(address.ok_or(CommandFailure::SignInInputMissing("relay address"))?);
            }
            Err(ClientError::Remote(mut error))
                if error.is_refusal(RefusalCode::RelayConnectionFailed) =>
            {
                error.message = format!("{ACCOUNT_SIGN_IN_UNFINISHED}\n{}", error.message);
                return Err(ClientError::Remote(error).into());
            }
            Err(error) => return Err(error.into()),
        }
    }
}

async fn follow(
    client: &JsonRpcClient,
    started: AccountSignInAttemptId,
    stderr: &mut impl Write,
) -> anyhow::Result<Option<String>> {
    let (_, mut states) = client
        .subscribe::<AccountSignInSubscribe>(&EmptyPayload {})
        .await?;
    let mut waiting = None;
    let mut input_closed = false;
    // Keep the pending read across state changes so a replaced attempt cannot leave two readers.
    let mut paste = pin!(read_field::<ACCOUNT_SIGN_IN_CODE_MAX_LEN>("sign-in code"));
    loop {
        tokio::select! {
            biased;
            state = next_state(&mut states) => match state? {
                AccountSignInState::SignedIn { display_name, .. } => {
                    return Ok(Some(signed_in_as(display_name.as_str())));
                }
                AccountSignInState::SignedOut { last_attempt, .. } => return match last_attempt {
                    Some(AccountSignInLastAttempt::Expired {}) => {
                        Err(CommandFailure::SignInExpired.into())
                    }
                    Some(AccountSignInLastAttempt::Failed { reason }) => {
                        Err(CommandFailure::SignInFailed { reason }.into())
                    }
                    None | Some(AccountSignInLastAttempt::LinkFailed { .. }
                        | AccountSignInLastAttempt::LinkExpired {}) => Ok(None),
                },
                AccountSignInState::Linking { .. } => return Ok(None),
                AccountSignInState::SigningIn { step: AccountSignInStep::Finishing, .. } => {
                    waiting = None;
                }
                AccountSignInState::SigningIn {
                    attempt_id, way, authorization_url, step: AccountSignInStep::InBrowser, ..
                } => {
                    prompt(authorization_url, way, started == attempt_id, stderr).await?;
                    waiting = Some((attempt_id, way));
                }
            },
            answer = &mut paste, if waiting.is_some() && !input_closed => {
                let (attempt_id, way) = waiting.take().expect("the prompt is waiting for a code");
                let Some(code) = answer? else {
                    if way == AccountSignInWay::PastedCode && started == attempt_id {
                        return Err(CommandFailure::SignInInputMissing("sign-in code").into());
                    }
                    input_closed = true;
                    continue;
                };
                paste.set(read_field::<ACCOUNT_SIGN_IN_CODE_MAX_LEN>("sign-in code"));
                let request = AccountSignInCodeSubmitRequest { attempt_id, code };
                match client.call::<AccountSignInCodeSubmit>(&request).await?.status {
                    SignInCodeSubmitStatus::Submitted | SignInCodeSubmitStatus::NotFound => {
                        // The subscription reports the result even if the browser won the race.
                    }
                    SignInCodeSubmitStatus::Mismatched => {
                        writeln!(stderr, "{ACCOUNT_SIGN_IN_CODE_MISMATCHED}")?;
                        writeln!(stderr, "{ACCOUNT_SIGN_IN_CODE_RETRY}")?;
                        stderr.flush()?;
                        waiting = Some((attempt_id, way));
                    }
                }
            }
        }
    }
}

async fn prompt(
    address: AccountSignInAddress,
    way: AccountSignInWay,
    started_here: bool,
    stderr: &mut impl Write,
) -> anyhow::Result<()> {
    let open_here = way == AccountSignInWay::Browser && started_here;
    if open_here {
        writeln!(stderr, "Opening the sign-in page in the default browser…")?;
    } else {
        writeln!(
            stderr,
            "Open this address in any browser, sign in, then paste the code it shows:"
        )?;
    }
    writeln!(stderr, "{}", address.as_str())?;
    if open_here {
        writeln!(stderr, "Paste code here if prompted")?;
    }
    stderr.flush()?;
    if open_here
        && let Err(error) =
            tokio::task::spawn_blocking(move || open_address(address.as_str())).await?
    {
        writeln!(stderr, "Couldn't open the browser · {error}")?;
        writeln!(
            stderr,
            "Open the address above in any browser and paste the code here"
        )?;
        stderr.flush()?;
    }
    Ok(())
}

async fn read_field<const MAX: usize>(
    field: &'static str,
) -> anyhow::Result<Option<FreeFormText<MAX>>> {
    // Allow four UTF-8 bytes per code point.
    let line = read_line((MAX * 4) as u64).await?;
    Ok(line
        .map(FreeFormText::new)
        .transpose()
        .map_err(|source| CommandFailure::SignInInputInvalid { field, source })?)
}
