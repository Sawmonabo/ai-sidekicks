//! Read each login from its registered home and keep credentials in memory.
//! An ambiguous login cannot authorize further requests until Codex confirms a hand.

use std::sync::Arc;

use secrecy::SecretString;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::{ProviderAccountFolders, read_current_account};
use sidekicks_std::mutex_lock::lock;

use super::{
    CarriedAccount, CarriedSignIn, CodexHandedLogin, CodexSwitchingAccount, PreparedLogin,
    compose_login,
};
use crate::account::api_key::read_codex_api_key;
use crate::account::auth_file::{CodexAuthTokens, is_same_token, read_codex_auth_tokens};
use crate::account::login::CodexLoginAccountParams;
use crate::service::command::catalog::CatalogCredential;
use crate::service::home::{CodexHomeKind, resolve_codex_account_folders};
use crate::service::process::LaunchFolders;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

impl CodexSwitchingAccount {
    /// Pick the pinned or carried account, falling back to the current account after
    /// a rejected login. Check before launch and again under the hand lock, before
    /// reading a credential. A selected start cannot supply a different payer.
    pub(in crate::service) async fn starting_account(
        &self,
        service: &CodexService,
        selected: Option<&ProviderAccountId>,
    ) -> Result<(ProviderAccountId, bool), CodexError> {
        let pinned = service.home().provider_account_id();
        let remembered = pinned.cloned().or_else(|| self.carried_account());
        if selected
            .zip(remembered.as_ref())
            .is_some_and(|(expected, actual)| expected != actual)
        {
            return Err(CodexError::Driver(crate::account::switch::changed_service()));
        }
        if let Some(account) = remembered {
            if pinned.is_some()
                || !self
                    .renewer
                    .get()
                    .is_some_and(|renewer| renewer.has_rejected_login(&account))
            {
                return Ok((account, true));
            }
            // An ordinary hand must forget a rejected login even if the current
            // account cannot be read. A selected preflight changes no service state.
            if selected.is_none() {
                self.carry_none();
            }
        }
        let account =
            read_current_account(&self.provider_accounts, crate::DESCRIPTOR.provider_id())
                .await
                .map_err(CodexError::Driver)?;
        if selected.is_some_and(|expected| expected != &account) {
            return Err(CodexError::Driver(crate::account::switch::changed_service()));
        }
        Ok((account, false))
    }

    /// Only the primary connection on this supervisor can change its payer.
    pub(super) fn serves_connection(
        &self,
        service: &CodexService,
        connection: &CodexAppServerConnection,
    ) -> bool {
        self.is_serving(service) && service.is_current_connection(connection)
    }

    /// A login's answer: one written and never answered may have landed or not, so the service's
    /// account is unknown and carried as none, which the next hand at a start or session start
    /// replaces; any other failure leaves the account carried as it was.
    pub(super) fn settle_login<Answer>(
        &self,
        answer: Result<Answer, CodexError>,
    ) -> Result<Answer, CodexError> {
        if let Err(CodexError::Unanswered { .. }) = &answer {
            self.carry_none();
        }
        answer
    }

    /// A hand's login answer, settled as [`Self::settle_login`] settles it, except that one failed
    /// after the service was signed out for it leaves the service signed out, so it carries none.
    pub(super) fn settle_handed_login<Answer>(
        &self,
        answer: Result<Answer, CodexError>,
        is_signed_out: bool,
    ) -> Result<Answer, CodexError> {
        if is_signed_out && answer.is_err() {
            self.carry_none();
        }
        self.settle_login(answer)
    }

    /// Carries no account, the service's being unknown or signed out.
    pub(super) fn carry_none(&self) {
        let mut carried = lock(&self.carried);
        let before = carried.take();
        lock(&self.switches).note(before.as_ref(), None);
    }

