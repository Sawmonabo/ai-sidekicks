//! A launch owns its server until a later press or successful sign-out. The same generation
//! gates opening a listener, accepting a return and saving under the server's custody lock.

use std::collections::HashMap;
use std::sync::Arc;

use crate::sign_in::server::authority::SignInReview;
use rmcp::transport::auth::AuthorizationManager;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{AddressedServer, AttemptAuthorization, SignInService, SignInTarget};
use crate::oauth::redirect_receiver::{ATTEMPT_LIFETIME, RedirectListener, RedirectReceiver};
use crate::sign_in::address_digest::ServerAddressDigest;
use crate::sign_in::authorization_page::ScopeRetry;
use crate::sign_in::credential_store::SignInGeneration;
use crate::sign_in::redemption::AttemptRedemption;

/// The same press across discovery, registration, retries and provider fallback.
pub(in crate::sign_in) struct SignInPress<'a> {
    pub(in crate::sign_in) review: SignInReview,
    pub(in crate::sign_in) issuer: Option<String>,
    pub(in crate::sign_in) metadata_address: Option<reqwest::Url>,
    pub(in crate::sign_in) target: &'a SignInTarget,
    pub(in crate::sign_in) server: &'a AddressedServer,
    pub(in crate::sign_in) digest: &'a ServerAddressDigest,
    pub(in crate::sign_in) generation: SignInGeneration,
}

/// A launch that lost its turn before opening a page.
#[derive(Debug, thiserror::Error)]
#[error("this MCP sign-in ended before the browser opened")]
pub(in crate::sign_in) struct LaunchEnded;

/// The open attempts and the guards that close them.
#[derive(Default)]
pub(in crate::sign_in) struct Attempts {
    pub(super) by_server: HashMap<ServerAddressDigest, Waiting>,
    provider_flows: HashMap<ServerAddressDigest, (SignInGeneration, DropGuard)>,
    is_closed: bool,
}

/// A callback takes the authorization once. The listener stays replaceable until settlement.
pub(super) struct Waiting {
    generation: SignInGeneration,
    receiver: RedirectReceiver,
    attempt: Option<SignInAttempt>,
}

/// One own-client authorization, including its single retry without scopes.
pub(in crate::sign_in) struct SignInAttempt {
    pub(in crate::sign_in) client_idempotency_key: ClientUuid,
    pub(in crate::sign_in) review: SignInReview,
    pub(in crate::sign_in) manager: Arc<AuthorizationManager>,
    pub(in crate::sign_in) expected_state: String,
    pub(in crate::sign_in) scope_retry: Option<ScopeRetry>,
    _timer: DropGuard,
}

impl SignInService {
    /// Ends waiting attempts, provider flows and background work. Only still-waiting own-client
    /// attempts count as unfinished on the next launch.
    pub async fn close(&self) {
        self.revocations.token().cancel();
        let waiting = {
            let mut attempts = lock(&self.attempts);
            attempts.is_closed = true;
            attempts.provider_flows.clear();
            attempts
                .by_server
                .drain()
                .filter_map(|(digest, waiting)| waiting.attempt.map(|_| digest))
                .collect::<Vec<_>>()
        };
        for digest in waiting {
            self.mark_unfinished_logged(&digest).await;
        }
    }

