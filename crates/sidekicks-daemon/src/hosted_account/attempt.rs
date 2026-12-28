//! One attempt at a time, with one issuer and proof key from start through verified commit.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use oauth2::{CsrfToken, PkceCodeChallenge};
use serde::de::DeserializeOwned;
use sidekicks_contracts::account::methods::AccountReadResponse;
use sidekicks_contracts::account::oauth::{
    OAuth32ByteValue, OAuthAuthorizationCodeGrant, OAuthAuthorizationCodeRequest, OAuthClientId,
    OAuthCodeChallengeMethodS256, OAuthCodeVerifier, OAuthPushedAuthorizationRequest,
    OAuthResponseTypeCode,
};
use sidekicks_contracts::account::sign_in::{
    AccountSelection, AccountSignInAddress, AccountSignInAttemptId, AccountSignInCodeSubmitRequest,
    AccountSignInFailureReason as Failure, AccountSignInLastAttempt, AccountSignInRequest,
    AccountSignInResponse, AccountSignInState, AccountSignInStep, AccountSignInWay,
};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::sign_in_attempt::{SignInAttemptCancelStatus, SignInCodeSubmitStatus};
use sidekicks_contracts::trust_statement::{ChannelPublicKey, MachineIdentityKey, TrustName};
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_contracts::webauthn::ceremony::{AccessToken, RefreshToken};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_mcp::oauth::dpop_proof::DpopKey;
use sidekicks_mcp::oauth::redirect_receiver::{
    ATTEMPT_LIFETIME, CallbackPath, REDEMPTION_BOUND, RedirectListener, RedirectReceiver,
};
use sidekicks_mcp::sign_in::registration::{RELAY_ADDRESS, RelayAddress};
use sidekicks_store::machine::hosted_account::record_hosted_sign_in;
use sidekicks_store::machine::identity_key::{
    IdentityKeyError, MachinePublicKeys, Rejoin, RejoinRequest,
};
use subtle::ConstantTimeEq as _;
use tokio::sync::{MutexGuard, OwnedMutexGuard, oneshot, watch};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

use super::callback_owner::CallbackOwner;
use super::credential_provider::SignedCalls;
use super::oauth_client::RelayOAuthClient;
use super::relay_tls::RelayTls;
use super::statements::{VerifiedTrust, verify_sign_in};
use super::token_trade::{AccountError, Credentials, KEY_ITEM, TOKEN_ITEM};
use super::{HostedSignIn, HostedSignInStart, PublishedAccount, Session, client_for};

mod link;

pub(super) struct Attempt {
    id: AccountSignInAttemptId,
    secret: Option<CodeGrant>,
    receiver: Option<RedirectReceiver>,
    _cancel: DropGuard,
}

// While replacing an attempt the old listener must close before the new one binds. If the RPC
// drops mid-setup, retire the old public state too, without publishing a transient sign-out.
struct ReplacedAttempt<'a> {
    state: &'a watch::Sender<PublishedAccount>,
    id: AccountSignInAttemptId,
    fallback: PublishedAccount,
}

impl Drop for ReplacedAttempt<'_> {
    fn drop(&mut self) {
        self.state.send_if_modified(|state| {
            if matches!(
                &state.account,
                AccountSignInState::SigningIn {attempt_id, ..}
                | AccountSignInState::Linking {attempt_id, ..} if *attempt_id == self.id
            ) {
                *state = self.fallback.clone();
                true
            } else {
                false
            }
        });
    }
}

struct Grant {
    origin: SiteOrigin,
    client: Arc<RelayOAuthClient>,
    key: Arc<DpopKey>,
    cancel: CancellationToken,
    rejoin: Option<Rejoin>,
}

struct CodeGrant {
    grant: Grant,
    request: OAuthPushedAuthorizationRequest,
    verifier: OAuthCodeVerifier,
}