    /// Return only the login actually handed to this service. The account can already
    /// be signed in again elsewhere while this process is still busy.
    pub(in crate::service) fn quota_login(
        &self,
        account: &ProviderAccountId,
    ) -> Option<(Arc<CatalogCredential>, Option<String>)> {
        let current = lock(&self.carried);
        let login = current
            .as_ref()
            .filter(|login| !login.rejected && &login.provider_account_id == account)?;
        let workspace = match &login.sign_in {
            CarriedSignIn::Tokens { workspace, .. } => Some(workspace.clone()),
            CarriedSignIn::ApiKey => None,
        };
        Some((Arc::clone(login.credential.as_ref()?), workspace))
    }

    /// A key hand may need to restore this account after signing it out.
    pub(super) fn carried_workspace(&self) -> Option<(ProviderAccountId, String)> {
        let current = lock(&self.carried);
        let carried = current.as_ref()?;
        let CarriedSignIn::Tokens { workspace, .. } = &carried.sign_in else {
            return None;
        };
        Some((carried.provider_account_id.clone(), workspace.clone()))
    }

    /// The account carried and the access token last handed it, the one Codex refuses; `None` for
    /// the token where the account was handed its API key.
    pub(super) fn carried_token(&self) -> Option<(ProviderAccountId, Option<SecretString>)> {
        lock(&self.carried).as_ref().map(|carried| {
            let access_token = match &carried.sign_in {
                CarriedSignIn::Tokens { access_token, .. } => Some(access_token.clone()),
                CarriedSignIn::ApiKey => None,
            };
            (carried.provider_account_id.clone(), access_token)
        })
    }

    /// Keeps `access_token` as the token last handed where `provider_account_id` is still carried
    /// on its tokens.
    pub(super) fn renew_carried_token(
        &self,
        provider_account_id: &ProviderAccountId,
        workspace: &str,
        access_token: SecretString,
        credential: Option<Arc<CatalogCredential>>,
    ) -> bool {
        if let Some(CarriedAccount {
            sign_in:
                CarriedSignIn::Tokens {
                    workspace: previous,
                    access_token: handed,
                    ..
                },
            rejected,
            credential: original,
            ..
        }) = lock(&self.carried)
            .as_mut()
            .filter(|carried| carried.provider_account_id == *provider_account_id)
        {
            if previous.as_str() != workspace {
                return false;
            }
            *handed = access_token;
            *original = credential;
            *rejected = false;
            return true;
        }
        false
    }

    /// What `provider_account_id`'s account is handed: its sealed API key where it signs in with
    /// one, else its home's `ChatGPT` tokens. Its home is resolved first, so an account that is not
    /// registered or has no home is refused as such. Fails as how it signs in, its home's sign-in
    /// or its key cannot be read, and refuses `provider.account.notAuthenticated` where the one it
    /// signs in with is missing.
    pub(super) async fn read_login(
        &self,
        service: &CodexService,
        provider_account_id: &ProviderAccountId,
    ) -> Result<
        (
            LaunchFolders,
            CodexHandedLogin,
            Option<Arc<CatalogCredential>>,
        ),
        CodexError,
    > {
        let credential = CatalogCredential::for_hand(service, provider_account_id).await;
        let (folders, kind) =
            resolve_codex_account_folders(&self.provider_accounts, provider_account_id)
                .await
                .map_err(CodexError::Driver)?;
        let login = if matches!(kind, CodexHomeKind::ApiKeyAccount(_)) {
            let key = read_codex_api_key(&self.provider_accounts, provider_account_id).await?;
            folders
                .verify()
                .await
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
            CodexHandedLogin::ApiKey(key)
        } else {
            let tokens = self.read_token_login(provider_account_id, &folders).await?;
            CodexHandedLogin::Tokens(tokens)
        };
        Ok((LaunchFolders::Account(folders, None), login, credential))
    }

