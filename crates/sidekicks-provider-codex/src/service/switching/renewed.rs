//! Re-hand tokens renewed by a limits read. A busy service releases the account
//! home immediately so its own request can still refresh. Only the latest read
//! on this service waits, and it verifies the login and home again before use.

use std::sync::Arc;

use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::held::{LoginChange, LoginHold};
use super::{CarriedSignIn, CodexSwitchingAccount, compose_login};
use crate::account::auth_file::{CodexAuthTokens, is_same_token};
use crate::account::token_refresh::CodexTokenRenewer;
use crate::service::command::catalog::CatalogCredential;
use crate::service::process::LaunchFolders;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

struct Renewal {
    account: ProviderAccountId,
    folders: ProviderAccountFolders,
    connection: Arc<CodexAppServerConnection>,
    revision: u64,
    previous: SecretString,
    tokens: CodexAuthTokens,
}

impl CodexSwitchingAccount {
    /// Deliver the changed login now, or schedule it after the current requests.
    /// Answers true only on immediate delivery. Fails on a read or login error.
    pub(crate) async fn hand_again_if_renewed(
        &self,
        connection: &Arc<CodexAppServerConnection>,
        account: &ProviderAccountId,
        folders: &ProviderAccountFolders,
    ) -> Result<bool, CodexError> {
        let Some(service) = lock(&self.serving).upgrade() else {
            return Ok(false);
        };
        let hand = self.hands.lock().await;
        let Some((current, Some(previous))) = self.carried_token() else {
            return Ok(false);
        };
        if current != *account || !self.serves_connection(&service, connection) {
            return Ok(false);
        }
        let Some(tokens) = self.read_home_tokens(account, folders).await? else {
            return Ok(false);
        };
        if is_same_token(&previous, &tokens.access_token) {
            return Ok(false);
        }
        let renewal = Renewal {
            account: account.clone(),
            folders: folders.clone(),
            connection: Arc::clone(connection),
            revision: self.windows.revision(),
            previous,
            tokens,
        };
        if !renewal.current(&service) {
            return Ok(false);
        }
        let admission = self.hold_requests();
        if let Some(change) = self.begin_login_if_idle(&service, hand) {
            return renewal.send(&service, change).await;
        }
        // This caller still owns the home. Never wait here for a model request.
        let generation = self.generation(account).await?;
        let cancel = CancellationToken::new();
        let prior = lock(&self.renewal).replace(cancel.clone());
        if let Some(previous) = prior {
            previous.cancel();
        }
        let owner = Arc::clone(&service);
        service.dependencies().tasks.spawn(async move {
            if let Err(error) = renewal.defer(owner, admission, generation, cancel).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Codex could not take the renewed sign-in after its pending requests"
                );
            }
        });
        Ok(false)
    }

    /// The current generation for work reading this registered credential home.
    pub(in crate::service) async fn generation(
        &self,
        account: &ProviderAccountId,
    ) -> Result<CredentialGeneration, CodexError> {
        self.provider_accounts
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
            .read_credential_generation(account.clone())
            .await
            .map_err(|error| CodexError::Driver(DriverError::Internal(error)))
    }
}

impl Renewal {
    fn current(&self, service: &CodexService) -> bool {
        let owner = &service.dependencies().switching;
        if self.revision != owner.windows.revision()
            || !owner.serves_connection(service, &self.connection)
            || lock(&owner.held).is_some()
        {
            return false;
        }
        lock(&owner.carried).as_ref().is_some_and(|carried| {
            carried.provider_account_id == self.account
                && matches!(&carried.sign_in,
                    CarriedSignIn::Tokens { workspace, access_token }
                        if workspace == &self.tokens.chatgpt_account_id
                            && is_same_token(access_token, &self.previous))
        })
    }

    async fn defer(
        self,
        service: Arc<CodexService>,
        _admission: LoginHold,
        generation: CredentialGeneration,
        cancel: CancellationToken,
    ) -> Result<(), CodexError> {
        let owner = &service.dependencies().switching;
        let Some(homes) = owner.renewer.get().and_then(CodexTokenRenewer::home_lock) else {
            return Ok(());
        };
        let disconnected = self.connection.disconnected();
        let ready = async {
            let (home, change) = owner
                .take_home_and_hand(&service, &homes, &self.account, CODEX_REQUEST_TIMEOUT)
                .await?;
            if !self.current(&service)
                || owner.generation(&self.account).await? != generation
                || !owner
                    .still_uses_token_home(&self.account, &self.folders)
                    .await?
            {
                return Ok(None);
            }
            let tokens = owner.read_token_login(&self.account, &self.folders).await?;
            Ok::<_, CodexError>(
                (tokens.chatgpt_account_id == self.tokens.chatgpt_account_id
                    && is_same_token(&tokens.access_token, &self.tokens.access_token))
                .then_some((home, change)),
            )
        };
        // Once the login starts, its typed receipt or its own deadline settles it.
        let (_home, change) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            () = disconnected.cancelled() => return Ok(()),
            () = tokio::time::sleep(CODEX_REQUEST_TIMEOUT) => return Ok(()),
            ready = ready => match ready? {
                Some(ready) => ready,
                None => return Ok(()),
            }
        };
        self.send(&service, change).await.map(drop)
    }

    async fn send(
        self,
        service: &Arc<CodexService>,
        _change: LoginChange<'_>,
    ) -> Result<bool, CodexError> {
        let owner = &service.dependencies().switching;
        let _registration = owner.reserve_login(&self.account).await?;
        let credential = CatalogCredential::for_hand(service, &self.account).await;
        self.folders
            .verify()
            .await
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        if !self.current(service) {
            return Ok(false);
        }
        owner.windows.close();
        let revision = owner.windows.revision();
        let connection = Arc::clone(&self.connection);
        let served = Arc::downgrade(service);
        let account = self.account;
        let workspace = self.tokens.chatgpt_account_id.clone();
        let renewed = self.tokens.access_token.clone();
        // Commit on the reader before it snapshots a subsequent refresh request.
        let receipt = compose_login(self.tokens)
            .hand(
                &self.connection,
                &LaunchFolders::registered(self.folders),
                Some(Box::new(move || {
                    let Some(service) = served.upgrade() else {
                        return false;
                    };
                    let owner = &service.dependencies().switching;
                    owner.windows.revision() == revision
                        && owner.serves_connection(&service, &connection)
                        && service.restart_rate_limits(|| {
                            owner.renew_carried_token(&account, &workspace, renewed, credential)
                        })
                })),
            )
            .await;
        owner.settle_login(receipt)?;
        service.confirm_login_settings(&self.connection).await;
        Ok(true)
    }
}
