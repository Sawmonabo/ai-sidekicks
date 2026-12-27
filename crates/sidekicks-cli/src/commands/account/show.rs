//! Account reads use the service's current state, including while a sign-in is pending.

use sidekicks_client::error::ClientError;
use sidekicks_contracts::account::methods::AccountRead;
use sidekicks_contracts::account::sign_in::{
    ACCOUNT_MACHINE_KEY_CHANGED, AccountSignInState, AccountSignInSubscribe, AccountSignOutCause,
    UNUSED_SIGN_IN_DAYS,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;

use super::{CommandClient, next_state};
use crate::commands::one_line;

/// Reads just the initial state. Fails if the service cannot supply it.
pub(super) async fn current_state(
    client: &CommandClient<'_>,
) -> anyhow::Result<AccountSignInState> {
    tokio::select! {
        biased;
        () = client.cancel.cancelled() => Err(ClientError::Canceled.into()),
        state = async {
            let (_, mut states) = CommandClient::received(
                client.client.subscribe::<AccountSignInSubscribe>(&EmptyPayload {}).await
            )?;
            next_state(&mut states).await
        } => state,
    }
}

/// Keep the sign-in progress line for people. A signed-in read requires the
/// relay's answer. JSON returns only the public profile, never a pending URL.
pub(super) async fn show(client: &CommandClient<'_>) -> anyhow::Result<String> {
    if !client.json {
        match current_state(client).await? {
            AccountSignInState::SignedIn { .. } => {}
            AccountSignInState::SigningIn { .. } => return Ok("Signing in…".to_owned()),
            AccountSignInState::SignedOut { cause, .. } => {
                return Ok(cause.map_or_else(|| "Signed out".to_owned(), describe_sign_out));
            }
        }
    }
    let reply = client.call::<AccountRead>(&EmptyPayload {}).await?;
    client.render(&reply, |account| {
        Ok(format!(
            "{} · {}",
            signed_in_as(account.display_name.as_str()),
            account.user_id
        ))
    })
}

/// The name comes from the hosted account and must stay on one terminal line.
pub(super) fn signed_in_as(name: &str) -> String {
    format!("Signed in as {}", one_line(name))
}

/// The signed-out line shared by the account and daemon status commands.
pub(crate) fn describe_sign_out(cause: AccountSignOutCause) -> String {
    let reason = match cause {
        AccountSignOutCause::MachineKeyChanged => ACCOUNT_MACHINE_KEY_CHANGED.to_owned(),
        AccountSignOutCause::ReusedSignIn => {
            "its sign-in was used in two places · sign in again".to_owned()
        }
        AccountSignOutCause::MachineRemoved => {
            "removed from the account · sign in again".to_owned()
        }
        AccountSignOutCause::UnusedSignIn => {
            format!("unused for {UNUSED_SIGN_IN_DAYS} days · sign in again")
        }
    };
    format!("Hosted account: signed out · {reason}")
}