    /// A catalog command would read this home, while the service uses the handed login.
    /// Do not supplement its model list if those sign-ins disagree.
    pub(in crate::service) async fn matches_workspace(
        &self,
        account: &ProviderAccountId,
        folders: &ProviderAccountFolders,
    ) -> Result<bool, CodexError> {
        let Some(tokens) = self.read_home_tokens(account, folders).await? else {
            return Ok(false);
        };
        Ok(lock(&self.carried).as_ref().is_some_and(|current| {
            &current.provider_account_id == account
                && matches!(&current.sign_in,
                    CarriedSignIn::Tokens { workspace, access_token }
                        if workspace == &tokens.chatgpt_account_id
                            && is_same_token(access_token, &tokens.access_token))
        }))
    }

    /// A token login requires a live sign-in in the selected account home.
    pub(super) async fn read_token_login(
        &self,
        account: &ProviderAccountId,
        folders: &ProviderAccountFolders,
    ) -> Result<CodexAuthTokens, CodexError> {
        self.read_home_tokens(account, folders)
            .await?
            .ok_or_else(|| {
                CodexError::Driver(DriverError::from(DomainError::new(
                    "The Codex account needs to sign in again.",
                    RefusalCode::ProviderAccountNotAuthenticated,
                )))
            })
    }

    /// A delayed read may proceed only for the same registered home and login kind.
    pub(super) async fn still_uses_token_home(
        &self,
        account: &ProviderAccountId,
        folders: &ProviderAccountFolders,
    ) -> Result<bool, CodexError> {
        let (current, kind) = resolve_codex_account_folders(&self.provider_accounts, account)
            .await
            .map_err(CodexError::Driver)?;
        Ok(current == *folders && matches!(kind, CodexHomeKind::Account(_)))
    }

    /// An account read can observe a fresh login ahead of an older refresh reply.
    pub(super) async fn read_home_tokens(
        &self,
        account: &ProviderAccountId,
        folders: &ProviderAccountFolders,
    ) -> Result<Option<CodexAuthTokens>, CodexError> {
        let renewer = self.renewer.get();
        for first in [true, false] {
            let before = renewer.and_then(|owner| owner.observation(account));
            // Retry once against the original home after a concurrent change.
            if !first && !self.still_uses_token_home(account, folders).await? {
                return Ok(None);
            }
            let tokens = read_codex_auth_tokens(folders)
                .await
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
            let token = tokens.as_ref().map(|tokens| &tokens.access_token);
            if renewer.is_none_or(|owner| owner.accepts_read(account, before.as_ref(), token)) {
                return Ok(tokens);
            }
            if let Some(token) = token
                && renewer.is_some_and(|owner| owner.is_dead(account, token))
            {
                break;
            }
        }
        Ok(None)
    }

    /// `login` ready to send. Codex refuses a key while handed tokens are active, so a key's
    /// service is signed out first unless it carries an account on a key. A service carrying none
    /// is signed out unread, a sign-out of a signed-out service changing nothing, since a read on a
    /// token Codex refuses asks for a refresh that waits on this hand. The sign-out leaves the
    /// handed tokens unrevoked. Fails as the sign-out does.
    pub(super) async fn prepare_login(
        &self,
        connection: &CodexAppServerConnection,
        login: CodexHandedLogin,
    ) -> Result<PreparedLogin, CodexError> {
        match login {
            CodexHandedLogin::Tokens(tokens) => Ok(PreparedLogin {
                sign_in: CarriedSignIn::Tokens {
                    workspace: tokens.chatgpt_account_id.clone(),
                    access_token: tokens.access_token.clone(),
                },
                params: compose_login(tokens),
                is_signed_out: false,
            }),
            CodexHandedLogin::ApiKey(api_key) => {
                let is_clear = matches!(self.carried_token(), Some((_, None)));
                if !is_clear {
                    self.settle_login(connection.log_out(&self.withdrawing, None).await)?;
                }
                Ok(PreparedLogin {
                    params: CodexLoginAccountParams::ApiKey { api_key },
                    sign_in: CarriedSignIn::ApiKey,
                    is_signed_out: !is_clear,
                })
            }
        }
    }
}
