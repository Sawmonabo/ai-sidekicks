//! Settle a sign-out under the account lock. Once the provider may have changed the login,
//! the previous generation and its services can no longer be used.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::methods::ProviderSignOutOutcome;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;

use super::{ACCOUNT_SIGN_OUT_BOUND, make_missing_credential_home};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::home_lock::AccountHomeLock;
use crate::account::registry::removal::require_token_owner;
use crate::account::registry::{ProviderAccountRegistry, RegisteredAccount};
use crate::account::resolver::credential_home_folders;
use crate::account::token_custody::{ProviderTokenCustody, TokenCustodyError};
use crate::driver::contract::ProviderDriver;
use crate::driver::contract::account::ProviderSignOutProgress;
use crate::driver::contract::error::DriverError;

/// The outcome of a logout that invalidates the previous credential generation.
#[derive(Clone, Copy)]
pub(in crate::account) enum SignOutOutcome {
    /// The login is gone, even if later cleanup failed.
    Confirmed,
    /// The provider may have acted. Only a fresh observation can settle the login.
    Uncertain,
}

/// Why a credential home could not be reset.
#[derive(Debug, thiserror::Error)]
pub enum CredentialHomeResetError {
    /// The provider's own sign-out could not run or was refused.
    #[error("the provider's own sign-out did not complete")]
    SignOut(#[source] DriverError),
    /// Dispatch may have changed the login. The new generation has indeterminate health.
    #[error("the provider did not confirm sign-out")]
    Uncertain(#[source] DriverError),
    /// The keychain refused to delete the pasted credential.
    #[error(transparent)]
    TokenCustody(#[from] TokenCustodyError),
    /// The keychain has not yet reported whether the credential is gone.
    #[error(transparent)]
    TokenPending(TokenCustodyError),
    /// The usable credential is gone, but the keychain did not confirm full cleanup.
    #[error(transparent)]
    TokenCleanup(TokenCustodyError),
    /// The provider confirmed sign-out, but a final check or service withdrawal failed.
    #[error("the signed-out account's cleanup did not complete")]
    Cleanup(#[source] DriverError),
    /// The account could not be read or its home prepared.
    #[error(transparent)]
    Registry(#[from] ProviderAccountRegistryError),
    /// The registry could not record or publish the outcome of this request.
    #[error("the sign-out result could not be recorded or published")]
    Recording {
        /// The refusal to return if sign-out or cleanup also failed. Otherwise logout succeeded.
        original: Option<Box<Self>>,
        /// The registry failure.
        #[source]
        source: ProviderAccountRegistryError,
    },
}

/// End a login without removing the account, its settings, sessions or imported memory.
/// Report a keychain delay through `unanswered` and retain the home through settlement,
/// including withdrawal after a confirmed or unanswered provider command.
pub async fn reset_credential_home(
    registry: &ProviderAccountRegistry,
    home_lock: &AccountHomeLock,
    driver: &dyn ProviderDriver,
    account_id: ProviderAccountId,
    token_custody: &ProviderTokenCustody,
    unanswered: impl FnOnce(CredentialHomeResetError),
) -> Result<CredentialGeneration, CredentialHomeResetError> {
    let hold = home_lock.hold(account_id.clone()).await;
    let account = registry.read(account_id.clone()).await?;
    let mut reported_failure = None;
    let outcome = if account.has_pasted_credential() {
        require_token_owner(
            registry.data_folder(),
            &account_id,
            account.credential_home.path(),
        )?;
        if let Err(mut failure) = token_custody.destroy_token(&account_id).await {
            let TokenCustodyError::Destroying(refusal) = &mut failure else {
                return Err(failure.into());
            };
            if !refusal
                .removal_confirmed(|early, confirmed| {
                    let failure = TokenCustodyError::Destroying(early);
                    unanswered(if confirmed {
                        CredentialHomeResetError::TokenCleanup(failure)
                    } else {
                        CredentialHomeResetError::TokenPending(failure)
                    });
                })
                .await
            {
                return Err(failure.into());
            }
            reported_failure = Some(CredentialHomeResetError::TokenCleanup(failure));
        }
        SignOutOutcome::Confirmed
    } else {
        let home = make_missing_credential_home(registry, &account, &hold).await?;
        let folders =
            credential_home_folders(registry.provider_descriptor(&account.provider), &home);
        let legs = driver.account_legs();
        let mut progress = ProviderSignOutProgress::default();
        let sign_out = legs.sign_out_home(account_id, folders, &mut progress);
        let result = tokio::time::timeout(ACCOUNT_SIGN_OUT_BOUND, sign_out)
            .await
            .unwrap_or_else(|error| Err(DriverError::Internal(Box::new(error))));
        match (result, progress.outcome()) {
            (Ok(()), _) => SignOutOutcome::Confirmed,
            (Err(error), ProviderSignOutOutcome::Unchanged) => {
                return Err(CredentialHomeResetError::SignOut(error));
            }
            (Err(error), ProviderSignOutOutcome::Uncertain) => {
                reported_failure = Some(CredentialHomeResetError::Uncertain(error));
                SignOutOutcome::Uncertain
            }
            (Err(error), ProviderSignOutOutcome::Confirmed) => {
                reported_failure = Some(CredentialHomeResetError::Cleanup(error));
                SignOutOutcome::Confirmed
            }
        }
    };
    let (generation, cleanup) = match complete_sign_out(registry, driver, &account, outcome).await {
        Ok(recorded) => recorded,
        Err(source) => {
            return Err(CredentialHomeResetError::Recording {
                original: reported_failure.map(Box::new),
                source,
            });
        }
    };
    if let Some(failure) = reported_failure {
        if let Err(error) = cleanup {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "account service withdrawal also failed"
            );
        }
        return Err(failure);
    }
    cleanup.map_err(CredentialHomeResetError::Cleanup)?;
    Ok(generation)
}

/// Retire old services and record the outcome even if withdrawal fails.
/// Report a failed health write separately from a cleanup failure.
pub(in crate::account) async fn complete_sign_out(
    registry: &ProviderAccountRegistry,
    driver: &dyn ProviderDriver,
    account: &RegisteredAccount,
    outcome: SignOutOutcome,
) -> Result<(CredentialGeneration, Result<(), DriverError>), ProviderAccountRegistryError> {
    let withdrawal = driver.forget_account(&account.account_id, Some(account.provider.clone()));
    // An unanswered command may have used its entire deadline. Withdrawal still
    // needs time to acquire the service and stop the previous generation.
    let cleanup = tokio::time::timeout(ACCOUNT_SIGN_OUT_BOUND, withdrawal)
        .await
        .unwrap_or_else(|error| Err(DriverError::Internal(Box::new(error))));
    // A late deletion receipt settles the same pending replacement as an immediate one.
    // Acquire after withdrawal so a retiring service can finish any credential read.
    let _settling = if account.has_pasted_credential() {
        let access = &registry.sealed_tokens.access;
        Some(access.write(account.account_id.clone()).await)
    } else {
        None
    };
    let generation = registry
        .record_home_reset(&account.account_id, &WireInstant::now(), outcome)
        .await?;
    Ok((generation, cleanup))
}

impl From<CredentialHomeResetError> for HandlerError {
    fn from(error: CredentialHomeResetError) -> Self {
        use CredentialHomeResetError as Reset;
        use ProviderSignOutOutcome::{Confirmed, Uncertain, Unchanged};

        let (failure, outcome): (Self, _) = match error {
            Reset::SignOut(failure) => (failure.into(), Unchanged),
            Reset::Uncertain(failure) => (failure.into(), Uncertain),
            Reset::Cleanup(failure) => (failure.into(), Confirmed),
            Reset::TokenCustody(failure) => (failure.into(), Unchanged),
            Reset::TokenPending(failure) => (failure.into(), Uncertain),
            Reset::TokenCleanup(failure) => (failure.into(), Confirmed),
            Reset::Registry(failure) => return failure.into(),
            Reset::Recording { original, source } => {
                if let Some(original) = original {
                    return (*original).into();
                }
                (source.into(), Confirmed)
            }
        };
        let mut refusal = match failure {
            Self::Refused(refusal) => refusal,
            Self::Internal(source) => {
                let code = if source.is::<tokio::time::error::Elapsed>() {
                    RefusalCode::ProviderTimeout
                } else {
                    RefusalCode::ProviderUnavailable
                };
                DomainError::new("The account sign-out could not finish", code).with_source(source)
            }
            Self::Canceled => return Self::Canceled,
        };
        // Keep the original refusal's cause and provider details alongside this receipt.
        refusal
            .detail
            .get_or_insert_with(Default::default)
            .insert("signOutOutcome".to_owned(), serde_json::json!(outcome));
        Self::Refused(refusal)
    }
}
