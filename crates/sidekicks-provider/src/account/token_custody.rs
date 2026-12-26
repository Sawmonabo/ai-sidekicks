//! Each pasted token or API key is sealed in the keychain under its account id.
//! Registration seals before checking the token. Startup sweeps items left without a registered
//! account. Replacement checks the token first and restores the previous item on a failed write.
//! Sign-out deletes the item and leaves the account available for a new credential.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;

use secrecy::SecretString;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::methods::ProviderAccountCredentialDestroyRefusedDetails;
use sidekicks_contracts::provider::account::record::{
    BillingMode, DisplayLabel, ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::ProviderAccountCredentialSealRefusedDetails;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::credential_store::{KeychainRefusal, SecretKeychain, holds_value};

use crate::account::credential_home::marks::is_minted_id;
use crate::account::credential_home::{
    SignOutOutcome, complete_sign_out, make_missing_credential_home,
};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::observer::READ_BOUND;
use crate::account::registry::removal::ProviderAccountRemovalError;
use crate::account::registry::{
    AccountAdmission, AccountSettingsChange, HealthObservation, MintedAccount,
    ProviderAccountRegistry, RegisteredAccount,
};
use crate::account::resolver::credential_home_folders;
use crate::driver::ProviderAccountFolders;
use crate::driver::contract::account::ProviderTokenStatusLegs;
use crate::driver::contract::error::DriverError;
use crate::driver::registry::ProviderRegistry;

/// A startup sweep failure and the exact marks that were still unfinished.
/// Unregistered credentials are inventoried only before new registrations.
#[derive(Debug, thiserror::Error)]
#[error("the provider account sweep did not finish")]
pub struct ProviderTokenSweepError {
    #[source]
    cause: ProviderAccountRemovalError,
    pending: Vec<ProviderAccountId>,
}

impl ProviderTokenSweepError {
    /// Retry only the startup marks after providers rejoin retained services.
    /// Fails on an unconfirmed withdrawal or incomplete credential cleanup.
    pub async fn retry_marked(
        self,
        custody: &ProviderTokenCustody,
        drivers: &ProviderRegistry,
    ) -> Result<(), ProviderAccountRemovalError> {
        let mut pending = self.pending;
        custody.finish_removals(drivers, &mut pending).await
    }
}

/// What a pasted-token registration writes beside its minted id and home.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenAccountRegistration {
    /// The name the person typed, which the provider names nowhere.
    pub display_label: DisplayLabel,
    /// How the account is charged.
    pub billing_mode: BillingMode,
}