impl HostedSignIn {
    /// Replaces a waiting attempt. A proposed issuer stays in memory until verification succeeds.
    pub(crate) async fn sign_in(
        self: &Arc<Self>,
        request: AccountSignInRequest,
        cancel: &CancellationToken,
    ) -> Result<AccountSignInResponse, HandlerError> {
        let mut session = self.begin(cancel).await?;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(HandlerError::Canceled),
            () = self.services.stop.cancelled() => Err(HandlerError::Canceled),
            result = self.start_attempt(&mut session, request) => result,
        }
    }

    async fn begin(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<MutexGuard<'_, Session>, HandlerError> {
        let mut session = cancel
            .run_until_cancelled(self.session.lock())
            .await
            .ok_or(HandlerError::Canceled)?;
        if cancel.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        if session.signed_in() {
            return Err(DomainError::new(
                "This computer is already signed in.",
                RefusalCode::AccountAlreadySignedIn,
            )
            .into());
        }
        // A queued sign-out belongs to the previous account. Finish publishing its
        // committed state under this lock even if the next caller goes away.
        self.flush_sign_out(&mut session)
            .await
            .map_err(HandlerError::Internal)?;
        Ok(session)
    }

    async fn start_attempt(
        self: &Arc<Self>,
        session: &mut Session,
        request: AccountSignInRequest,
    ) -> Result<AccountSignInResponse, HandlerError> {
        let origin = choose_origin(session, &request)?;
        let _replaced = self.replace_attempt(session);
        let grant = self.grant(session, origin);
        let listener = match request.way {
            AccountSignInWay::Browser => {
                match RedirectListener::bind(None, CallbackPath::Shared).await {
                    Ok(listener) => Some(listener),
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "the sign-in cannot listen on loopback, using the code page"
                        );
                        None
                    }
                }
            }
            AccountSignInWay::PastedCode => None,
        };
        let redirect = listener.as_ref().map_or_else(
            || grant.client.endpoint("/signed-in/code"),
            |listener| listener.redirect_address().url().clone(),
        );
        let mut code = match self.prepare_grant(request, grant, &redirect).await {
            Ok(grant) => grant,
            Err(reason) => return Ok(self.fail_start(session, reason)),
        };
        if !self.revocations.send_pending().await {
            return Ok(self.fail_start(session, Failure::CredentialStoreUnavailable));
        }
        let started = self.services.clock.now();
        let (url, lifetime) = match code.push().await {
            Ok(reply) => reply,
            Err(error) => {
                if let Some(refusal) = error.refusal() {
                    self.end_attempt(session, None);
                    return Err(refusal.into());
                }
                return Ok(self.fail_start(session, error.reason()));
            }
        };
        let grant = &code.grant;
        if self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let deadline = started + ATTEMPT_LIFETIME.min(Duration::from_secs(u64::from(lifetime)));
        let Some(authorization_url) = AccountSignInAddress::new(url.as_str()) else {
            return Ok(self.fail_start(session, Failure::Refused));
        };
        let Some(expires_at) = jiff::Timestamp::try_from(deadline)
            .ok()
            .and_then(WireInstant::from_timestamp)
        else {
            return Ok(self.fail_start(session, Failure::Refused));
        };
        let attempt_id = AccountSignInAttemptId::try_from(mint_uuid_v7())
            .expect("a minted UUID is an attempt id");
        let way = if listener.is_some() {
            AccountSignInWay::Browser
        } else {
            AccountSignInWay::PastedCode
        };
        let receiver = listener.map(|listener| {
            listener.receive(
                code.request.state.as_str().to_owned(),
                Arc::new(CallbackOwner {
                    service: Arc::downgrade(self),
                    attempt_id,
                    client: Arc::clone(&grant.client),
                    origin: grant.origin.clone(),
                    settled: std::sync::OnceLock::new(),
                }),
            )
        });
        let relay_origin = Some(grant.origin.clone());
        session.attempt = Some(Attempt {
            id: attempt_id,
            receiver,
            _cancel: grant.cancel.clone().drop_guard(),
            secret: Some(code),
        });
        self.schedule(session, Some(deadline));
        self.state
            .send_replace(session.published(AccountSignInState::SigningIn {
                relay_origin,
                attempt_id,
                way,
                authorization_url: authorization_url.clone(),
                expires_at: expires_at.clone(),
                step: AccountSignInStep::InBrowser,
            }));
        Ok(AccountSignInResponse::Started {
            attempt_id,
            authorization_url,
            expires_at,
        })
    }

    fn replace_attempt(self: &Arc<Self>, session: &mut Session) -> Option<ReplacedAttempt<'_>> {
        session.attempt.take().map(|previous| {
            self.schedule(session, None);
            ReplacedAttempt {
                state: &self.state,
                id: previous.id,
                fallback: session.state(None),
            }
        })
    }

    fn grant(&self, session: &Session, origin: SiteOrigin) -> Grant {
        let client =
            session.client.get().cloned().unwrap_or_else(|| {
                client_for(&origin, &self.services.clock, RelayTls::first_link())
            });
        Grant {
            origin,
            client,
            key: Arc::new(DpopKey::generate()),
            cancel: self.services.stop.child_token(),
            rejoin: None,
        }
    }

    async fn prepare_grant(
        &self,
        request: AccountSignInRequest,
        mut grant: Grant,
        redirect: &Url,
    ) -> Result<CodeGrant, Failure> {
        let keys = match self.services.identity.key().await {
            Err(IdentityKeyError::Lost | IdentityKeyError::Changed) => {
                self.services.identity.mint_again().await
            }
            result => result,
        }
        .map_err(|_error| Failure::CredentialStoreUnavailable)?;
        let keys = grant
            .enrollment(&self.services, keys, RejoinRequest::SignIn)
            .await?;
        let MachineIdentityKey::Ed25519 {
            public_key: identity_key,
        } = keys.identity_key;
        let ChannelPublicKey::X25519 {
            public_key: channel_key,
        } = keys.channel_key;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let pushed = OAuthPushedAuthorizationRequest {
            client_id: OAuthClientId::Value,
            response_type: OAuthResponseTypeCode::Value,
            redirect_uri: WebAddress::new(redirect.as_str()).ok_or(Failure::Refused)?,
            code_challenge: generated_text(challenge.as_str()),
            code_challenge_method: OAuthCodeChallengeMethodS256::Value,
            state: generated_text(CsrfToken::new_random_len(32).secret()),
            dpop_jkt: Some(generated_text(grant.key.thumbprint())),
            machine_id: self.services.machines.machine_id().clone(),
            previous_enrollment: grant.rejoin.as_ref().and_then(|item| {
                item.previous
                    .retained
                    .as_ref()
                    .map(|record| record.addition.clone())
            }),
            earlier_proposals: grant.rejoin.as_ref().and_then(Rejoin::earlier_proposals),
            identity_key,
            channel_key,
            machine_name: self.machine_name().await?,
            platform: super::HostedSignInStart::platform(),
            service_version: self.services.version.clone(),
            started_from: request.started_from,
        };
        Ok(CodeGrant {
            grant,
            request: pushed,
            verifier: generated_text(verifier.secret()),
        })
    }

    async fn machine_name(&self) -> Result<TrustName, Failure> {
        let machine_name = self
            .services
            .machines
            .read_local_name()
            .await
            .map_err(|_error| Failure::CredentialStoreUnavailable)?
            .ok_or(Failure::Refused)?;
        TrustName::new(machine_name).map_err(|_error| Failure::Refused)
    }

    fn fail_start(
        self: &Arc<Self>,
        session: &mut Session,
        reason: Failure,
    ) -> AccountSignInResponse {
        self.end_attempt(session, Some(AccountSignInLastAttempt::Failed { reason }));
        AccountSignInResponse::Failed { reason }
    }

    pub(super) fn end_attempt(
        self: &Arc<Self>,
        session: &mut Session,
        outcome: Option<AccountSignInLastAttempt>,
    ) {
        session.attempt = None;
        self.schedule(session, None);
        self.state.send_replace(session.state(outcome));
    }

    /// Canceling during redemption prevents the arriving grant from being kept.
    pub(crate) async fn cancel(
        self: &Arc<Self>,
        id: AccountSignInAttemptId,
    ) -> SignInAttemptCancelStatus {
        let mut session = self.session.lock().await;
        if !session.is_current(id) {
            return SignInAttemptCancelStatus::NotFound;
        }
        self.end_attempt(&mut session, None);
        SignInAttemptCancelStatus::Canceled
    }

    /// Only a paste for the waiting attempt can spend the verifier, even in browser mode.
    pub(crate) async fn submit(
        self: &Arc<Self>,
        request: AccountSignInCodeSubmitRequest,
    ) -> SignInCodeSubmitStatus {
        let mut session = self.session.lock().await;
        if self.services.stop.is_cancelled() {
            return SignInCodeSubmitStatus::NotFound;
        }
        let Some(secret) = session.waiting(request.attempt_id) else {
            return SignInCodeSubmitStatus::NotFound;
        };
        let Some((state, code)) = request.code.as_str().trim().split_once('.') else {
            return SignInCodeSubmitStatus::Mismatched;
        };
        if !bool::from(
            secret
                .request
                .state
                .as_str()
                .as_bytes()
                .ct_eq(state.as_bytes()),
        ) {
            return SignInCodeSubmitStatus::Mismatched;
        }
        self.redeem(&mut session, request.attempt_id, code.to_owned(), None);
        SignInCodeSubmitStatus::Submitted
    }

    pub(super) async fn returned(
        self: &Arc<Self>,
        id: AccountSignInAttemptId,
        result: Result<String, Failure>,
    ) -> Option<(RedirectReceiver, Result<(), Failure>)> {
        let mut session = self.session.lock().await;
        if self.services.stop.is_cancelled() {
            return None;
        }
        session.waiting(id)?;
        // Keep the receiving socket alive until its owner has handed the redirect to the browser.
        let receiver = session.attempt.as_mut()?.receiver.take()?;
        let outcome = match result {
            Err(reason) => {
                self.end_attempt(
                    &mut session,
                    Some(AccountSignInLastAttempt::Failed { reason }),
                );
                Err(reason)
            }
            Ok(code) => {
                let (browser, answer) = oneshot::channel();
                self.redeem(&mut session, id, code, Some(browser));
                drop(session);
                answer.await.ok()?
            }
        };
        Some((receiver, outcome))
    }

    fn redeem(
        self: &Arc<Self>,
        session: &mut Session,
        id: AccountSignInAttemptId,
        code: String,
        browser: Option<oneshot::Sender<Result<(), Failure>>>,
    ) {
        let pending = session
            .attempt
            .as_mut()
            .and_then(|attempt| attempt.secret.take())
            .expect("only the waiting attempt can claim its grant");
        self.state.send_modify(|state| {
            if let AccountSignInState::SigningIn { step, .. } = &mut state.account {
                *step = AccountSignInStep::Finishing;
            }
        });
        // The issuer may have issued a family even if the browser disconnects or the user cancels.
        let service = Arc::clone(self);
        self.finishing.spawn(async move {
            let outcome = service.finish(id, &pending, code).await;
            if let Err(reason) = outcome
                && !pending.grant.cancel.is_cancelled()
            {
                let mut session = service.session.lock().await;
                if session.is_current(id) {
                    service.end_attempt(
                        &mut session,
                        Some(AccountSignInLastAttempt::Failed { reason }),
                    );
                }
            }
            if let Some(browser) = browser {
                let _unheard = browser.send(outcome);
            }
        });
    }

    async fn finish(
        self: &Arc<Self>,
        id: AccountSignInAttemptId,
        pending: &CodeGrant,
        code: String,
    ) -> Result<(), Failure> {
        let grant = &pending.grant;
        let code: OAuth32ByteValue = serde_json::from_value(serde_json::Value::String(code))
            .map_err(|_error| Failure::Refused)?;
        let form = OAuthAuthorizationCodeRequest {
            grant_type: OAuthAuthorizationCodeGrant::Value,
            code,
            redirect_uri: pending.request.redirect_uri.clone(),
            client_id: OAuthClientId::Value,
            code_verifier: pending.verifier.clone(),
        };
        let started = self.services.clock.now();
        let deadline = Instant::now() + REDEMPTION_BOUND;
        let reply = grant
            .client
            .trade_code(&grant.key, &form)
            .await
            .map_err(|error| error.reason())?;
        let credentials = grant.credentials(
            reply.access_token.clone(),
            reply.refresh_token.clone(),
            started + Duration::from_secs(u64::from(reply.expires_in)),
        );
        let calls = credentials.calls.clone();
        let verification = verify_sign_in(
            &self.services,
            &calls,
            &grant.origin,
            &pending.request,
            &form,
            &reply,
            grant.rejoin.as_ref(),
        );
        self.accept(id, grant, credentials, deadline, verification)
            .await
    }

    async fn accept(
        self: &Arc<Self>,
        id: AccountSignInAttemptId,
        grant: &Grant,
        credentials: Credentials,
        deadline: Instant,
        verification: impl Future<Output = Result<(AccountReadResponse, VerifiedTrust<()>), Failure>>,
    ) -> Result<(), Failure> {
        let refresh_token = credentials.refresh_token.clone();
        let verified = tokio::select! {
            biased;
            () = grant.cancel.cancelled() => Err(Failure::Refused),
            result = timeout_at(deadline, verification) =>
                result.unwrap_or(Err(Failure::RelayUnreachable)),
        };
        let outcome = match verified {
            Ok((user, trust)) => {
                self.keep(id, grant, user, credentials, trust, deadline)
                    .await
            }
            Err(reason) => Err(reason),
        };
        if outcome.is_err() {
            // A slow revoke must not hold the browser past its deadline.
            let revocations = Arc::clone(&self.revocations);
            let client = Arc::clone(&grant.client);
            let origin = grant.origin.clone();
            self.finishing.spawn(async move {
                revocations
                    .revoke_failed_grant(&origin, &client, &refresh_token)
                    .await;
            });
        }
        outcome
    }

    async fn keep(
        self: &Arc<Self>,
        id: AccountSignInAttemptId,
        grant: &Grant,
        user: AccountReadResponse,
        credentials: Credentials,
        mut trust: VerifiedTrust<()>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let saving = tokio::select! {
            biased;
            () = grant.cancel.cancelled() => return Err(Failure::Refused),
            result = timeout_at(deadline, Arc::clone(&self.saving).lock_owned()) =>
                result.map_err(|_elapsed| Failure::CredentialStoreUnavailable)?,
        };
        let save = async {
            credentials.store(self.services.keychain.as_ref()).await?;
            Ok::<_, AccountError>(self.session.lock().await)
        };
        let saved = tokio::select! {
            biased;
            () = grant.cancel.cancelled() => Err("the sign-in was canceled".into()),
            result = timeout_at(deadline, save) => {
                result.unwrap_or_else(|elapsed| Err(Box::new(elapsed)))
            },
        };
        let mut session = match saved {
            Ok(session)
                if session.is_current(id)
                    && !grant.cancel.is_cancelled()
                    && session
                        .due
                        .is_some_and(|due| self.services.clock.now() < due)
                    && Instant::now() < deadline =>
            {
                session
            }
            Ok(_) => {
                self.remove_incomplete(saving);
                return Err(Failure::Refused);
            }
            Err(error) => {
                self.remove_incomplete(saving);
                if grant.cancel.is_cancelled() {
                    return Err(Failure::Refused);
                }
                tracing::error!(
                    error = error.as_ref() as &dyn std::error::Error,
                    "the sign-in could not be saved"
                );
                return Err(Failure::CredentialStoreUnavailable);
            }
        };
        // Enqueuing the transaction commits the decision. Once queued it can finish even if
        // its waiter drops, so follow the receipt to completion before releasing the lock.
        let opening = if let Some(rejoin) = &grant.rejoin {
            let account = AccountSelection {
                expected_relay_origin: grant.origin.clone(),
                expected_user_id: user.user_id,
            };
            match self
                .services
                .identity
                .install_rejoin(rejoin, &account, &mut trust.suffix)
                .await
            {
                Ok(opening) => opening,
                Err(error) => {
                    self.remove_incomplete(saving);
                    tracing::error!(
                        error = &error as &dyn std::error::Error,
                        "the verified machine keys could not be installed"
                    );
                    return Err(Failure::CredentialStoreUnavailable);
                }
            }
        } else {
            None
        };
        let record = match record_hosted_sign_in(
            &self.services.machines,
            &grant.origin,
            grant.client.tls.pin(),
            user,
            trust.suffix,
            opening,
        )
        .await
        {
            Ok(record) => record,
            Err(error) => {
                self.remove_incomplete(saving);
                tracing::error!(
                    error = &error as &dyn std::error::Error,
                    "the sign-in record could not be saved"
                );
                return Err(Failure::CredentialStoreUnavailable);
            }
        };
        if session.record.is_none()
            && let Err(error) =
                RELAY_ADDRESS.register(RelayAddress::new(grant.client.relay.clone()))
        {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "the saved relay address could not be registered"
            );
        }
        session.attempt = None;
        session.remote = super::RemoteGrant::new(&self.services, &record);
        if let Some(remote) = &mut session.remote {
            remote.publish(trust.head, trust.peers, trust.links, trust.key_replacements);
        }
        session.record = Some(record);
        session.client.get_or_init(|| {
            grant.client.tls.link(&self.services, &self.finishing);
            Arc::clone(&grant.client)
        });
        session.credentials = Some(credentials);
        self.renewed(&mut session);
        self.state.send_replace(session.state(None));
        Ok(())
    }

    fn remove_incomplete(&self, saving: OwnedMutexGuard<()>) {
        let keychain = Arc::clone(&self.services.keychain);
        self.finishing.spawn(async move {
            for item in [KEY_ITEM, TOKEN_ITEM] {
                if let Err(error) = keychain.remove(item).await {
                    tracing::error!(
                        error = &error as &dyn std::error::Error,
                        "an incomplete sign-in could not be removed"
                    );
                }
            }
            drop(saving);
        });
    }
}

