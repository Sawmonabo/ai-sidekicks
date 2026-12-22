//! `provider.account.credentialHome.reset`: an account's home rebuilt from empty under its home
//! lock, after its provider's own sign-out, leaving the account to sign in again; refused while a
//! sign-in, a switch, a session's start or another reset is in flight on the account, and holding
//! the account in flight through the reset, so a sign-in, a switch or a start on it waits for the
//! reset to end.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::ProviderAccountCredentialHomeReset;
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_contracts::provider::account::sign_in::{
    ProviderAccountCredentialHomeResetRequest, ProviderAccountCredentialHomeResetResponse,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::credential_home::{
    CredentialHomeResetError, reset_credential_home,
};
use sidekicks_provider::account::sign_in::ProviderSignInError;

use super::ProviderAccountMethodSources;

// Every provider the daemon runs is built with its account legs, so a reset that finds none is
// the daemon's own fault.
#[derive(Debug, thiserror::Error)]
#[error("the provider {} has no account legs", provider.as_str())]
struct AccountLegsMissing {
    provider: ProviderId,
}

/// Registers `provider.account.credentialHome.reset`: refused as the registry and the reset refuse,
/// and `provider.account.signInInFlight` while the account has a sign-in, a switch, a session's
/// start or another reset in flight; a sign-in, a switch or a start asked meanwhile waits until
/// the reset ends. The reset retains the hold even if the caller disconnects. Fails the
/// start when the method is already registered.
pub(super) fn register_provider_account_credential_home_reset(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let sources = Arc::clone(sources);
    registry.register::<ProviderAccountCredentialHomeReset, _>(
        move |request: ProviderAccountCredentialHomeResetRequest, context: HandlerContext| {
            let sources = Arc::clone(&sources);
            async move {
                let method = ProviderAccountCredentialHomeReset::DESCRIPTOR.method;
                let device = context.calling_device(method)?;
                let account = sources.accounts.read(request.account_id).await?;
                let in_flight = sources
                    .accounts_in_flight
                    .begin(account.account_id.clone())
                    .ok_or(ProviderSignInError::InFlight)?;
                tokio::spawn(async move {
                    let _in_flight = in_flight;
                    let legs = sources.account_legs.get(&account.provider).ok_or_else(|| {
                        HandlerError::Internal(Box::new(AccountLegsMissing {
                            provider: account.provider.clone(),
                        }))
                    })?;
                    let result = reset_credential_home(
                        &sources.accounts,
                        &sources.home_lock,
                        legs.as_ref(),
                        account.account_id.clone(),
                        &sources.spawner,
                    )
                    .await;
                    if matches!(result, Ok(_) | Err(CredentialHomeResetError::Cleanup(_))) {
                        let reset = sources.accounts.read(account.account_id.clone()).await?;
                        sources.publish_change(method, &device, &reset);
                    }
                    Ok::<_, HandlerError>(ProviderAccountCredentialHomeResetResponse {
                        account_id: account.account_id,
                        credential_generation: result?,
                        health_state: ProviderAccountHealthState::ReauthRequired,
                    })
                })
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
            }
            .boxed()
        },
    )
}
