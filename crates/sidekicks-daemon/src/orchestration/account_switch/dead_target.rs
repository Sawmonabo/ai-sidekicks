//! The refusal of a switch's target that cannot run: a home that cannot be used, or a sign-in its
//! stored reading says is gone, which a switch reads again from the provider before it refuses.

use std::error::Error;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::methods::ProviderAccountRemedyDetails;
use sidekicks_contracts::provider::account::record::readiness::ProviderReadiness;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccountId,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::observer::AccountReadAnswer;
use sidekicks_provider::account::readiness::{credential_remedy, derive_account_readiness};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::AccountFoldersError;
use sidekicks_provider::driver::contract::account::ProviderObservation;
use sidekicks_provider::driver::contract::error::DriverError;

use super::AccountSwitch;

type FailureReason = FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>;

impl AccountSwitch {
    // Refresh a stale login before the switch takes the account. Only the provider can
    // supply a reason. The switch reads the resulting health once the account is held.
    pub(super) async fn read_sign_in_again(
        &self,
        account: &RegisteredAccount,
    ) -> Option<FailureReason> {
        if !matches!(
            derive_account_readiness(account),
            ProviderReadiness::ReauthRequired { .. }
        ) {
            return None;
        }
        match self
            .deps
            .observer
            .check_now(account.account_id.clone())
            .await
        {
            Ok(AccountReadAnswer::Read(reading)) => match reading.observation {
                Some(ProviderObservation::SignInGone { reason }) => reason,
                _ => None,
            },
            Ok(AccountReadAnswer::Held { .. } | AccountReadAnswer::NotNow { .. }) => None,
            Err(error) => {
                tracing::warn!(
                    account_id = account.account_id.as_str(),
                    error = &error as &(dyn Error + 'static),
                    "the sign-in of an account a switch names could not be read again, so the \
                     switch goes by its stored reading"
                );
                None
            }
        }
    }

    // The observer or a concurrent sign-in may have changed health since the first read.
    pub(super) async fn check_switch_target(
        &self,
        account_id: &ProviderAccountId,
        reason: Option<FailureReason>,
    ) -> Result<RegisteredAccount, HandlerError> {
        let account = self.deps.accounts.read(account_id.clone()).await?;
        self.refuse_dead_target(&account, reason).await?;
        Ok(account)
    }

    // Refuses `account` as a target that cannot run: `provider.account.credentialHome.unavailable`
    // for a home that cannot be used and `provider.account.notAuthenticated` for a sign-in its
    // stored reading says is gone, each naming the account's own remedy, and as the folders' read
    // answers otherwise.
    pub(super) async fn refuse_dead_target(
        &self,
        account: &RegisteredAccount,
        provider_failure_detail: Option<FailureReason>,
    ) -> Result<(), HandlerError> {
        let folders = self
            .deps
            .account_reader
            .resolve_account_folders(account.account_id.clone())
            .await;
        if let Err(error) = folders {
            // A home that cannot be used names the account's own way back, as a lost sign-in does.
            let is_home_unavailable =
                matches!(error, AccountFoldersError::CredentialHomeUnavailable);
            let mut refused = HandlerError::from(DriverError::from(error));
            if is_home_unavailable && let HandlerError::Refused(refusal) = refused {
                let remedy = credential_remedy(account);
                refused = refusal
                    .with_detail(ProviderAccountRemedyDetails {
                        remedy,
                        provider_failure_detail: None,
                    })
                    .into();
            }
            return Err(refused);
        }
        if let ProviderReadiness::ReauthRequired { remedy, .. } = derive_account_readiness(account)
        {
            return Err(DomainError::new(
                "The provider account's sign-in is gone",
                RefusalCode::ProviderAccountNotAuthenticated,
            )
            .with_detail(ProviderAccountRemedyDetails {
                remedy,
                provider_failure_detail,
            })
            .into());
        }
        Ok(())
    }
}
