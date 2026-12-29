//! The sign-in broker: runs a provider's own interactive sign-in in one account's home through
//! that provider's sign-in legs, and settles every attempt in exactly one end.
//!
//! - The arm is the one the request names, else the browser arm at this machine and the
//!   device-code arm from another device, whose browser cannot reach a callback here; another
//!   device naming the browser arm is refused.
//! - One attempt per account and one browser sign-in on this machine. A replacement asks the
//!   provider to cancel the previous flow and waits for settlement. Cancellation by replacement
//!   reports a failure without a reason. A provider that finished first keeps its actual result.
//!   A start waits for a switch or home reset to release the account.
//!   The account's home is held only while the flow starts and while the status read after it is
//!   stored, never across the person's round trip. A new account's id and home are minted at the
//!   start and held in memory; its row is written only once the status read after the flow names
//!   who signed in, with billing `unknown` and the kind of sign-in the read reports. Any other end
//!   writes no row. The broker removes the minted home after signing out a launched flow only
//!   once its writer has stopped. A sign-in on a registered account restores a missing home and
//!   keeps its row whatever the end, storing the status read it took and its kind of sign-in,
//!   unless the home's sign-in changed since the flow started (a reset or another credential),
//!   which fails the attempt with nothing written. A row written goes out as `accountChanged`
//!   before the attempt's end.
//! - Once the broker has stopped, a start answers that it ended before it reads or mints anything.
//! - Only typed fields leave: the reply's address, code and bound, `signInCodeRequested` and
//!   `signInCompleted`. No line of a provider's stream reaches a caller, except the words a failed
//!   end gives as its reason, which leave bounded with every address, code and credential
//!   replaced; a refused start's failure detail carries the provider's words too.
//! - A pasted code goes to the input of the attempt that waits for one and nowhere else.
//! - The registry stays un-evented: completion is a wire notification, never a session event.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_SIGN_IN_ATTEMPT_ID_MAX_LEN, PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN,
    ProviderAccountId, ProviderAccountNotification, ProviderSignInOutcome,
};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, ProviderAccountSignInAttemptCancelResponse,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::sign_in_attempt::{SignInAttemptCancelStatus, SignInCodeSubmitStatus};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::random_hex::random_hex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use self::attempt::{Reservation, abandon};
use self::opening::Opening;
use crate::account::credential_home::CredentialHome;
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::home_lock::{AccountHomeLock, SigningInMark};
use crate::account::registry::publication::AccountUpdate;
use crate::account::registry::{MintedAccount, ProviderAccountRegistry, RegisteredAccount};
use crate::driver::contract::account::{
    ProviderAccountLegs, ProviderSignInInput, ProviderSignInLegs,
};
use crate::driver::contract::error::DriverError;
use crate::voice::state::VoiceActivity;

mod arm;
mod attempt;
mod opening;

// The random bytes of a minted attempt id, written as hexadecimal.
const ATTEMPT_ID_BYTES: usize = 16;

/// One sign-in attempt's daemon-minted id.
type AttemptId = FreeFormText<PROVIDER_SIGN_IN_ATTEMPT_ID_MAX_LEN>;

/// The text a failed attempt's notification carries for the person.
type FailureReason = FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>;

/// Where a sign-in was started, which bounds the arm it may run on: a browser on another device
/// cannot reach a provider's callback on this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInOrigin {
    /// This machine's own client.
    ThisMachine,
    /// A linked device.
    AnotherDevice,
}

/// Where the account plane sends the wire-only notifications of `provider.account.subscribe`. It
/// never blocks or fails back into the plane, and keeps nothing.
pub trait ProviderAccountNotificationPublisher: Send + Sync {
    /// Broadcasts the cause with a changed account, or asks subscribers for a fresh snapshot.
    fn send_update(&self, update: AccountUpdate);

    /// Publishes one notification to the subscription's open streams.
    fn publish(&self, notification: ProviderAccountNotification) {
        self.send_update(AccountUpdate::Event(notification));
    }
}

/// Where an account the broker signed in goes to be observed from then on: the background
/// observer, which reads it on its schedule.
pub trait SignedInAccountWatcher: Send + Sync {
    /// Withdraw the previous login's window timer and wake, leaving its observation
    /// interval alone. A replacement login may still fail to name the account.
    fn invalidate_windows(&self, account_id: &ProviderAccountId);

