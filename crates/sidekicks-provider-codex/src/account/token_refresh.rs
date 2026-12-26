//! The renewer the switching service's token refresh is answered through: Codex renews the refused
//! sign-in in that account's own home, on the service serving there or the transient one on the
//! `file` store that every act there shares, and the renewed tokens are read back from the home's
//! `auth.json`, judged against the token Codex refused. One renewal per account at a time, under
//! the home's hold, each asker meanwhile joining it, and none while a sign-in's flow runs in the
//! home: a refresh then waits for the flow to end and judges the sign-in it left; and the
//! refresh's answer, which carries the tokens.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use secrecy::SecretString;
use serde::Serialize;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::account::home_lock::{AccountHomeFlights, AccountHomeLock};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use crate::account::CodexAccountLegs;
use crate::account::auth_file::{
    CodexAuthTokens, is_same_token, read_codex_auth_tokens, serialize_secret,
};
use crate::auth_status::renew_codex_sign_in;
use crate::service::command::changed_command_home;
use crate::service::home::{CodexHomeKind, CodexServiceHome, resolve_codex_account_folders};
use crate::session::errors::CodexError;

/// How long the renewing read waits, Codex's own bound on an `account/read`: its refresh and the
/// retry after it run inside the read.
const CODEX_RENEWING_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// The renewals of one account's sign-in, at most one in flight per account; `None` where a
/// sign-in marked the home before the renewal took it, so nothing was judged.
pub(super) type CodexRenewalFlights = AccountHomeFlights<Option<JudgedRenewal>>;

/// A shared renewal only answers callers that had the same token refused.
#[derive(Clone)]
pub(super) struct JudgedRenewal {
    refused: SecretString,
    result: Result<CodexRenewal, CodexRenewalFailed>,
}

/// What a renewal in an account's home found.
#[derive(Clone)]
pub(crate) struct CodexRenewal {
    /// Only a changed, usable credential can be delivered.
    pub(crate) tokens: Option<CodexAuthTokens>,
    /// The same home may be renewed on another service before delivery.
    pub(crate) observation: Arc<CredentialObservation>,
}

/// Shared by all readers of one exact credential and its renewal outcome.
pub(crate) struct CredentialObservation {
    token: SecretString,
    /// The directories selected under the home's hold, checked again before delivery.
    pub(crate) folders: ProviderAccountFolders,
    /// A different credential, a failed renewal or removal invalidates an unsent answer.
    pub(crate) superseded: CancellationToken,
}

// A successful credential is retained only while a caller may deliver it.
// Remember a rejection until a change so another service cannot retry it.
enum HomeCredential {
    Usable(Weak<CredentialObservation>),
    Rejected(Arc<CredentialObservation>),
}

impl HomeCredential {
    fn active(&self) -> Option<Arc<CredentialObservation>> {
        match self {
            Self::Usable(delivering) => delivering.upgrade(),
            Self::Rejected(rejected) => Some(Arc::clone(rejected)),
        }
    }
}

/// A renewal that could not be judged: the home's lock was not registered, its `auth.json` could
/// not be read or held no `ChatGPT` sign-in, as after a sign-in that ended with none, or its
/// service could not start or answer.
#[derive(Clone, Debug, thiserror::Error)]
#[error("the sign-in in the Codex account's home could not be renewed")]
pub(crate) struct CodexRenewalFailed(#[source] Arc<DriverError>);

/// The switching service's renewer, holding the account legs weakly: the legs hold the switching
/// account it is attached to, so a strong hold would keep both alive for good.
#[derive(Clone)]
pub(crate) struct CodexTokenRenewer {
    legs: Weak<CodexAccountLegs>,
    observed: Arc<Mutex<HashMap<ProviderAccountId, HomeCredential>>>,
}

/// The answer to Codex's token refresh, `{accessToken, chatgptAccountId, chatgptPlanType}`,
/// borrowing the tokens so the access token leaves its wrapper only as the answer is encoded.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexTokenRefreshAnswer<'tokens> {
    #[serde(serialize_with = "serialize_secret")]
    access_token: &'tokens SecretString,
    chatgpt_account_id: &'tokens str,
    chatgpt_plan_type: Option<&'tokens str>,
}

impl CodexTokenRenewer {
    /// The renewer over the legs `legs` points at.
    pub(super) fn new(legs: Weak<CodexAccountLegs>) -> Self {
        Self {
            legs,
            observed: Arc::default(),
        }
    }

    /// A removed account no longer needs its last refused credential remembered.
    pub(crate) fn forget(&self, account: &ProviderAccountId) {
        let removed = lock(&self.observed).remove(account);
        if let Some(observation) = removed.and_then(|previous| previous.active()) {
            observation.superseded.cancel();
        }
    }