impl Grant {
    async fn enrollment(
        &mut self,
        services: &HostedSignInStart,
        installed: MachinePublicKeys,
        request: RejoinRequest<'_>,
    ) -> Result<MachinePublicKeys, Failure> {
        let previous = services
            .machines
            .prior_enrollment(&self.origin, &installed)
            .await
            .map_err(|_error| Failure::CredentialStoreUnavailable)?;
        self.rejoin = services
            .identity
            .rejoin(previous, &self.origin, request)
            .await
            .map_err(|_error| Failure::CredentialStoreUnavailable)?;
        Ok(self
            .rejoin
            .as_ref()
            .map_or(installed, |item| item.keys.clone()))
    }

    fn credentials(
        &self,
        access_token: AccessToken,
        refresh_token: RefreshToken,
        expires_at: SystemTime,
    ) -> Credentials {
        Credentials {
            key: Arc::clone(&self.key),
            refresh_token,
            needs_write: false,
            trust_due: false,
            calls: SignedCalls::new(&self.client, &self.key, access_token),
            expires_at,
        }
    }
}

impl CodeGrant {
    async fn push(&mut self) -> Result<(Url, u32), super::oauth_client::RelayOAuthError> {
        let grant = &mut self.grant;
        let result = grant.client.push(&grant.key, &self.request).await;
        // A staged proposal may never have been confirmed. Only an explicit mismatch
        // permits starting the ordinary flow with the still-installed pair.
        if let Err(error) = &result
            && error.reason() == Failure::MachineKeyChanged
            && let Some(rejoin) = grant.rejoin.take()
        {
            let MachineIdentityKey::Ed25519 { public_key } = rejoin.previous.keys.identity_key;
            self.request.identity_key = public_key;
            let ChannelPublicKey::X25519 { public_key } = rejoin.previous.keys.channel_key;
            self.request.channel_key = public_key;
            self.request.previous_enrollment = None;
            self.request.earlier_proposals = None;
            return grant.client.push(&grant.key, &self.request).await;
        }
        result
    }
}

