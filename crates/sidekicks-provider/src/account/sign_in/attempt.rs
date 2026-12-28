//! One sign-in attempt from its reservation to its end: the account's slot and home held while
//! its flow starts, the flow run to its one end, and the end settled into the registry.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::sync::Arc;

use futures::StreamExt as _;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccountHealthState,
    ProviderAccountId, ProviderAccountNotification, ProviderAuthMode, ProviderSignInOutcome,
};
use sidekicks_contracts::provider::account::sign_in::{
    ProviderAccountSignInResponse, ProviderSignInArm,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::redaction::sanitize_sign_in_failure_reason;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::mutex_lock::lock;

use super::opening::Opening;
use super::{
    AttemptId, AttemptServices, AttemptStage, FailureReason, InFlightGuard, LiveAttempt,
    failure_reason_text,
};
use crate::account::credential_home::{CredentialHome, make_missing_credential_home};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::registry::publication::AccountUpdate;
use crate::account::registry::{
    HealthObservation, MintedAccount, ProviderAccountRegistry, RegisteredAccount,
};
use crate::driver::contract::account::{
    ObservedAccountIdentity, ProviderAccountLegs, ProviderSignInEnd, ProviderSignInHandle,
    ProviderSignInInput, ProviderSignInLegs, ProviderSignInObservation, ProviderSignInStart,
    SignInProgress,
};
use crate::driver::contract::error::bound_provider_words;

/// An account's sign-in slot and its listed attempt, held from the start until the attempt
/// settles. A failed attempt releases a minted home after its writer stops.
/// An unconfirmed writer keeps the reservation until shutdown and the mark for recovery.
pub(super) struct Reservation {
    /// The account held in flight until the attempt settles.
    pub(super) in_flight_guard: InFlightGuard,
    /// What the attempt reaches beyond its flow.
    pub(super) services: AttemptServices,
    /// The attempt.
    pub(super) attempt_id: AttemptId,
    /// The provider whose flow owns the attempt.
    pub(super) provider: ProviderId,
    /// The account it signs in.
    pub(super) account_id: ProviderAccountId,
    /// The account's home.
    pub(super) home: CredentialHome,
    /// A new account's minted id and home, until a row takes it or it is removed.
    pub(super) minted: Option<MintedAccount>,
    /// A registered account's credential selection at the start of the flow.
    pub(super) started: Option<Registration>,
    /// A committed row could not be published. End the stream only after the attempt's reply.
    pub(super) needs_resync: bool,
}

/// The sign-in kind may change only as a result of settling this attempt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Registration {
    generation: CredentialGeneration,
    mode: Option<ProviderAuthMode>,
}

impl From<&RegisteredAccount> for Registration {
    fn from(account: &RegisteredAccount) -> Self {
        Self {
            generation: account.credential_generation,
            mode: account.observed_auth_mode,
        }
    }
}

/// An open attempt, run to its one end on its own task; its reservation frees the account's slot
/// once the attempt has settled.
struct Attempt {
    reservation: Reservation,
}

