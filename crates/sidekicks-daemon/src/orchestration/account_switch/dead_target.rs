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
    // Refresh the lost login that held up a switch. Only the provider can supply a reason.
    pub(super) async fn read_sign_in_again(
        &self,
        account_id: &ProviderAccountId,
    ) -> Option<FailureReason> {
        match self.deps.observer.read_for_switch(account_id.clone()).await {
            Ok(AccountReadAnswer::Read(reading)) => match reading.observation {
                Some(ProviderObservation::SignInGone { reason }) => reason,
                _ => None,
            },
            Ok(
                AccountReadAnswer::Held { .. }
                | AccountReadAnswer::RecentPaidCheck(_)
                | AccountReadAnswer::NotNow { .. },
            ) => None,
            Err(error) => {
                tracing::warn!(
                    account_id = account_id.as_str(),
                    error = &error as &(dyn Error + 'static),
                    "the sign-in of an account a switch names could not be read again, so the \
                     switch goes by its stored reading"
                );
                None
            }
        }
    }

    // A deferred move checks both the home and the login as the sign-in left them.
    pub(super) async fn refuse_dead_target(
        &self,
        account: &RegisteredAccount,
    ) -> Result<(), HandlerError> {
        self.check_switch_home(account).await?;
        if matches!(
            derive_account_readiness(account),
            ProviderReadiness::ReauthRequired { .. }
        ) {
            return Err(sign_in_gone(account, None));
        }
        Ok(())
    }

    // A missing home names the account's own remedy.
    pub(super) async fn check_switch_home(
        &self,
        account: &RegisteredAccount,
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
        Ok(())
    }
}

// The credential remedy is the same for a refused press and a delayed move.
pub(super) fn sign_in_gone(
    account: &RegisteredAccount,
    provider_failure_detail: Option<FailureReason>,
) -> HandlerError {
    DomainError::new(
        "The provider account's sign-in is gone",
        RefusalCode::ProviderAccountNotAuthenticated,
    )
    .with_detail(ProviderAccountRemedyDetails {
        remedy: credential_remedy(account),
        provider_failure_detail,
    })
    .into()
}