impl Session {
    fn is_current(&self, id: AccountSignInAttemptId) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(|attempt| attempt.id == id)
    }

    fn waiting(&self, id: AccountSignInAttemptId) -> Option<&CodeGrant> {
        self.attempt
            .as_ref()
            .filter(|attempt| attempt.id == id)?
            .secret
            .as_ref()
    }
}

fn generated_text<T: DeserializeOwned>(text: &str) -> T {
    serde_json::from_value(serde_json::Value::String(text.to_owned()))
        .expect("a generated base64url value has its contract length")
}

fn choose_origin(
    session: &Session,
    request: &AccountSignInRequest,
) -> Result<SiteOrigin, DomainError> {
    let Some(address) = &request.relay_address else {
        return session.origin().ok_or_else(|| {
            DomainError::new(
                "No relay address is configured.",
                RefusalCode::AccountRelayNotConfigured,
            )
        });
    };
    let address = address.as_str().trim();
    let address = if address.contains("://") {
        Cow::Borrowed(address)
    } else {
        Cow::Owned(format!("https://{address}"))
    };
    check_origin(session, parse_origin(&address)?)
}

fn parse_origin(address: &str) -> Result<SiteOrigin, DomainError> {
    let url = Url::parse(address).map_err(|_error| invalid_origin())?;
    if url.scheme() != "https"
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port() == Some(0)
        || address.contains('\\')
    {
        return Err(invalid_origin());
    }
    SiteOrigin::new(url.origin().ascii_serialization()).ok_or_else(invalid_origin)
}

fn check_origin(session: &Session, origin: SiteOrigin) -> Result<SiteOrigin, DomainError> {
    if session
        .record
        .as_ref()
        .is_some_and(|record| record.relay_origin != origin)
    {
        return Err(invalid_origin());
    }
    Ok(origin)
}

fn invalid_origin() -> DomainError {
    DomainError::new(
        "The relay address is invalid.",
        RefusalCode::AccountRelayAddressInvalid,
    )
}