    /// Starts observing `account`, which a sign-in just finished on; a failure is the watcher's
    /// to log.
    fn watch_signed_in(&self, account: &RegisteredAccount);

    /// Recheck the schedule when an admitted account's first read failed. A removed account
    /// or a newer setting must not be undone.
    fn recover_watch(&self, account_id: &ProviderAccountId);
}

/// The accounts with a sign-in, switch, session start, token replacement, reset or removal
/// in flight from start through settlement, one act per account at a time but for switches
/// and starts, which share one hold: each begins in the same step that finds the account free, so
/// none of them starts in a home another is using, and the observer reads none of them.
/// A reset or removal is refused while the account is held. Other operations wait
/// unless the sign-in could not confirm its writer stopped.
#[derive(Default)]
pub struct AccountsInFlight {
    // Only a change of credentials or a move of their users closes active media.
    voice: Weak<VoiceActivity>,
    // The accounts held.
    accounts: Mutex<HashSet<ProviderAccountId>>,
    // The broker's original attempts distinguish a temporary hold from a retained writer.
    attempts: Arc<Mutex<LiveAttempts>>,
    // Signaled each time an account is let go, so every wait for one tries again.
    freed: Notify,
}

/// One account's place in [`AccountsInFlight`], held by the act that began it and let go when
/// dropped.
pub struct InFlightGuard {
    accounts: Arc<AccountsInFlight>,
    account_id: ProviderAccountId,
}

