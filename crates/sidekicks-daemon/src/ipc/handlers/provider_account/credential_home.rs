//! Publish every changed credential generation, even if sign-out is uncertain or final
//! cleanup fails. A refusal before a change leaves the account untouched.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::ProviderAccountCredentialHomeReset;
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_contracts::provider::account::sign_in::{
    ProviderAccountCredentialHomeResetRequest, ProviderAccountCredentialHomeResetResponse,
};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::credential_home::{
    CredentialHomeResetError, reset_credential_home,
};
use sidekicks_provider::account::sign_in::{ProviderSignInError, SignedInAccountWatcher};
use tokio::sync::oneshot;

use super::ProviderAccountMethodSources;

/// Registers `provider.account.credentialHome.reset`: refused as the registry and the reset refuse,
/// and `provider.account.signInInFlight` while the account is held by another operation.
/// A sign-in, a switch or a start asked meanwhile waits until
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
                let change = sources.sign_in.begin_account_change()?;
                let in_flight = sources
                    .accounts_in_flight
                    .begin(request.account_id.clone())
                    .ok_or(ProviderSignInError::InFlight)?;
                let account = sources.accounts.read(request.account_id).await?;
                let (unanswered, pending) = oneshot::channel();
                let reset = tokio::spawn(async move {
                    let _change = change;
                    in_flight.before_credential_change().await?;
                    let driver = sources
                        .providers
                        .lookup(&account.provider)
                        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                    // A caller may have received the timed-out keychain refusal
                    // already. Keep any later registry failure observable too.
                    let report = |error: &(dyn std::error::Error + 'static)| {
                        tracing::warn!(error, method, "the account reset could not be recorded");
                    };
                    let result = reset_credential_home(
                        &sources.accounts,
                        &sources.home_lock,
                        driver.as_ref(),
                        account.account_id.clone(),
                        &sources.token_custody,
                        move |failure| {
                            let _gone = unanswered.send(failure);
                        },
                    )
                    .await;
                    if let Err(CredentialHomeResetError::Recording { source: error, .. }) = &result
                    {
                        report(error);
                    }
                    if matches!(
                        result,
                        Ok(_)
                            | Err(CredentialHomeResetError::Cleanup(_)
                                | CredentialHomeResetError::Uncertain(_)
                                | CredentialHomeResetError::TokenCleanup(_))
                    ) {
                        let publication = sources.accounts.publication().await;
                        // The old resets no longer apply, even if the publication read fails.
                        if account.has_pasted_credential() {
                            sources.observer.forget(&account.account_id);
                        } else {
                            sources.observer.invalidate_windows(&account.account_id);
                        }
                        let reset = match publication.read(account.account_id.clone()).await {
                            Ok(reset) => reset,
                            Err(source) => {
                                report(&source);
                                // Keep the original refusal even if publishing also fails.
                                result?;
                                return Err(CredentialHomeResetError::Recording {
                                    original: None,
                                    source,
                                }
                                .into());
                            }
                        };
                        sources.publisher.publish_change(method, &device, &reset);
                    }
                    Ok::<_, HandlerError>(ProviderAccountCredentialHomeResetResponse {
                        account_id: account.account_id,
                        credential_generation: result?,
                        health_state: ProviderAccountHealthState::ReauthRequired,
                    })
                });
                // A keychain failure answers the caller promptly. The registered
                // change still owns the account through confirmed cleanup.
                tokio::select! {
                    biased;
                    Ok(failure) = pending => Err(failure.into()),
                    done = reset => done.map_err(|error| HandlerError::Internal(Box::new(error)))?,
                }
            }
            .boxed()
        },
    )
}
