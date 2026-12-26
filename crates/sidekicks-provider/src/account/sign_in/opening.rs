//! Reserve sign-in order at dispatch. The worker owns any new home until the transport
//! confirms that it wrote the challenge, or the attempt cleans up after a lost reply.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::sign_in::{
    ProviderAccountSignInRequest, ProviderAccountSignInResponse, ProviderSignInArm,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::arm::resolve_sign_in_arm;
use super::{
    AttemptId, AttemptServices, ProviderSignInBroker, ProviderSignInError, SignInOrigin,
    StartPlace, StartingAttempt, WaitingAttempt, mint_attempt_id,
};
use crate::driver::contract::account::ProviderSignInLegs;

type Answer = Result<ProviderAccountSignInResponse, ProviderSignInError>;

/// A caller may leave before the challenge is ready or while its reply is in the outbox.
pub(super) struct Opening {
    answer: oneshot::Sender<Answer>,
    cancellation: CancellationToken,
    written: oneshot::Receiver<()>,
}

impl ProviderSignInBroker {
    /// Reserve the request's place before dispatch reads another message. Return a future
    /// for the challenge. A dropped future or a missing transport receipt cancels the flow.
    /// Fails on a refused arm, an unavailable provider or home, or a stopped broker.
    pub fn start_on_connection(
        &self,
        request: ProviderAccountSignInRequest,
        origin: SignInOrigin,
        cancellation: CancellationToken,
        written: oneshot::Receiver<()>,
    ) -> Result<BoxFuture<'static, Answer>, ProviderSignInError> {
        let _admission = self.begin_account_change()?;
        let mut services = self.attempt.clone();
        services.stopping = lock(&self.starts).clone();
        let (requested_arm, account) = match &request {
            ProviderAccountSignInRequest::Registered(registered) => {
                (registered.arm, Some(registered.account_id.clone()))
            }
            ProviderAccountSignInRequest::New(new) => (new.arm, None),
        };
        let arm = resolve_sign_in_arm(requested_arm, origin)?;
        let attempt_id = mint_attempt_id()?;
        let place = StartPlace {
            attempts: Arc::clone(&services.attempts),
            accounts: Arc::clone(&services.accounts_in_flight),
            id: attempt_id.clone(),
        };
        {
            let mut live = lock(&place.attempts);
            let browser = arm == ProviderSignInArm::Browser;
            live.check_available(account.as_ref(), browser)?;
            live.waiting.push(WaitingAttempt {
                id: attempt_id.clone(),
                account,
                browser,
            });
        }
        let (answer, answered) = oneshot::channel();
        let mut opening = Opening {
            answer,
            cancellation,
            written,
        };
        let providers = Arc::clone(&self.legs);
        self.attempt.tasks.spawn(async move {
            if services.stopping.is_cancelled() || opening.is_closed() {
                return;
            }
            let prepared = services.prepare(request, attempt_id, arm, &providers).await;
            let (starting, legs) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    drop(place);
                    opening.fail(error);
                    return;
                }
            };
            let reserved = services.reserve(starting, &mut opening).await;
            drop(place);
            match reserved {
                Ok(reservation) => reservation.run_attempt(legs, arm, opening).await,
                Err(error) => opening.fail(error),
            }
        });
        Ok(async move {
            answered
                .await
                .map_err(|_ended| ProviderSignInError::StartEnded)?
        }
        .boxed())
    }
}

impl AttemptServices {
    // Prepare the home before replacing any other flow. A failed creation leaves it intact.
    async fn prepare(
        &self,
        request: ProviderAccountSignInRequest,
        attempt_id: AttemptId,
        arm: ProviderSignInArm,
        providers: &HashMap<ProviderId, Arc<dyn ProviderSignInLegs>>,
    ) -> Result<(StartingAttempt, Arc<dyn ProviderSignInLegs>), ProviderSignInError> {
        let legs_of = |provider: &ProviderId| {
            providers
                .get(provider)
                .cloned()
                .ok_or(ProviderSignInError::Unsupported)
        };
        let (legs, account_id, provider, home, minted) = match request {
            ProviderAccountSignInRequest::Registered(registered) => {
                let account = self.registry.read(registered.account_id).await?;
                if account.has_pasted_credential() {
                    return Err(ProviderSignInError::PastedCredential);
                }
                (
                    legs_of(&account.provider)?,
                    account.account_id,
                    account.provider,
                    account.credential_home,
                    None,
                )
            }
            ProviderAccountSignInRequest::New(new) => {
                let legs = legs_of(&new.provider)?;
                let minted = self.registry.mint(new.provider).await?;
                (
                    legs,
                    minted.account_id().clone(),
                    minted.provider().clone(),
                    minted.home().clone(),
                    Some(minted),
                )
            }
        };
        let starting = StartingAttempt {
            attempt_id,
            provider,
            holds_browser: arm == ProviderSignInArm::Browser,
            account_id,
            home,
            minted,
        };
        Ok((starting, legs))
    }
}

impl Opening {
    /// Whether the caller has left before the provider starts.
    pub(super) fn is_closed(&self) -> bool {
        self.cancellation.is_cancelled() || self.answer.is_closed()
    }

    /// Wait for a dropped call or an explicit client cancellation.
    pub(super) async fn closed(&mut self) {
        tokio::select! {
            () = self.cancellation.cancelled() => {}
            () = self.answer.closed() => {}
        }
    }

    /// Return a startup failure even when a possible writer still holds the home.
    pub(super) fn fail(self, error: ProviderSignInError) {
        let _unheard = self.answer.send(Err(error));
    }

    /// Dropping the receipt withdraws a queued challenge from the gateway. Bound
    /// the hold even if a peer stops reading partway through the result.
    pub(super) async fn deliver(
        self,
        response: ProviderAccountSignInResponse,
        stopping: &CancellationToken,
    ) -> bool {
        if self.answer.send(Ok(response)).is_err() {
            return false;
        }
        tokio::select! {
            biased;
            written = self.written => written.is_ok(),
            () = self.cancellation.cancelled() => false,
            () = stopping.cancelled() => false,
            () = tokio::time::sleep(Duration::from_secs(30)) => false,
        }
    }
}