impl Reservation {
    // Takes the account's home once a renewal running there has ended, marks it as signing in,
    // makes a registered account's home again where it went missing and notes its credential
    // generation, starts the flow on `arm` in it, lets the home go and answers whether the flow
    // started, then runs the attempt to its end. A caller that stopped waiting before the home
    // was free, or the broker's stop meanwhile, starts nothing. If the caller disappears
    // before the opening reply, cancel the flow and wait for its actual end.
    pub(super) async fn run_attempt(
        mut self,
        legs: Arc<dyn ProviderSignInLegs>,
        arm: ProviderSignInArm,
        mut opening: Opening,
    ) {
        let home_lock = Arc::clone(&self.services.home_lock);
        let stopping = self.services.stopping.clone();
        // The stop is checked first, so a start that arrives after it starts nothing.
        let hold = tokio::select! {
            biased;
            () = stopping.cancelled() => {
                self.release(false).await;
                return;
            }
            () = opening.closed() => {
                self.release(false).await;
                return;
            }
            hold = home_lock.hold(self.account_id.clone()) => hold,
        };
        self.with_attempt(|attempt| {
            attempt.signing_in = Some(home_lock.mark_signing_in(self.account_id.clone()));
        });
        if self.minted.is_none() {
            let registry = &self.services.registry;
            // Read under the hold, so a removal that took the home first leaves nothing to make,
            // and a home that went missing is made again before the flow starts in it.
            let read = match registry.read(self.account_id.clone()).await {
                Ok(account)
                    if account.provider == self.provider && !account.has_pasted_credential() =>
                {
                    make_missing_credential_home(registry, &account, &hold)
                        .await
                        .map(|home| (Registration::from(&account), home))
                }
                Ok(_) => Err(ProviderAccountRegistryError::NotFound),
                Err(error) => Err(error),
            };
            match read {
                Ok((started, home)) => {
                    self.started = Some(started);
                    self.home = home;
                }
                Err(error) => {
                    self.release(false).await;
                    drop(hold);
                    opening.fail(error.into());
                    return;
                }
            }
        }
        if let Err(error) = self.selected_home().await {
            self.release(false).await;
            opening.fail(error.into());
            return;
        }
        if opening.is_closed() || stopping.is_cancelled() {
            self.release(false).await;
            return;
        }
        // A native writer can change the login even if its opening challenge later
        // fails. Only an admitted launch on an existing account retires its media.
        if self.minted.is_none() {
            if let Err(error) = self.in_flight_guard.before_credential_change().await {
                self.release(false).await;
                opening.fail(error.into());
                return;
            }
            if opening.is_closed() || stopping.is_cancelled() {
                self.release(false).await;
                return;
            }
        }
        let cancellation = stopping.child_token();
        let mut start = ProviderSignInStart::new(cancellation.clone());
        let started = {
            let launching =
                legs.start_sign_in(self.account_id.clone(), self.home.clone(), arm, &mut start);
            tokio::pin!(launching);
            tokio::select! {
                result = &mut launching => result,
                () = opening.closed() => {
                    // The provider may already own a child or a pending login request.
                    cancellation.cancel();
                    launching.await
                }
            }
        };
        drop(hold);
        let ProviderSignInHandle {
            verification_uri,
            user_code,
            expires_at,
            is_browser_opened_by_provider,
            code_prompts,
            input,
            completion,
        } = match started {
            Ok(handle) => handle,
            Err(error) => {
                if let Some(settlement) = start.settlement {
                    self.with_attempt(|attempt| attempt.stage = AttemptStage::Settling);
                    self.invalidate().await;
                    opening.fail(error.into());
                    self.resync_failed_start();
                    if settlement.await.is_err() {
                        self.retain_until_shutdown().await;
                    } else {
                        self.release(true).await;
                    }
                    return;
                }
                if start.progress == SignInProgress::Finished {
                    // The provider may have saved credentials before returning a challenge.
                    // A new account can never be admitted without its write receipt.
                    if self.minted.is_some() {
                        self.discard_result(legs.as_ref()).await;
                    } else {
                        let _settled = self.observe(Some(legs.as_ref())).await;
                        self.resync_failed_start();
                    }
                }
                self.release(start.may_have_launched()).await;
                opening.fail(error.into());
                return;
            }
        };
        let input: Arc<dyn ProviderSignInInput> = Arc::from(input);
        let (attempt, is_cancel_asked) = self.open(Arc::clone(&input));
        let response = ProviderAccountSignInResponse {
            attempt_id: attempt.reservation.attempt_id.clone(),
            verification_uri,
            user_code,
            expires_at,
            is_browser_opened_by_provider,
        };
        let unheard = !opening.deliver(response, &stopping).await;
        if (is_cancel_asked || unheard)
            && let Err(error) = input.cancel().await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a sign-in canceled while it started was not canceled"
            );
        }
        attempt
            .run(legs, input, code_prompts, completion, unheard)
            .await;
    }

    // A failed launch has no SignInCompleted event to wait for.
    fn resync_failed_start(&self) {
        if self.needs_resync {
            self.services.publisher.send_update(AccountUpdate::Resync);
        }
    }

    fn with_attempt<T>(&self, update: impl FnOnce(&mut LiveAttempt) -> T) -> T {
        let mut live = lock(&self.services.attempts);
        let attempt = live
            .attempts
            .get_mut(&self.attempt_id)
            .expect("a reservation stays listed until released");
        update(attempt)
    }

    // No original channel remains to prove the writer stopped. The existing
    // broker worker keeps the slot and renewal barrier. Leave a minted home's
    // recovery mark intact instead of racing its writer with a logout.
    async fn retain_until_shutdown(self) {
        self.with_attempt(|attempt| {
            attempt
                .signing_in
                .as_ref()
                .expect("a possible writer still owns the home")
                .retain_until_shutdown();
        });
        self.services.accounts_in_flight.freed.notify_waiters();
        tracing::warn!("a sign-in could not confirm its writer stopped, retaining the home");
        self.services.shutdown.cancelled().await;
    }

    // A finished login may have waited for the home while a reset changed
    // its owner. Check the registration and both folders before using it.
    async fn selected_home(
        &self,
    ) -> Result<Option<RegisteredAccount>, ProviderAccountRegistryError> {
        let registry = &self.services.registry;
        if let Some(minted) = &self.minted {
            minted.check(registry).await?;
            return Ok(None);
        }
        let current = registry.read(self.account_id.clone()).await?;
        if current.provider != self.provider
            || self.started != Some(Registration::from(&current))
            || current.credential_home != self.home
        {
            return Err(ProviderAccountRegistryError::NotFound);
        }
        let data = registry.data_folder().to_path_buf();
        let descriptor = registry.provider_descriptor(&self.provider);
        run_on_blocking_thread(move || {
            if !current
                .credential_home
                .verify(&data, &current.account_id, descriptor)?
            {
                return Err(io::ErrorKind::NotFound.into());
            }
            Ok(Some(current))
        })
        .await
        .map_err(Into::into)
    }

    // Release any private provider result without opening an account.
    async fn discard_result(&self, legs: &dyn ProviderSignInLegs) {
        if let Err(error) = legs.finish_sign_in(self.account_id.clone(), None).await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the completed sign-in could not be released"
            );
        }
    }

    // A failed launch can leave provider credentials even if the challenge was unreadable.
    async fn release(mut self, launched: bool) {
        if let Some(minted) = self.minted.take() {
            let legs = launched.then_some(self.services.account_legs.as_ref());
            abandon(&self.services.registry, minted, legs).await;
        }
    }

    // Hands the listed attempt its flow's input, so a code submit and a cancel reach it, with
    // whether a cancel was asked while the flow started.
    fn open(self, input: Arc<dyn ProviderSignInInput>) -> (Attempt, bool) {
        let stage = AttemptStage::Open {
            input,
            is_waiting_for_code: false,
        };
        let started = self.with_attempt(|attempt| std::mem::replace(&mut attempt.stage, stage));
        let is_cancel_asked = matches!(
            started,
            AttemptStage::Starting {
                is_cancel_asked: true
            }
        );
        (Attempt { reservation: self }, is_cancel_asked)
    }
}

