//! Account reads use the service's current state, including while a sign-in is pending.

use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_contracts::account::sign_in::{
    ACCOUNT_MACHINE_KEY_CHANGED, AccountSignInState, AccountSignInSubscribe, AccountSignOutCause,
    UNUSED_SIGN_IN_DAYS,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;

use super::next_state;
use crate::commands::one_line;

/// Reads just the initial state. Fails if the service cannot supply it.
pub(super) async fn current_state(client: &JsonRpcClient) -> anyhow::Result<AccountSignInState> {
    let (_, mut states) = client
        .subscribe::<AccountSignInSubscribe>(&EmptyPayload {})
        .await?;
    next_state(&mut states).await
}

/// Describe the hosted account or the current sign-in step.
pub(super) fn show(state: AccountSignInState) -> String {
    match state {
        AccountSignInState::SignedIn {
            user_id,
            display_name,
            ..
        } => {
            format!("{} · {user_id}", signed_in_as(display_name.as_str()))
        }
        AccountSignInState::SigningIn { .. } => "Signing in…".to_owned(),
        AccountSignInState::SignedOut { cause, .. } => {
            cause.map_or_else(|| "Signed out".to_owned(), describe_sign_out)
        }
    }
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
