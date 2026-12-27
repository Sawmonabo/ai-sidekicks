//! Refreshes are scoped to the specific service and primary connection.
//! Token renewal runs once per home. A later hand may supersede it before
//! delivery, so recheck under the login lock and keep it through the write.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_std::mutex_lock::lock;

use crate::account::auth_file::is_same_token;
use crate::server_requests::{CodexRefresh, CodexTokenRefresher};
use crate::service::command::catalog::CatalogCredential;
use crate::service::supervisor::CodexServiceId;
use crate::service::switching::{CarriedSignIn, CodexSwitchingAccount};
use crate::transport::connection::CodexAppServerConnection;

struct ServiceRefresh {
    switching: Arc<CodexSwitchingAccount>,
    service: CodexServiceId,
    dial: u64,
}

// The login that owned a refresh when Codex asked for it.
struct RequestedLogin {
    primary: Arc<CodexAppServerConnection>,
    account: ProviderAccountId,
    workspace: String,
    refused: SecretString,
    serial: u64,
}

impl CodexTokenRefresher for ServiceRefresh {
    fn refresh_tokens(
        self: Arc<Self>,
        previous_workspace: Option<&str>,
    ) -> BoxFuture<'static, Option<CodexRefresh>> {
        let login = self.requested_login(previous_workspace);
        async move { self.answer(login?).await }.boxed()
    }
}

impl ServiceRefresh {
    fn primary(&self) -> Option<Arc<CodexAppServerConnection>> {
        let service = lock(&self.switching.serving).upgrade()?;
        let connection = service.connection().ok()?;
        (service.id() == self.service
            && service.is_routed_dial(self.dial)
            && !connection.is_closed())
        .then_some(connection)
    }

    fn requested_login(&self, previous_workspace: Option<&str>) -> Option<RequestedLogin> {
        let primary = self.primary()?;
        let serial = self.switching.windows.revision();
        let carried = lock(&self.switching.carried);
        let account = carried.as_ref()?;
        let CarriedSignIn::Tokens {
            workspace,
            access_token,
        } = &account.sign_in
        else {
            return None;
        };
        if previous_workspace.is_some_and(|previous| previous != workspace) {
            return None;
        }
        Some(RequestedLogin {
            primary,
            account: account.provider_account_id.clone(),
            workspace: workspace.clone(),
            refused: access_token.clone(),
            serial,
        })
    }

    async fn answer(&self, login: RequestedLogin) -> Option<CodexRefresh> {
        let RequestedLogin {
            primary,
            account,
            workspace,
            refused,
            serial,
        } = login;
        let owner = &self.switching;
        if !Arc::ptr_eq(&self.primary()?, &primary) || owner.windows.revision() != serial {
            return None;
        }
        let renewer = owner.renewer.get()?;
        let renewal = renewer
            .renew(account.clone(), refused.clone())
            .await
            .inspect_err(|error| report_refusal(error))
            .ok()?;
        // A renewal can return a newer sign-in on the same workspace. Only its
        // confirmed delivery may move the service to that login.
        let service = lock(&owner.serving).upgrade()?;
        let credential = CatalogCredential::for_hand(&service, &account).await;
        let hand = Arc::clone(&owner.hands).lock_owned().await;
        // The renewal released its home before waiting for this service's login.
        // A changed directory cannot authorize even a rollback to the prior payer.
        renewal
            .observation
            .folders
            .verify()
            .await
            .inspect_err(|error| report_refusal(error))
            .ok()?;
        // A fresh sign-in elsewhere can supersede this judgment at the
        // account home, but the service still has its old refused credential.
        if renewal.tokens.is_none() {
            let mut carried = lock(&owner.carried);
            if let Some(login) = carried.as_mut()
                && login.provider_account_id == account
                && matches!(&login.sign_in, CarriedSignIn::Tokens { access_token, .. }
                    if is_same_token(access_token, &refused))
            {
                login.rejected = true;
            }
        }
        if !Arc::ptr_eq(&self.primary()?, &primary)
            || owner.windows.revision() != serial
            || renewal.observation.superseded.is_cancelled()
        {
            return None;
        }
        let (current, token) = owner.carried_token()?;
        if account != current {
            return None;
        }
        let token = token?;
        let disconnected = primary.disconnected();
        let withdrawn = lock(&owner.carried).as_ref()?.withdrawn.clone();
        match renewal.tokens {
            Some(tokens) => {
                // Another connection may have answered this very same renewal.
                if workspace != tokens.chatgpt_account_id
                    || is_same_token(&tokens.access_token, &refused)
                    || !is_same_token(&token, &refused)
                        && !is_same_token(&token, &tokens.access_token)
                {
                    return None;
                }
                let renewed = tokens.access_token.clone();
                let owner = Arc::clone(owner);
                Some(CodexRefresh {
                    tokens: Some(tokens),
                    disconnected,
                    withdrawn,
                    observation: renewal.observation,
                    delivered: Box::new(move || {
                        service.restart_rate_limits(|| {
                            owner.renew_carried_token(&account, &workspace, renewed, credential);
                        });
                        drop(hand);
                    }),
                })
            }
            None => {
                if !is_same_token(&token, &refused) {
                    return None;
                }
                let Some(rollback) =
                    owner.hand_back(&account, &primary, renewal.observation.superseded.clone())
                else {
                    tracing::warn!("a Codex token refresh was refused: its sign-in renews no more");
                    return None;
                };
                Some(CodexRefresh {
                    tokens: None,
                    disconnected,
                    withdrawn,
                    observation: renewal.observation,
                    delivered: Box::new(move || {
                        rollback();
                        drop(hand);
                    }),
                })
            }
        }
    }
}

impl CodexSwitchingAccount {
    /// Binds refresh authority to the service and the connection ticket it runs on.
    pub(in crate::service) fn refresher_for(
        self: &Arc<Self>,
        service: CodexServiceId,
        dial: u64,
    ) -> Arc<dyn CodexTokenRefresher> {
        Arc::new(ServiceRefresh {
            switching: Arc::clone(self),
            service,
            dial,
        })
    }
}

// Logs why a refresh was refused; no error here carries a token.
fn report_refusal(error: &(dyn Error + 'static)) {
    tracing::warn!(error, "a Codex token refresh was refused");
}