impl Attempt {
    // Reports each wait for a code until the flow ends, canceling it through `input` once the
    // broker stops, then settles the account and publishes the end's notification.
    async fn run(
        mut self,
        legs: Arc<dyn ProviderSignInLegs>,
        input: Arc<dyn ProviderSignInInput>,
        mut code_prompts: BoxStream<'static, ()>,
        mut completion: BoxFuture<'static, ProviderSignInEnd>,
        unheard: bool,
    ) {
        let stopping = self.reservation.services.stopping.clone();
        let mut is_stop_sent = false;
        let end = loop {
            tokio::select! {
                biased;
                end = &mut completion => break end,
                () = stopping.cancelled(), if !is_stop_sent => {
                    is_stop_sent = true;
                    if let Err(error) = input.cancel().await {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "a sign-in the daemon's stop canceled was not canceled"
                        );
                    }
                }
                Some(()) = code_prompts.next() => self.mark_waiting_for_code(),
            }
        };
        // Only a stopped flow can release the browser slot. No further input can reach it.
        let retain = matches!(end, ProviderSignInEnd::Unconfirmed { stopped: false });
        let is_replaced = self.reservation.with_attempt(|attempt| {
            attempt.holds_browser &= retain;
            attempt.stage = AttemptStage::Settling;
            // The person's own cancel wins over a replacement asked beside it.
            attempt.is_replaced && !attempt.is_canceled_by_person
        });
        // A provider may finish before cancel arrives. Keep a registered account's
        // actual state, but never admit a new account whose opening reply failed.
        let end = if matches!(end, ProviderSignInEnd::Finished)
            && unheard
            && self.reservation.minted.is_some()
        {
            self.reservation.discard_result(legs.as_ref()).await;
            ProviderSignInEnd::Canceled
        } else {
            end
        };
        let (outcome, failure_reason) = self.settle(legs.as_ref(), end, is_replaced).await;
        let Self { reservation } = self;
        let publisher = Arc::clone(&reservation.services.publisher);
        let attempt_id = reservation.attempt_id.clone();
        let account_id = reservation.account_id.clone();
        let needs_resync = reservation.needs_resync;
        // A cancel may arrive before the notification reaches its subscriber.
        lock(&reservation.services.attempts).remember(attempt_id.clone(), outcome);
        let retained = retain.then_some(reservation);
        publisher.publish(ProviderAccountNotification::SignInCompleted {
            attempt_id,
            account_id,
            outcome,
            failure_reason,
        });
        if needs_resync {
            publisher.send_update(AccountUpdate::Resync);
        }
        if let Some(reservation) = retained {
            reservation.retain_until_shutdown().await;
        }
    }

    fn mark_waiting_for_code(&self) {
        let services = &self.reservation.services;
        let attempt_id = &self.reservation.attempt_id;
        let is_live = match lock(&services.attempts)
            .attempts
            .get_mut(attempt_id)
            .map(|attempt| &mut attempt.stage)
        {
            Some(AttemptStage::Open {
                is_waiting_for_code,
                ..
            }) => {
                *is_waiting_for_code = true;
                true
            }
            Some(AttemptStage::Starting { .. } | AttemptStage::Settling) | None => false,
        };
        if is_live {
            services
                .publisher
                .publish(ProviderAccountNotification::SignInCodeRequested {
                    attempt_id: attempt_id.clone(),
                });
        }
    }

    // Takes the status read after a finished flow and writes what it found. A new account that
    // ends any other way retains its mark until its writer is confirmed stopped.
    // A failed flow's reason is the provider's own words where it gave any, every address, code
    // and credential in them replaced first. A flow ended by the cancel a newer start sent, where
    // it `is_replaced` and the person asked no cancel of their own, did not finish and carries no
    // reason; one that ended another way first settles as that end says.
    async fn settle(
        &mut self,
        legs: &dyn ProviderSignInLegs,
        end: ProviderSignInEnd,
        is_replaced: bool,
    ) -> (ProviderSignInOutcome, Option<FailureReason>) {
        let settled = match end {
            ProviderSignInEnd::Finished => {
                let (outcome, reason) = self.reservation.observe(Some(legs)).await;
                (outcome, reason.map(failure_reason_text))
            }
            ProviderSignInEnd::Unconfirmed { stopped } => {
                self.reservation.invalidate().await;
                if !stopped {
                    return (ProviderSignInOutcome::Failed, None);
                }
                (ProviderSignInOutcome::Failed, None)
            }
            ProviderSignInEnd::Failed { reason } => (
                ProviderSignInOutcome::Failed,
                reason.and_then(|words| {
                    bound_provider_words(&sanitize_sign_in_failure_reason(
                        words.as_str(),
                        PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN,
                    ))
                }),
            ),
            ProviderSignInEnd::Expired => (ProviderSignInOutcome::Expired, None),
            ProviderSignInEnd::Canceled if is_replaced => (ProviderSignInOutcome::Failed, None),
            ProviderSignInEnd::Canceled => (ProviderSignInOutcome::Canceled, None),
        };
        if let Some(minted) = self.reservation.minted.take() {
            let services = &self.reservation.services;
            abandon(&services.registry, minted, Some(&*services.account_legs)).await;
        }
        settled
    }
}