    /// Cancel outstanding deliveries under the home's sign-in hold. A refused
    /// sign-in can leave the same rejected credential on disk.
    pub(super) fn supersede_for_sign_in(&self, account: &ProviderAccountId) {
        let mut observed = lock(&self.observed);
        let Some(previous) = observed.remove(account) else {
            return;
        };
        if let HomeCredential::Rejected(rejected) = &previous {
            let current = Arc::new(CredentialObservation {
                token: rejected.token.clone(),
                folders: rejected.folders.clone(),
                superseded: CancellationToken::new(),
            });
            observed.insert(account.clone(), HomeCredential::Rejected(current));
        }
        drop(observed);
        if let Some(observation) = previous.active() {
            observation.superseded.cancel();
        }
    }

    /// A new launch cannot rely on its remembered token if another service
    /// has since rejected a different token in the same account's home.
    pub(crate) fn has_rejected_login(&self, account: &ProviderAccountId) -> bool {
        matches!(
            lock(&self.observed).get(account),
            Some(HomeCredential::Rejected(_))
        )
    }

    /// Observe the recorded result before an independent account read.
    pub(crate) fn observation(
        &self,
        account: &ProviderAccountId,
    ) -> Option<Arc<CredentialObservation>> {
        lock(&self.observed).get(account)?.active()
    }

    /// Resolve a login read without taking a second home lock beneath the service lock.
    /// A changed credential retires any older judgment. A newer concurrent observation
    /// takes precedence over an incompatible read.
    pub(crate) fn accepts_read(
        &self,
        account: &ProviderAccountId,
        prior: Option<&Arc<CredentialObservation>>,
        token: Option<&SecretString>,
    ) -> bool {
        let mut observed = lock(&self.observed);
        let Some(known) = observed.get(account) else {
            return prior.is_none();
        };
        let Some(current) = known.active() else {
            return prior.is_none();
        };
        if token.is_some_and(|token| is_same_token(token, &current.token)) {
            return matches!(known, HomeCredential::Usable(_));
        }
        if prior.is_none_or(|prior| !Arc::ptr_eq(prior, &current)) {
            return false;
        }
        observed.remove(account);
        drop(observed);
        current.superseded.cancel();
        true
    }

    /// Whether this exact credential was refused and could not be renewed.
    pub(crate) fn is_dead(&self, account: &ProviderAccountId, token: &SecretString) -> bool {
        matches!(
            lock(&self.observed).get(account),
            Some(HomeCredential::Rejected(dead)) if is_same_token(&dead.token, token)
        )
    }

    // Called under the home lock. Joining the same result must not invalidate
    // another caller, even when it started in another distribution.
    fn observe(
        &self,
        account: &ProviderAccountId,
        folders: ProviderAccountFolders,
        tokens: CodexAuthTokens,
        mut rejected: bool,
    ) -> CodexRenewal {
        let mut observed = lock(&self.observed);
        if let Some(known) = observed.get(account)
            && let Some(observation) = known.active()
            && is_same_token(&observation.token, &tokens.access_token)
        {
            // A new selection supersedes deliveries even for an unchanged token.
            // Reusing the same refused token cannot clear its rejection.
            let was_rejected = matches!(known, HomeCredential::Rejected(_));
            rejected |= was_rejected;
            if observation.folders == folders && rejected == was_rejected {
                return CodexRenewal {
                    tokens: (!rejected).then_some(tokens),
                    observation,
                };
            }
        }
        let observation = Arc::new(CredentialObservation {
            token: tokens.access_token.clone(),
            folders,
            superseded: CancellationToken::new(),
        });
        let current = if rejected {
            HomeCredential::Rejected(Arc::clone(&observation))
        } else {
            HomeCredential::Usable(Arc::downgrade(&observation))
        };
        let previous = observed.insert(account.clone(), current);
        drop(observed);
        if let Some(previous) = previous.and_then(|known| known.active()) {
            previous.superseded.cancel();
        }
        CodexRenewal {
            tokens: (!rejected).then_some(tokens),
            observation,
        }
    }

    /// Serializes a hand-back's credential read and login with the home's account acts.
    pub(crate) fn home_lock(&self) -> Option<Arc<AccountHomeLock>> {
        self.legs.upgrade()?.account_home_lock.port().cloned()
    }

    /// The owner of service registrations and binding moves for a hand-back.
    pub(crate) fn account_legs(&self) -> Option<Arc<CodexAccountLegs>> {
        self.legs.upgrade()
    }

