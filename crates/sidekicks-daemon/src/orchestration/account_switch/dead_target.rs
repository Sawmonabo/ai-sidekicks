//! The refusal of a switch's target that cannot run: a home that cannot be used, or a sign-in its
//! stored reading says is gone, which a switch reads again from the provider before it refuses.

use std::error::Error;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::methods::ProviderAccountRemedyDetails;
use sidekicks_contracts::provider::account::record::readiness::ProviderReadiness;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::observer::AccountReadAnswer;
use sidekicks_provider::account::readiness::{credential_remedy, derive_account_readiness};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::AccountFoldersError;
use sidekicks_provider::driver::contract::error::DriverError;

use super::AccountSwitch;

impl AccountSwitch {
    // `account` as its provider reads it now where its stored reading says its sign-in is gone,
    // asked once through `Check now`'s read, so a sign-in renewed since the observer's last read
    // is not refused on that reading, `indeterminate` included; the stored reading stands where
    // the ladder holds the read, a turn, a sign-in or another act in its home keeps it out, or the
    // read fails, the failure logged. Any other account is answered as it is, nothing read. Fails
    // as the registry's read of the account fails.
    pub(super) async fn read_sign_in_again(
        &self,
        account: RegisteredAccount,
    ) -> Result<RegisteredAccount, HandlerError> {
        if !matches!(
            derive_account_readiness(&account),
            ProviderReadiness::ReauthRequired { .. }
        ) {
            return Ok(account);
        }
        match self
            .deps
            .observer
            .check_now(account.account_id.clone())
            .await
        {
            // The observer stored the answer, and published the account where it rewrote its row.
            Ok(AccountReadAnswer::Read(_)) => {
                Ok(self.deps.accounts.read(account.account_id).await?)
            }
            Ok(AccountReadAnswer::Held { .. } | AccountReadAnswer::NotNow { .. }) => Ok(account),
            Err(error) => {
                tracing::warn!(
                    account_id = account.account_id.as_str(),
                    error = &error as &(dyn Error + 'static),
                    "the sign-in of an account a switch names could not be read again, so the \
                     switch goes by its stored reading"
                );
                Ok(account)
            }
        }
    }

    // Refuses `account` as a target that cannot run: `provider.account.credentialHome.unavailable`
    // for a home that cannot be used and `provider.account.notAuthenticated` for a sign-in its
    // stored reading says is gone, each naming the account's own remedy, and as the folders' read
    // answers otherwise.
    pub(super) async fn refuse_dead_target(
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
                    .with_detail(ProviderAccountRemedyDetails { remedy })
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
            .with_detail(ProviderAccountRemedyDetails { remedy })
            .into());
        }
        Ok(())
    }
}