/// Why a sign-in start, code submission or cancellation failed. A failed start admits
/// no new account. A possible writer keeps its reservation and any recovery mark.
#[derive(Debug, thiserror::Error)]
pub enum ProviderSignInError {
    /// The account is in use, so a reset or removal cannot begin.
    #[error("another operation is using this account")]
    InFlight,
    /// The previous attempt failed without proof that its writer stopped.
    #[error(transparent)]
    Unconfirmed(#[from] DomainError),
    /// No sign-in legs are registered for the provider.
    #[error("the provider's sign-in cannot be brokered")]
    Unsupported,
    /// The account signs in with a pasted key or token, which only a new one pasted replaces.
    #[error("the provider account's pasted key or token is replaced by pasting a new one")]
    PastedCredential,
    /// A sign-in from another device named the browser arm, whose callback that device's browser
    /// cannot reach.
    #[error("a browser sign-in cannot be finished from another device")]
    BrowserFromAnotherDevice,
    /// The system gave no random bytes for the attempt's id.
    #[error("the sign-in attempt's id could not be minted")]
    Mint(#[source] getrandom::Error),
    /// The account could not be read, or its home could not be made.
    #[error(transparent)]
    Registry(#[from] ProviderAccountRegistryError),
    /// The provider's flow could not start or take its input, or refused.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The broker had stopped, or the attempt's task ended before it answered whether the flow
    /// started.
    #[error("the sign-in's start ended without an answer")]
    StartEnded,
}

/// The sign-in broker over the registry and each provider's sign-in legs. Its attempts live in
/// memory and run on its own tracked tasks on the current tokio runtime, so it must run inside
/// one, and the daemon's stop ends them through [`Self::stop`].
pub struct ProviderSignInBroker {
    attempt: AttemptServices,
    // Cancel the current group before erase. A refused erase can open a new group
    // while the permanent service stop still cancels them all.
    starts: Mutex<CancellationToken>,
    legs: Arc<HashMap<ProviderId, Arc<dyn ProviderSignInLegs>>>,
}

/// What an attempt reaches beyond its own flow: the registry, each provider's account legs that
/// sign a new account's home out, the notification publisher, the watcher of a signed-in account,
/// the lock on account homes, the accounts in flight, the broker's live attempts, the tasks they
/// run on and the broker's stop.
#[derive(Clone)]
struct AttemptServices {
    registry: Arc<ProviderAccountRegistry>,
    account_legs: Arc<HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>>,
    publisher: Arc<dyn ProviderAccountNotificationPublisher>,
    watcher: Arc<dyn SignedInAccountWatcher>,
    home_lock: Arc<AccountHomeLock>,
    accounts_in_flight: Arc<AccountsInFlight>,
    attempts: Arc<Mutex<LiveAttempts>>,
    tasks: TaskTracker,
    // The permanent broker stop. An aborted erase must not release a possible writer.
    shutdown: CancellationToken,
    stopping: CancellationToken,
}

/// The attempts in flight, by id.
#[derive(Default)]
struct LiveAttempts {
    attempts: HashMap<AttemptId, LiveAttempt>,
    waiting: Vec<WaitingAttempt>,
    // Only the result needed by a racing Stop. Keep no challenge or account details.
    completed: VecDeque<(AttemptId, ProviderSignInOutcome)>,
}

/// A start reserves its order before the first account read or home creation.
struct WaitingAttempt {
    id: AttemptId,
    account: Option<ProviderAccountId>,
    browser: bool,
}

/// Releases a start's place on cancellation, failure, or successful reservation.
struct StartPlace {
    attempts: Arc<Mutex<LiveAttempts>>,
    accounts: Arc<AccountsInFlight>,
    id: AttemptId,
}

/// An attempt listed until settlement. A device-code attempt occupies only its account.
struct LiveAttempt {
    account_id: ProviderAccountId,
    // Removing this attempt drops the renewal barrier before the account guard wakes waiters.
    signing_in: Option<SigningInMark>,
    holds_browser: bool,
    is_replaced: bool,
    is_canceled_by_person: bool,
    stage: AttemptStage,
}

/// An attempt awaiting its account and, for an interactive browser login, the machine's browser.
struct StartingAttempt {
    attempt_id: AttemptId,
    provider: ProviderId,
    holds_browser: bool,
    account_id: ProviderAccountId,
    home: CredentialHome,
    minted: Option<MintedAccount>,
}

/// How a listed attempt takes a cancel.
enum CancelAsk {
    /// Its flow is starting; the cancel is sent once it has started.
    Deferred,
    /// Its flow runs; the cancel goes to its input.
    Send(Arc<dyn ProviderSignInInput>),
    /// It is settling or gone, and takes none.
    Ended,
}

/// How far a listed attempt has come.
enum AttemptStage {
    /// Its flow is starting; a cancel asked meanwhile is sent once it has started.
    Starting {
        /// Whether a cancel was asked before the flow started.
        is_cancel_asked: bool,
    },
    /// Its flow runs, taking a pasted code or a cancel through its input.
    Open {
        /// The flow's input.
        input: Arc<dyn ProviderSignInInput>,
        /// Whether the flow waits for a pasted code.
        is_waiting_for_code: bool,
    },
    /// The flow accepts no more input. Its home mark tells waiters when settlement
    /// cannot release the account or browser slot.
    Settling,
}

impl ProviderSignInBroker {
    /// Run each provider's sign-in through `legs` and store its result in `registry`
    /// under the account's hold on `home_lock`. If a provider launched in a new home
    /// that no row took, use `account_legs` to sign it out before removal. Hold the
    /// account in `accounts_in_flight` until settlement, sending its notifications
    /// to `publisher` and each signed-in account to `watcher`.
    pub fn new(
        registry: Arc<ProviderAccountRegistry>,
        legs: HashMap<ProviderId, Arc<dyn ProviderSignInLegs>>,
        account_legs: HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>,
        publisher: Arc<dyn ProviderAccountNotificationPublisher>,
        watcher: Arc<dyn SignedInAccountWatcher>,
        home_lock: Arc<AccountHomeLock>,
        accounts_in_flight: Arc<AccountsInFlight>,
    ) -> Self {
        let stopping = CancellationToken::new();
        Self {
            starts: Mutex::new(stopping.child_token()),
            attempt: AttemptServices {
                registry,
                account_legs: Arc::new(account_legs),
                publisher,
                watcher,
                home_lock,
                attempts: Arc::clone(&accounts_in_flight.attempts),
                accounts_in_flight,
                tasks: TaskTracker::new(),
                shutdown: stopping.clone(),
                stopping,
            },
            legs: Arc::new(legs),
        }
    }

    /// Writes `code` to the input of attempt `attempt_id` while it waits for one, and to nothing
    /// else; an attempt not waiting, ended or unknown answers `notFound` and nothing is written.
    /// An incomplete code answers `mismatched` without consuming the prompt. A failed write
    /// returns the driver's error.
    pub async fn submit_code(
        &self,
        attempt_id: &AttemptId,
        code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> Result<SignInCodeSubmitStatus, ProviderSignInError> {
        let destination;
        let write = {
            let mut live = lock(&self.attempt.attempts);
            match live
                .attempts
                .get_mut(attempt_id)
                .map(|attempt| &mut attempt.stage)
            {
                Some(AttemptStage::Open {
                    input,
                    is_waiting_for_code,
                }) if *is_waiting_for_code => {
                    destination = Arc::clone(input);
                    let Some(write) = destination.prepare_code(code) else {
                        return Ok(SignInCodeSubmitStatus::Mismatched);
                    };
                    *is_waiting_for_code = false;
                    write
                }
                Some(
                    AttemptStage::Starting { .. }
                    | AttemptStage::Open { .. }
                    | AttemptStage::Settling,
                )
                | None => return Ok(SignInCodeSubmitStatus::NotFound),
            }
        };
        write.await?;
        Ok(SignInCodeSubmitStatus::Submitted)
    }

    /// Ask the provider to stop. A provider that already finished can still be
    /// settling, or its final notification may be in transit. Report a known
    /// outcome so a caller retrying after a disconnect never repeats a success.
    /// Fails with the driver's error where the cancel could not be sent.
    pub async fn cancel(
        &self,
        attempt_id: &AttemptId,
    ) -> Result<ProviderAccountSignInAttemptCancelResponse, ProviderSignInError> {
        use ProviderAccountSignInAttemptCancelResponse as Response;

        let asked = lock(&self.attempt.attempts)
            .attempts
            .get_mut(attempt_id)
            .map(LiveAttempt::ask_cancel_for_person);
        let canceled = match asked {
            Some(CancelAsk::Deferred) => true,
            Some(CancelAsk::Send(input)) => {
                input.cancel().await? == SignInAttemptCancelStatus::Canceled
            }
            Some(CancelAsk::Ended) | None => false,
        };
        if canceled {
            return Ok(Response::Canceled {});
        }
        // A provider's cancel can race both completion and removal from the live set.
        let live = lock(&self.attempt.attempts);
        if let Some((_, outcome)) = live.completed.iter().find(|(id, _)| id == attempt_id) {
            return Ok(Response::Completed { outcome: *outcome });
        }
        if live.attempts.contains_key(attempt_id) {
            return Ok(Response::Settling {});
        }
        Ok(Response::NotFound {})
    }

    /// Stop accepting starts, cancel open flows and wait up to `bound` for settlement.
    /// A provider that already finished supplies the result even if Stop raced it.
    /// Unadmitted homes with unconfirmed writers retain their recovery marks.
    /// Returns whether all attempts settled.
    pub async fn stop(&self, bound: Duration) -> bool {
        self.attempt.shutdown.cancel();
        self.wait_for_accounts(bound).await
    }

    /// Drain account activity before the erase takes its inventory. A timeout
    /// resumes starts immediately. If a later check refuses the erase, the
    /// caller resumes starts through the returned action, subject to shutdown.
    pub async fn prepare_erase(
        self: &Arc<Self>,
        bound: Duration,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        lock(&self.starts).cancel();
        let broker = Arc::clone(self);
        let resume = move || *lock(&broker.starts) = broker.attempt.stopping.child_token();
        if self.wait_for_accounts(bound).await {
            return Some(Box::new(resume));
        }
        resume();
        None
    }

    async fn wait_for_accounts(&self, bound: Duration) -> bool {
        // Closing enables the empty notification. The tracker still counts work
        // admitted after a refused erase, including a subsequent shutdown.
        self.attempt.tasks.close();
        tokio::time::timeout(bound, self.attempt.tasks.wait())
            .await
            .is_ok()
    }

    /// Keep shutdown waiting while changing account homes or credentials.
    /// Fails with [`ProviderSignInError::StartEnded`] while erasing or shutting down.
    pub fn begin_account_change(&self) -> Result<TaskTrackerToken, ProviderSignInError> {
        let held = self.attempt.tasks.token();
        if lock(&self.starts).is_cancelled() {
            return Err(ProviderSignInError::StartEnded);
        }
        Ok(held)
    }
}

impl AccountsInFlight {
    /// Coordinate changes with the machine's existing voice owner.
    pub fn new(voice: &Arc<VoiceActivity>) -> Self {
        Self {
            voice: Arc::downgrade(voice),
            ..Self::default()
        }
    }

    /// While the switch excludes new starts, settle media following the previous default.
    /// A pinned sign-in and the destination account keep their existing operation.
    pub async fn changed_default(&self, provider: &ProviderId, destination: &ProviderAccountId) {
        if let Some(voice) = self.voice.upgrade()
            && let Err(error) = voice
                .finish_for(|_, binding| {
                    &binding.provider == provider
                        && !binding.pinned
                        && &binding.account_id != destination
                })
                .await
        {
            // Local media has ended even if the provider missed the stop. The new default
            // already committed, so continue the account move and never replay the change.
            tracing::warn!(
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "could not confirm the previous account's voice stop"
            );
        }
    }

    /// Whether an operation holds `account_id`.
    pub fn is_in_flight(&self, account_id: &ProviderAccountId) -> bool {
        lock(&self.accounts).contains(account_id)
    }

    /// Hold `account_id` until the guard is dropped. Returns `None` while the account is held.
    pub fn begin(self: &Arc<Self>, account_id: ProviderAccountId) -> Option<InFlightGuard> {
        if !lock(&self.accounts).insert(account_id.clone()) {
            return None;
        }
        Some(InFlightGuard {
            accounts: Arc::clone(self),
            account_id,
        })
    }

    /// Try to take the account, returning `None` only for a hold worth waiting on.
    /// A sign-in retained until shutdown refuses the operation instead.
    pub fn begin_or_wait(
        self: &Arc<Self>,
        account_id: &ProviderAccountId,
    ) -> Result<Option<InFlightGuard>, DomainError> {
        let guard = self.begin(account_id.clone());
        if guard.is_none() {
            lock(&self.attempts).check_available(Some(account_id), false)?;
        }
        Ok(guard)
    }

    /// Retry `take` on release or a retained writer. Return a refusal as soon as
    /// [`Self::begin_or_wait`] reports one. Dropping the wait leaves nothing behind.
    pub async fn take_when_free<Taken>(&self, mut take: impl FnMut() -> Option<Taken>) -> Taken {
        loop {
            let mut freed = std::pin::pin!(self.freed.notified());
            // Listening before the try, so an account let go just after it still wakes the wait.
            freed.as_mut().enable();
            if let Some(taken) = take() {
                return taken;
            }
            freed.await;
        }
    }
}

impl InFlightGuard {
    /// The registration held against another mutation.
    pub(crate) fn account_id(&self) -> &ProviderAccountId {
        &self.account_id
    }

    /// End the affected media before an exclusive writer can replace or remove this login.
    /// A failed stop prevents the change. Shared starts and moves never replace credentials.
    pub async fn before_credential_change(&self) -> Result<(), DriverError> {
        if let Some(voice) = self.accounts.voice.upgrade() {
            voice
                .finish_for(|_, binding| binding.account_id == self.account_id)
                .await?;
        }
        Ok(())
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        lock(&self.accounts.accounts).remove(&self.account_id);
        self.accounts.freed.notify_waiters();
    }
}

impl From<ProviderSignInError> for HandlerError {
    /// An account already in use refuses a reset or removal with
    /// `provider.account.signInInFlight`; a provider with no legs, the browser arm from another
    /// device and an account with a pasted key or token refuse
    /// `provider.account.signInUnsupported`; the registry's and the driver's failures answer as
    /// their own conversions say, and a failed mint is the daemon's.
    fn from(error: ProviderSignInError) -> Self {
        match error {
            ProviderSignInError::InFlight => Self::Refused(DomainError::new(
                "Another operation is using this account",
                RefusalCode::ProviderAccountSignInInFlight,
            )),
            ProviderSignInError::Unconfirmed(refusal) => Self::Refused(refusal),
            ProviderSignInError::Unsupported => Self::Refused(DomainError::new(
                "The provider's sign-in cannot be brokered",
                RefusalCode::ProviderAccountSignInUnsupported,
            )),
            ProviderSignInError::PastedCredential => Self::Refused(DomainError::new(
                "This account uses a pasted key or token; paste a new one to replace it",
                RefusalCode::ProviderAccountSignInUnsupported,
            )),
            ProviderSignInError::BrowserFromAnotherDevice => Self::Refused(DomainError::new(
                "A browser sign-in cannot be finished from another device; sign in with a device \
                 code instead",
                RefusalCode::ProviderAccountSignInUnsupported,
            )),
            ProviderSignInError::Registry(error) => error.into(),
            ProviderSignInError::Driver(error) => error.into(),
            error @ (ProviderSignInError::Mint(_) | ProviderSignInError::StartEnded) => {
                Self::Internal(Box::new(error))
            }
        }
    }
}

impl AttemptServices {
    // Lists `starting` and holds its account in flight until the attempt settles or its start
    // fails, once nothing is in its way: a switch onto the account or its home's reset is waited
    // out first, ending nothing, then each open attempt in the way is ended as replaced and waited
    // out until it has settled, and the account is taken in one hold of the live attempts, again
    // where another start took it first. Remove this request's minted home if its caller
    // leaves, the broker stops or a previous writer cannot be confirmed stopped.
    async fn reserve(
        &self,
        starting: StartingAttempt,
        opening: &mut Opening,
    ) -> Result<Reservation, ProviderSignInError> {
        let reserved = self
            .accounts_in_flight
            .take_when_free(|| self.reserve_or_replace(&starting));
        // The stop is checked first, so a start waiting as the broker stops starts nothing.
        let in_flight_guard = tokio::select! {
            biased;
            () = self.stopping.cancelled() => Err(ProviderSignInError::StartEnded),
            () = opening.closed() => Err(ProviderSignInError::StartEnded),
            in_flight_guard = reserved => in_flight_guard,
        };
        let StartingAttempt {
            attempt_id,
            provider,
            account_id,
            home,
            minted,
            ..
        } = starting;
        let in_flight_guard = match in_flight_guard {
            Ok(guard) => guard,
            Err(error) => {
                if let Some(minted) = minted {
                    abandon(&self.registry, minted, None).await;
                }
                return Err(error);
            }
        };
        Ok(Reservation {
            in_flight_guard,
            services: self.clone(),
            attempt_id,
            provider,
            account_id,
            home,
            minted,
            started: None,
            needs_resync: false,
        })
    }

    // Lists `starting` and puts its account in flight, in one hold of the live attempts, where
    // nothing is in its way, answering the account's guard; else ends each open attempt in its way
    // as replaced, the cancel sent on a task of its own, and answers `None`. While a switch onto
    // the account or its home's reset holds it, it answers `None` and ends nothing, so no attempt
    // is ended for a start that cannot yet take its account.
    fn reserve_or_replace(
        &self,
        starting: &StartingAttempt,
    ) -> Option<Result<InFlightGuard, ProviderSignInError>> {
        let mut live = lock(&self.attempts);
        // Check before canceling another flow, even while an earlier start is queued.
        if let Err(error) = live.check_available(Some(&starting.account_id), starting.holds_browser)
        {
            return Some(Err(error.into()));
        }
        // Two starts woken by the same release must reserve in request order.
        // Device-code starts on unrelated accounts proceed independently.
        for earlier in &live.waiting {
            if earlier.id == starting.attempt_id {
                break;
            }
            if (earlier.browser && starting.holds_browser)
                || earlier.account.as_ref() == Some(&starting.account_id)
            {
                return None;
            }
        }
        let is_held_by_attempt = live
            .attempts
            .values()
            .any(|attempt| attempt.account_id == starting.account_id);
        if !is_held_by_attempt && self.accounts_in_flight.is_in_flight(&starting.account_id) {
            return None;
        }
        if let Some(cancels) =
            live.replace_attempts_in_the_way(&starting.account_id, starting.holds_browser)
        {
            drop(live);
            for input in cancels {
                self.tasks.spawn(async move {
                    // The replaced attempt still settles once its flow ends on its own, which the
                    // start waits for.
                    if let Err(error) = input.cancel().await {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "a sign-in a newer start replaced was not canceled"
                        );
                    }
                });
            }
            return None;
        }
        let in_flight_guard = self.accounts_in_flight.begin(starting.account_id.clone())?;
        live.attempts.insert(
            starting.attempt_id.clone(),
            LiveAttempt {
                account_id: starting.account_id.clone(),
                signing_in: None,
                holds_browser: starting.holds_browser,
                is_replaced: false,
                is_canceled_by_person: false,
                stage: AttemptStage::Starting {
                    is_cancel_asked: false,
                },
            },
        );
        Some(Ok(in_flight_guard))
    }
}

impl Drop for StartPlace {
    fn drop(&mut self) {
        lock(&self.attempts)
            .waiting
            .retain(|start| start.id != self.id);
        self.accounts.freed.notify_waiters();
    }
}

impl LiveAttempts {
    fn check_available(
        &self,
        account: Option<&ProviderAccountId>,
        browser: bool,
    ) -> Result<(), DomainError> {
        for attempt in self.attempts.values() {
            if attempt.conflicts(account, browser)
                && let Some(mark) = &attempt.signing_in
            {
                mark.check_available()?;
            }
        }
        Ok(())
    }

    // Retain a full connection's worth of outcomes for racing requests. The
    // broker can forget older attempts without anyone inferring that they failed.
    fn remember(&mut self, id: AttemptId, outcome: ProviderSignInOutcome) {
        self.completed.push_front((id, outcome));
        self.completed.truncate(MAX_CALLS_IN_FLIGHT);
    }

    // Cancel each conflicting attempt once, even when multiple new starts are waiting for it.
    fn replace_attempts_in_the_way(
        &mut self,
        account_id: &ProviderAccountId,
        holds_browser: bool,
    ) -> Option<Vec<Arc<dyn ProviderSignInInput>>> {
        let mut is_in_the_way = false;
        let mut cancels = Vec::new();
        for attempt in self.attempts.values_mut() {
            if !attempt.conflicts(Some(account_id), holds_browser) {
                continue;
            }
            is_in_the_way = true;
            if std::mem::replace(&mut attempt.is_replaced, true) {
                continue;
            }
            match attempt.stage.ask_cancel() {
                CancelAsk::Send(input) => cancels.push(input),
                CancelAsk::Deferred | CancelAsk::Ended => {}
            }
        }
        is_in_the_way.then_some(cancels)
    }
}

impl LiveAttempt {
    fn conflicts(&self, account: Option<&ProviderAccountId>, browser: bool) -> bool {
        account == Some(&self.account_id) || (browser && self.holds_browser)
    }

    // Asks the attempt to end for the person's own cancel, noted where it takes one, so its end
    // reads canceled even where a newer start replaced it meanwhile.
    fn ask_cancel_for_person(&mut self) -> CancelAsk {
        let asked = self.stage.ask_cancel();
        match asked {
            CancelAsk::Deferred | CancelAsk::Send(_) => self.is_canceled_by_person = true,
            CancelAsk::Ended => {}
        }
        asked
    }
}

impl AttemptStage {
    // Asks the attempt at this stage to end as a cancel does: a starting flow is canceled once it
    // has started, a running one through its input, and a settling one takes none.
    fn ask_cancel(&mut self) -> CancelAsk {
        match self {
            Self::Starting { is_cancel_asked } => {
                *is_cancel_asked = true;
                CancelAsk::Deferred
            }
            Self::Open { input, .. } => CancelAsk::Send(Arc::clone(input)),
            Self::Settling => CancelAsk::Ended,
        }
    }
}

fn mint_attempt_id() -> Result<AttemptId, ProviderSignInError> {
    let id = random_hex(ATTEMPT_ID_BYTES).map_err(ProviderSignInError::Mint)?;
    Ok(AttemptId::new(id).expect("a hexadecimal id of a fixed length is an attempt id"))
}

fn failure_reason_text(reason: &'static str) -> FailureReason {
    FailureReason::new(reason.to_owned()).expect("a fixed failure reason is within its cap")
}

#[cfg(test)]
pub(crate) mod tests;