    /// Judges `refused`, the access token Codex refused for `provider_account_id`, against that
    /// account's registered home, renewing the sign-in there when the home still holds it.
    /// Waits for a sign-in's flow running in the home to end, then joins a renewal in flight on
    /// the account, else waits for the home's hold, so a sign-in's new tokens are the answer. The
    /// caller bounds the wait. Fails as [`CodexRenewalFailed`] says, and once the legs are gone.
    pub(crate) async fn renew(
        &self,
        provider_account_id: ProviderAccountId,
        refused: SecretString,
    ) -> Result<CodexRenewal, CodexRenewalFailed> {
        let legs = self.legs.upgrade().ok_or_else(|| {
            CodexRenewalFailed::from(DriverError::Internal(
                "the Codex account legs were let go of".into(),
            ))
        })?;
        let home_lock = legs
            .account_home_lock
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let flights = legs
            .token_renewals
            .get_or_init(|| AccountHomeFlights::new(Arc::clone(home_lock)));
        loop {
            home_lock
                .wait_out_sign_in(&provider_account_id)
                .await
                .map_err(|_| changed_command_home())?;
            let renewing = Arc::clone(&legs);
            let marks = Arc::clone(home_lock);
            let renewer = self.clone();
            let account = provider_account_id.clone();
            let rejected = refused.clone();
            let judged = flights
                .run_when_free(provider_account_id.clone(), move || {
                    async move {
                        // Read under the home's hold, which a sign-in's start takes to mark it.
                        if marks.is_signing_in(&account) {
                            return None;
                        }
                        let result = renewing.judge_renewal(&renewer, &account, &rejected).await;
                        Some(JudgedRenewal {
                            refused: rejected,
                            result,
                        })
                    }
                    .boxed()
                })
                .await
                .map_err(|ended| DriverError::Internal(Box::new(ended)))?
                // Only joining an act that runs only on a free home answers none; no renewal is.
                .ok_or_else(|| {
                    CodexRenewalFailed::from(DriverError::Internal(
                        "the account's home was held by an act that runs only when it is free"
                            .into(),
                    ))
                })?;
            if let Some(judged) = judged
                && is_same_token(&refused, &judged.refused)
            {
                return judged.result;
            }
        }
    }
}

impl CodexAccountLegs {
    // Under the home's hold: the home's tokens where they are no longer the refused ones, with no
    // renewal; else the renewing read on the home's service, and the home's tokens again, the
    // sign-in dead where they are still the refused ones.
    async fn judge_renewal(
        &self,
        renewer: &CodexTokenRenewer,
        account: &ProviderAccountId,
        refused: &SecretString,
    ) -> Result<CodexRenewal, CodexRenewalFailed> {
        // The flight can outlive its caller and wait behind a removal or sign-in.
        // Resolve registration only after the flight owns the home.
        let (folders, kind) =
            resolve_codex_account_folders(&self.dependencies.provider_accounts, account).await?;
        if !matches!(kind, CodexHomeKind::Account(_)) {
            return Err(DriverError::Internal("The account no longer uses ChatGPT.".into()).into());
        }
        let before = read_home_sign_in(&folders).await?;
        if !is_same_token(&before.access_token, refused) || renewer.is_dead(account, refused) {
            return Ok(renewer.observe(account, folders, before, false));
        }
        let home = CodexServiceHome {
            codex_home: folders.configuration_folder.clone(),
            kind,
        };
        self.registry
            .read_on_home(home, &folders, |service| async move {
                renew_codex_sign_in(&*service.connection()?, CODEX_RENEWING_READ_TIMEOUT).await
            })
            .await?;
        let after = read_home_sign_in(&folders).await?;
        let rejected = is_same_token(&after.access_token, refused);
        Ok(renewer.observe(account, folders, after, rejected))
    }
}

impl<'tokens> From<&'tokens CodexAuthTokens> for CodexTokenRefreshAnswer<'tokens> {
    fn from(tokens: &'tokens CodexAuthTokens) -> Self {
        Self {
            access_token: &tokens.access_token,
            chatgpt_account_id: &tokens.chatgpt_account_id,
            chatgpt_plan_type: tokens.chatgpt_plan_type.as_deref(),
        }
    }
}

impl From<DriverError> for CodexRenewalFailed {
    fn from(error: DriverError) -> Self {
        Self(Arc::new(error))
    }
}

impl From<CodexError> for CodexRenewalFailed {
    fn from(error: CodexError) -> Self {
        Self::from(DriverError::from(error))
    }
}

// A renewal needs a ChatGPT sign-in in the selected home.
async fn read_home_sign_in(
    folders: &ProviderAccountFolders,
) -> Result<CodexAuthTokens, CodexRenewalFailed> {
    read_codex_auth_tokens(folders)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .ok_or_else(|| {
            CodexRenewalFailed::from(DriverError::Internal(
                "the Codex account's home holds no ChatGPT sign-in to renew".into(),
            ))
        })
}

#[cfg(test)]
mod tests;