    /// Replacing a waiting attempt marks nothing. The person is trying the same client again.
    pub(in crate::sign_in) async fn begin_press<'a>(
        &self,
        target: &'a SignInTarget,
        server: &'a AddressedServer,
        digest: &'a ServerAddressDigest,
    ) -> SignInPress<'a> {
        let generation = self.custody.begin_attempt(digest).await;
        self.end_replaced(digest);
        SignInPress {
            review: SignInReview {
                source: target.source.clone(),
                address: server.address.clone(),
                reads: Arc::clone(&self.owner_client_secrets),
            },
            issuer: None,
            metadata_address: None,
            target,
            server,
            digest,
            generation,
        }
    }

    /// Release only superseded listeners and flows, leaving a concurrent later launch intact.
    pub(in crate::sign_in) fn end_replaced(&self, digest: &ServerAddressDigest) {
        let mut attempts = lock(&self.attempts);
        let current = self.custody.generation(digest);
        if attempts
            .by_server
            .get(digest)
            .is_some_and(|waiting| waiting.generation != current)
        {
            attempts.by_server.remove(digest);
        }
        if attempts
            .provider_flows
            .get(digest)
            .is_some_and(|(id, _)| *id != current)
        {
            attempts.provider_flows.remove(digest);
        }
    }

    /// Keep a driver's cancellation guard only while this launch owns the server.
    pub(in crate::sign_in) fn keep_provider_flow(
        &self,
        press: &SignInPress<'_>,
        flow: DropGuard,
    ) -> Result<(), LaunchEnded> {
        let mut attempts = lock(&self.attempts);
        if attempts.is_closed || self.custody.generation(press.digest) != press.generation {
            return Err(LaunchEnded);
        }
        attempts
            .provider_flows
            .insert(press.digest.clone(), (press.generation, flow));
        Ok(())
    }

    /// Ends a provider flow without cancelling its successor.
    pub(in crate::sign_in) fn end_provider_flow(
        &self,
        digest: &ServerAddressDigest,
        generation: SignInGeneration,
    ) {
        let mut attempts = lock(&self.attempts);
        if attempts
            .provider_flows
            .get(digest)
            .is_some_and(|(id, _)| *id == generation)
        {
            attempts.provider_flows.remove(digest);
        }
    }

    /// Starts the receiver and timer for a launch that still owns the server.
    pub(super) fn open_attempt(
        self: &Arc<Self>,
        press: &SignInPress<'_>,
        authorization: AttemptAuthorization,
        listener: RedirectListener,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut attempts = lock(&self.attempts);
        let generation = press.generation;
        if attempts.is_closed || self.custody.generation(press.digest) != generation {
            return Err(Box::new(LaunchEnded));
        }
        let redemption = AttemptRedemption::new(
            Arc::downgrade(self),
            press.digest.clone(),
            generation,
            authorization.expected_issuer,
        );
        let receiver = listener.receive(authorization.expected_state.clone(), Arc::new(redemption));
        let attempt = SignInAttempt {
            client_idempotency_key: press.target.client_idempotency_key.clone(),
            review: press.review.clone(),
            manager: authorization.manager,
            expected_state: authorization.expected_state,
            scope_retry: authorization.scope_retry,
            _timer: self.start_timer(press.digest.clone(), generation),
        };
        attempts.by_server.insert(
            press.digest.clone(),
            Waiting {
                generation,
                receiver,
                attempt: Some(attempt),
            },
        );
        Ok(())
    }

    fn start_timer(
        self: &Arc<Self>,
        digest: ServerAddressDigest,
        generation: SignInGeneration,
    ) -> DropGuard {
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let service = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::select! {
                () = stopped.cancelled() => {}
                () = tokio::time::sleep(ATTEMPT_LIFETIME) => {
                    if let Some(service) = service.upgrade()
                        && service.finish_attempt(&digest, generation, true).is_some()
                    {
                        service.mark_unfinished_logged(&digest).await;
                    }
                }
            }
        });
        stop.drop_guard()
    }

    /// Update or take the pending authorization of this return only.
    pub(in crate::sign_in) fn change_attempt<T>(
        &self,
        digest: &ServerAddressDigest,
        generation: SignInGeneration,
        change: impl FnOnce(&mut Option<SignInAttempt>) -> Option<T>,
    ) -> Option<T> {
        let mut attempts = lock(&self.attempts);
        let waiting = attempts.by_server.get_mut(digest)?;
        if waiting.generation != generation || self.custody.generation(digest) != generation {
            return None;
        }
        change(&mut waiting.attempt)
    }

    /// Only an unclaimed return can expire. A claimed one is retired by settlement instead.
    pub(in crate::sign_in) fn finish_attempt(
        &self,
        digest: &ServerAddressDigest,
        generation: SignInGeneration,
        is_expiry: bool,
    ) -> Option<RedirectReceiver> {
        let mut attempts = lock(&self.attempts);
        let waiting = attempts.by_server.get(digest)?;
        if waiting.generation != generation
            || self.custody.generation(digest) != generation
            || waiting.attempt.is_some() != is_expiry
        {
            return None;
        }
        attempts
            .by_server
            .remove(digest)
            .map(|waiting| waiting.receiver)
    }
}