impl Reservation {
    // A possible credential change invalidates a registered identity. No result
    // can admit a new account or authorize another read while the writer may run.
    async fn invalidate(&mut self) {
        if self.minted.is_none() {
            let _invalidated = self.observe(None).await;
        }
    }

    // Reads who signed in and stores it under the home's hold: a new account's row only where the
    // provider named it, with billing `unknown` and the kind of sign-in read, and a registered
    // account's reading and kind always, unless its credential generation moved since the flow
    // started, publishing the row written. A written row takes the minted account, so its home
    // stays.
    async fn observe(
        &mut self,
        legs: Option<&dyn ProviderSignInLegs>,
    ) -> (ProviderSignInOutcome, Option<&'static str>) {
        // Record the broker's completion before waiting for the home and the status read.
        let completed_at = WireInstant::now();
        let reservation = self;
        let home_lock = Arc::clone(&reservation.services.home_lock);
        let hold = home_lock.hold(reservation.account_id.clone()).await;
        let account_changed = |error: ProviderAccountRegistryError| {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the provider account changed during sign-in"
            );
            (
                ProviderSignInOutcome::Failed,
                Some("The account changed during the sign-in"),
            )
        };
        if let Err(error) = reservation.selected_home().await {
            if let Some(legs) = legs {
                reservation.discard_result(legs).await;
            }
            return account_changed(error);
        }
        let reading = match legs {
            Some(legs) => {
                legs.finish_sign_in(
                    reservation.account_id.clone(),
                    Some(reservation.home.clone()),
                )
                .await
            }
            None => Ok(None),
        };
        let (observation, failure_reason) = match reading {
            Ok(Some(observation)) => (observation, "The provider did not name the account"),
            result => {
                if let Err(error) = result {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the status read after a sign-in failed"
                    );
                }
                // Completion itself invalidates old credentials. An unavailable read
                // cannot establish the new identity, the mode or even that it is signed in.
                let unavailable = ProviderSignInObservation {
                    health: HealthObservation {
                        state: ProviderAccountHealthState::Indeterminate,
                        observed_at: WireInstant::now(),
                    },
                    is_account_named: false,
                    observed_auth_mode: None,
                    identity: ObservedAccountIdentity::default(),
                    sign_in_needed_at_estimate: None,
                };
                (
                    unavailable,
                    "The account could not be checked after the sign-in",
                )
            }
        };
        let registry = &reservation.services.registry;
        let selected = match reservation.selected_home().await {
            Ok(account) => account,
            Err(error) => return account_changed(error),
        };
        let written = match &reservation.minted {
            Some(_) if !observation.is_account_named => None,
            Some(minted) => Some(
                registry
                    .admit_sign_in(minted, &completed_at, &observation)
                    .await,
            ),
            None => Some(
                registry
                    .record_sign_in(
                        selected
                            .as_ref()
                            .expect("a registered attempt selected its row"),
                        &completed_at,
                        &observation,
                    )
                    .await
                    .map(|_| ()),
            ),
        };
        if let Some(Ok(())) = &written {
            if observation.is_account_named {
                reservation.minted = None;
            }
            let publication = registry.publication().await;
            // A registered completion advances the generation even if the provider
            // could not name the account or the new row cannot be read.
            if selected.is_some() {
                reservation
                    .services
                    .watcher
                    .invalidate_windows(&reservation.account_id);
            }
            // A resync closes the subscription. Defer it until the terminal result has
            // reached the same broadcast, even for an attempt whose writer must be retained.
            match registry.read(reservation.account_id.clone()).await {
                Ok(account)
                    if account.provider == reservation.provider
                        && account.credential_home == reservation.home =>
                {
                    reservation
                        .services
                        .publisher
                        .send_update(publication.health(&account, observation.is_account_named));
                    if observation.is_account_named {
                        reservation.services.watcher.watch_signed_in(&account);
                    }
                }
                Ok(_) => reservation.needs_resync = true,
                Err(error) => {
                    reservation.needs_resync = true;
                    if observation.is_account_named
                        && !matches!(error, ProviderAccountRegistryError::NotFound)
                    {
                        reservation
                            .services
                            .watcher
                            .recover_watch(&reservation.account_id);
                    }
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the account could not be read for publication after sign-in"
                    );
                }
            }
        }
        // A known completion can wake renewal now. During invalidation the
        // reservation keeps this barrier until the original writer has stopped.
        if legs.is_some() {
            reservation.with_attempt(|attempt| drop(attempt.signing_in.take()));
        }
        drop(hold);
        match written {
            Some(Ok(())) if observation.is_account_named => {
                (ProviderSignInOutcome::Succeeded, None)
            }
            Some(Ok(())) | None => (ProviderSignInOutcome::Failed, Some(failure_reason)),
            Some(Err(error)) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a sign-in's account was not saved"
                );
                (
                    ProviderSignInOutcome::Failed,
                    Some("The account could not be saved after the sign-in"),
                )
            }
        }
    }
}

/// Has the home of an account no sign-in admitted signed out through its provider's entry in
/// `legs`, where they are given, and removed, keeping a failure in the service log.
pub(super) async fn abandon(
    registry: &ProviderAccountRegistry,
    minted: MintedAccount,
    legs: Option<&HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>>,
) {
    if let Err(error) = registry.abandon(minted, legs).await {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "a sign-in's minted home kept its mark; the next start clears it"
        );
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        lock(&self.services.attempts)
            .attempts
            .remove(&self.attempt_id);
    }
}