/// Why a token's custody failed. A refusal names no token and no credential home.
#[derive(Debug, thiserror::Error)]
pub enum TokenCustodyError {
    /// The keychain could not confirm a write or its rollback.
    #[error("the token could not be sealed")]
    Sealing(#[source] KeychainRefusal),
    /// The provider's status read reported no signed-in mode for the token.
    #[error("the provider did not accept the token")]
    NotAccepted,
    /// The new home changed before the provider received the credential.
    #[error("the new account home could not be verified")]
    Home(#[source] ProviderAccountRegistryError),
    /// The account's provider has no token status read.
    #[error("the provider has no token status read")]
    NoStatusRead,
    /// The provider's status read could not run.
    #[error("the provider's token status read failed")]
    StatusRead(#[source] DriverError),
    /// The keychain could not list or destroy the sealed items.
    #[error("the sealed tokens could not be swept")]
    Sweep(#[source] KeychainRefusal),
    /// The keychain could not read the account's sealed token.
    #[error("the sealed token could not be read")]
    Unsealing(#[source] KeychainRefusal),
    /// An interrupted replacement has no confirmed credential for this generation.
    #[error("the pasted credential is unavailable until replacement or sign-out")]
    ReplacementPending,
    /// The keychain holds no token for the account.
    #[error("no token is sealed for the account")]
    NotSealed,
    /// A re-supply named an account that signs in another way than a pasted token or key.
    #[error("the account takes no pasted token")]
    NotTokenAccount,
    /// The keychain could not destroy the account's sealed token.
    #[error("the sealed token could not be destroyed")]
    Destroying(#[source] KeychainRefusal),
    /// A re-supplied token, sealed and recorded, could not be handed to a process running on the
    /// account.
    #[error("the new token could not be handed to the processes running on the account")]
    Handing(#[source] DriverError),
    /// The registry could not read or write the account.
    #[error(transparent)]
    Registry(#[from] ProviderAccountRegistryError),
}

/// Keeps each pasted token or API key in the daemon's keychain service for provider tokens, one
/// item per account id, beside the registry row that names it.
pub struct ProviderTokenCustody {
    registry: Arc<ProviderAccountRegistry>,
    keychain: Arc<dyn SecretKeychain>,
    status_legs: HashMap<ProviderId, Arc<dyn ProviderTokenStatusLegs>>,
}

impl ProviderTokenCustody {
    /// Custody over `registry`'s rows and `keychain`'s items, reading a token's status through
    /// each provider's own legs in `status_legs`.
    pub fn new(
        registry: Arc<ProviderAccountRegistry>,
        keychain: Arc<dyn SecretKeychain>,
        status_legs: HashMap<ProviderId, Arc<dyn ProviderTokenStatusLegs>>,
    ) -> Self {
        Self {
            registry,
            keychain,
            status_legs,
        }
    }

    /// Seals `token`, checks its status in the verified folders of `minted`, then writes the
    /// row with `registration` and the mode the read observed. Fails with
    /// [`TokenCustodyError::Sealing`] when the keychain refuses, with
    /// [`TokenCustodyError::NotAccepted`] when the provider reports no signed-in mode, and when
    /// the read or the row's write fails; a failure after the seal destroys the item, and the
    /// minted home stays for the caller to abandon.
    pub async fn register(
        &self,
        minted: &MintedAccount,
        registration: TokenAccountRegistration,
        token: &SecretString,
    ) -> Result<(), TokenCustodyError> {
        let status_legs = self.status_legs(minted.provider())?;
        minted
            .check(&self.registry)
            .await
            .map_err(TokenCustodyError::Home)?;
        let account_id = minted.account_id();
        let admitted = async {
            self.keychain
                .write_verified(account_id.as_str(), token)
                .await
                .map_err(TokenCustodyError::Sealing)?;
            minted
                .check(&self.registry)
                .await
                .map_err(TokenCustodyError::Home)?;
            let descriptor = self.registry.provider_descriptor(minted.provider());
            let folders = credential_home_folders(descriptor, minted.home());
            let (health, observed_auth_mode) =
                read_token_status(status_legs, account_id, &folders, token).await?;
            let admission = AccountAdmission {
                display_label: Some(registration.display_label),
                billing_mode: registration.billing_mode,
                health: Some(health),
                observed_auth_mode: Some(observed_auth_mode),
            };
            self.registry
                .admit_registration(minted, &admission)
                .await
                .map_err(TokenCustodyError::Registry)
        }
        .await;
        if admitted.is_err() {
            self.destroy_unadmitted(account_id).await;
        }
        admitted
    }

    /// Replace a pasted credential, name and billing under the same lock as sign-out and
    /// removal. A failed handoff leaves the accepted credential sealed for retry.
    pub async fn replace(
        &self,
        hold: &KeyHold<'_, ProviderAccountId>,
        display_label: Option<DisplayLabel>,
        billing_mode: BillingMode,
        token: &SecretString,
    ) -> Result<RegisteredAccount, TokenCustodyError> {
        let account = self.registry.read(hold.key().clone()).await?;
        if !account.has_pasted_credential() {
            return Err(TokenCustodyError::NotTokenAccount);
        }
        let status_legs = self.status_legs(&account.provider)?;
        let home = make_missing_credential_home(&self.registry, &account, hold).await?;
        let descriptor = self.registry.provider_descriptor(&account.provider);
        let folders = credential_home_folders(descriptor, &home);
        let (health, observed_auth_mode) =
            read_token_status(status_legs, &account.account_id, &folders, token).await?;
        let account_id = &account.account_id;
        let sealed = &self.registry.sealed_tokens;
        let replacing = sealed.access.write(account_id.clone()).await;
        let previous = self
            .keychain
            .read(account_id.as_str())
            .await
            .map_err(TokenCustodyError::Sealing)?;
        folders
            .verify()
            .await
            .map_err(ProviderAccountRegistryError::from)?;
        let change = AccountSettingsChange {
            display_label,
            billing_mode: Some(billing_mode),
            ..AccountSettingsChange::default()
        };
        let was_settled = self.registry.begin_token_replacement(account_id).await?;
        let committed = async {
            self.keychain
                .write_verified(account_id.as_str(), token)
                .await
                .map_err(TokenCustodyError::Sealing)?;
            folders
                .verify()
                .await
                .map_err(ProviderAccountRegistryError::from)?;
            self.registry
                .record_token_replacement(account_id, &change, &health, observed_auth_mode)
                .await
                .map_err(TokenCustodyError::Registry)
        }
        .await;
        if let Err(failure) = committed {
            // Verification can fail after a write. Restore the item under the same account
            // lock, including the absence of an item after an explicit sign-out.
            if let Err(refusal) = self.restore_token(account_id, previous.as_ref()).await {
                tracing::warn!(
                    error = &failure as &(dyn Error + 'static),
                    "the credential replacement failed and the keychain refused to undo it"
                );
                return Err(TokenCustodyError::Sealing(refusal));
            }
            if was_settled {
                self.registry.restore_token_access(account_id).await?;
            }
            return Err(failure);
        }
        drop(previous);
        // A provider can re-read the item while applying it to live services.
        drop(replacing);
        status_legs
            .hand_resupplied_token(account_id, &folders, token)
            .await
            .map_err(TokenCustodyError::Handing)?;
        Ok(self.registry.read(account.account_id).await?)
    }

    // Even a refused write may have changed the item. Conversely the store can refuse
    // both writes without touching it. Confirm the previous state before restoring access.
    async fn restore_token(
        &self,
        account: &ProviderAccountId,
        previous: Option<&SecretString>,
    ) -> Result<(), KeychainRefusal> {
        let result = match previous {
            Some(value) => self.keychain.write_verified(account.as_str(), value).await,
            None => self.keychain.remove(account.as_str()).await.map(drop),
        };
        let Err(failure) = result else {
            return Ok(());
        };
        let kept = self.keychain.read(account.as_str()).await?;
        let restored = match previous {
            Some(value) => holds_value(kept.as_ref(), value),
            None => kept.is_none(),
        };
        if !restored {
            return Err(failure);
        }
        tracing::warn!(
            error = &failure as &(dyn Error + 'static),
            "the keychain refused rollback but still holds the previous credential state"
        );
        Ok(())
    }

    /// A settled token, or `NotSealed` for confirmed absence. An interrupted replacement
    /// or a failed read cannot establish that the account is signed out.
    pub(super) async fn read_token(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<SecretString, TokenCustodyError> {
        self.registry
            .sealed_tokens
            .read(self.keychain.as_ref(), account_id)
            .await?
            .ok_or(TokenCustodyError::NotSealed)
    }

    /// Deletes a pasted credential for sign-out or removal. An absent item is already gone,
    /// and a keychain refusal is reported as [`TokenCustodyError::Destroying`].
    pub(super) async fn destroy_token(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(), TokenCustodyError> {
        let sealed = &self.registry.sealed_tokens;
        let _change = sealed.access.write(account_id.clone()).await;
        self.keychain
            .remove(account_id.as_str())
            .await
            .map(drop)
            .map_err(TokenCustodyError::Destroying)
    }

    /// Before serving requests, finish interrupted sign-outs, retry marked removals
    /// and destroy unregistered items. Keep unresolved marks for the next start
    /// and attempt every independent withdrawal.
    pub async fn sweep(&self, drivers: &ProviderRegistry) -> Result<(), ProviderTokenSweepError> {
        let mut pending = Vec::new();
        self.sweep_accounts(drivers, &mut pending)
            .await
            .map_err(|cause| ProviderTokenSweepError { cause, pending })
    }

    // Keep only unconfirmed rows in this startup inventory. A later keychain
    // failure must not lose the withdrawal retry after providers rejoin.
    async fn finish_removals(
        &self,
        drivers: &ProviderRegistry,
        pending: &mut Vec<ProviderAccountId>,
    ) -> Result<(), ProviderAccountRemovalError> {
        let mut result = Ok(());
        for account_id in std::mem::take(pending) {
            let finished = self
                .registry
                .finish_marked_removal(&account_id, self, drivers)
                .await;
            if finished.is_err() {
                pending.push(account_id);
            }
            result = result.and(finished);
        }
        result
    }

    async fn sweep_accounts(
        &self,
        drivers: &ProviderRegistry,
        pending: &mut Vec<ProviderAccountId>,
    ) -> Result<(), ProviderAccountRemovalError> {
        let accounts = self.registry.read_account_ids_by_removal_intent().await?;
        *pending = accounts.marked;
        let result = self.finish_removals(drivers, pending).await;
        let registered = accounts
            .registered
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        let unconfirmed: HashSet<_> = pending.iter().cloned().collect();
        let (listed, mut inventory) = tokio::sync::oneshot::channel();
        let cleanup = self
            .keychain
            .cleanup_accounts(
                registered,
                Box::new(move |name| {
                    ProviderAccountId::new(name.to_owned())
                        .is_some_and(|id| is_minted_id(&id) && !unconfirmed.contains(&id))
                }),
                Box::new(move |unlisted| listed.send(unlisted).unwrap_or_else(drop)),
            )
            .await
            .map_err(TokenCustodyError::Sweep)
            .map_err(ProviderAccountRemovalError::from);
        // Listing precedes independent cleanup. Even if an orphan failed,
        // reconcile any interrupted resets seen in that same inventory.
        let mut result = result.and(cleanup);
        if let Ok(unlisted) = inventory.try_recv() {
            for id in accounts.registered {
                if unlisted.contains(id.as_str()) {
                    result = result.and(self.recover_sign_out(drivers, id).await);
                }
            }
        }
        result
    }

    // A shutdown can interrupt sign-out after the deletion but before the
    // health write. Never infer deletion from an incomplete listing or a
    // refused read. Startup still excludes new admissions and replacements.
    async fn recover_sign_out(
        &self,
        drivers: &ProviderRegistry,
        id: ProviderAccountId,
    ) -> Result<(), ProviderAccountRemovalError> {
        let account = self.registry.read(id).await?;
        if !account.has_pasted_credential()
            || account
                .health
                .as_ref()
                .is_some_and(|health| health.state == ProviderAccountHealthState::ReauthRequired)
            || self
                .keychain
                .read(account.account_id.as_str())
                .await
                .map_err(TokenCustodyError::Unsealing)?
                .is_some()
        {
            return Ok(());
        }
        let driver = drivers
            .lookup(&account.provider)
            .map_err(DriverError::from)?;
        let (_, cleanup) = complete_sign_out(
            &self.registry,
            driver.as_ref(),
            &account,
            SignOutOutcome::Confirmed,
        )
        .await?;
        cleanup.map_err(ProviderAccountRemovalError::from)
    }

    fn status_legs(
        &self,
        provider: &ProviderId,
    ) -> Result<&dyn ProviderTokenStatusLegs, TokenCustodyError> {
        self.status_legs
            .get(provider)
            .map(AsRef::as_ref)
            .ok_or(TokenCustodyError::NoStatusRead)
    }

    // Destroys the item of an account no row was written for. One left behind names no row, so the
    // start's sweep destroys it; the caller still learns why the registration failed.
    async fn destroy_unadmitted(&self, account_id: &ProviderAccountId) {
        if let Err(refusal) = self.keychain.remove(account_id.as_str()).await {
            tracing::warn!(
                error = &refusal as &(dyn Error + 'static),
                "an unadmitted token's item was left for the start's sweep"
            );
        }
    }
}

impl From<TokenCustodyError> for HandlerError {
    /// A token the keychain could not seal refuses `provider.account.credentialSealRefused` with
    /// its cause, and one it could not destroy `provider.account.credentialDestroyRefused` with
    /// its cause; one the provider did not accept `provider.account.tokenNotAccepted`, a re-supply
    /// of an account that takes no pasted token `provider.account.notFound`, and a registry failure
    /// as the registry answers it; every other failure is the daemon's own.
    fn from(error: TokenCustodyError) -> Self {
        match error {
            TokenCustodyError::Sealing(refusal) => Self::Refused(DomainError::keychain_refused(
                refusal,
                RefusalCode::ProviderAccountCredentialSealRefused,
                |cause| ProviderAccountCredentialSealRefusedDetails { cause },
            )),
            TokenCustodyError::Destroying(refusal) => Self::Refused(DomainError::keychain_refused(
                refusal,
                RefusalCode::ProviderAccountCredentialDestroyRefused,
                |cause| ProviderAccountCredentialDestroyRefusedDetails {
                    cause,
                    sign_out_outcome: None,
                },
            )),
            TokenCustodyError::NotAccepted => Self::Refused(DomainError::new(
                "The provider did not accept that token",
                RefusalCode::ProviderAccountTokenNotAccepted,
            )),
            TokenCustodyError::NotTokenAccount => Self::Refused(DomainError::new(
                "The provider account takes no pasted token",
                RefusalCode::ProviderAccountNotFound,
            )),
            TokenCustodyError::StatusRead(failure) => failure.into(),
            TokenCustodyError::Registry(failure) | TokenCustodyError::Home(failure) => {
                failure.into()
            }
            error @ (TokenCustodyError::NoStatusRead
            | TokenCustodyError::Sweep(_)
            | TokenCustodyError::Unsealing(_)
            | TokenCustodyError::ReplacementPending
            | TokenCustodyError::NotSealed
            | TokenCustodyError::Handing(_)) => Self::Internal(Box::new(error)),
        }
    }
}

// Runs the status read on `token` and answers the reading to store: a pasted token is admitted
// only as the token or API key it is, never as a mode some other sign-in in the home answered.
async fn read_token_status(
    status_legs: &dyn ProviderTokenStatusLegs,
    account_id: &ProviderAccountId,
    folders: &ProviderAccountFolders,
    token: &SecretString,
) -> Result<(HealthObservation, ProviderAuthMode), TokenCustodyError> {
    let read = status_legs.read_token_status(account_id, folders, token);
    let observed = tokio::time::timeout(READ_BOUND, read)
        .await
        .unwrap_or_else(|error| Err(DriverError::Internal(Box::new(error))))
        .map_err(TokenCustodyError::StatusRead)?;
    let health = HealthObservation {
        state: ProviderAccountHealthState::Authenticated,
        observed_at: WireInstant::now(),
    };
    match observed {
        Some(mode @ (ProviderAuthMode::OauthToken | ProviderAuthMode::ApiKey)) => {
            Ok((health, mode))
        }
        Some(
            ProviderAuthMode::OauthSubscription
            | ProviderAuthMode::External
            | ProviderAuthMode::None
            | ProviderAuthMode::Unknown,
        )
        | None => Err(TokenCustodyError::NotAccepted),
    }
}

#[cfg(test)]
pub(crate) mod tests;
