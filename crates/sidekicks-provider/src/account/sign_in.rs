//! The sign-in broker: runs a provider's own interactive sign-in in one account's home through
//! that provider's sign-in legs, and settles every attempt in exactly one end.
//!
//! - The arm is the one the request names, else the browser arm at this machine and the
//!   device-code arm from another device, whose browser cannot reach a callback here; another
//!   device naming the browser arm is refused.
//! - One attempt per account and one browser sign-in on this machine. A new browser sign-in
//!   ends an open one through its provider's own cancel, which settles it as failed with no reason, and
//!   starts once it has settled; a start that meets a switch onto the account or its home's reset
//!   waits for it to let the account go. Nothing refuses a start for either.
//!   The account's home is held only while the flow starts and while the status read after it is
//!   stored, never across the person's round trip. A new account's id and home are minted at the
//!   start and held in memory; its row is written only once the status read after the flow names
//!   who signed in, with billing `unknown` and the kind of sign-in the read reports. Any other end
//!   has the minted home removed, signed out first where its flow showed an address, and writes no
//!   row. A sign-in on a registered account makes its home again first where it went missing, and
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

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_SIGN_IN_ATTEMPT_ID_MAX_LEN, PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN,
    ProviderAccountId, ProviderAccountNotification,
};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, ProviderAccountSignInRequest, ProviderAccountSignInResponse,
    ProviderSignInArm,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::sign_in_attempt::{SignInAttemptCancelStatus, SignInCodeSubmitStatus};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::random_hex::random_hex;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use self::arm::resolve_sign_in_arm;
use self::attempt::{Reservation, abandon};
use crate::account::credential_home::CredentialHome;
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::home_lock::AccountHomeLock;
use crate::account::registry::{MintedAccount, ProviderAccountRegistry, RegisteredAccount};
use crate::driver::contract::account::{
    ProviderAccountLegs, ProviderSignInInput, ProviderSignInLegs,
};
use crate::driver::contract::error::DriverError;

mod arm;
mod attempt;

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
    /// Publishes one notification to the subscription's open streams.
    fn publish(&self, notification: ProviderAccountNotification);
}

/// Where an account the broker signed in goes to be observed from then on: the background
/// observer, which reads it on its schedule.
pub trait SignedInAccountWatcher: Send + Sync {
    /// Starts observing `account`, which a sign-in just finished on; a failure is the watcher's
    /// to log.
    fn watch_signed_in(&self, account: &RegisteredAccount);
}

/// The accounts with a sign-in, switch, session start, token replacement, reset or removal
/// in flight from start through settlement, one act per account at a time but for switches
/// and starts, which share one hold: each begins in the same step that finds the account free, so
/// none of them starts in a home another is using, and the observer reads none of them.
/// A reset or removal is refused while the account is held. Other operations wait.
#[derive(Default)]
pub struct AccountsInFlight {
    // The accounts held.
    accounts: Mutex<HashSet<ProviderAccountId>>,
    // Signaled each time an account is let go, so every wait for one tries again.
    freed: Notify,
}

/// One account's place in [`AccountsInFlight`], held by the act that began it and let go when
/// dropped.
pub struct InFlightGuard {
    accounts: Arc<AccountsInFlight>,
    account_id: ProviderAccountId,
}

/// Why a sign-in start, a code submit or a cancel failed; a failed start leaves no attempt, no
/// row and no minted home behind.
#[derive(Debug, thiserror::Error)]
pub enum ProviderSignInError {
    /// The account is in use, so a reset or removal cannot begin.
    #[error("another operation is using this account")]
    InFlight,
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
    legs: HashMap<ProviderId, Arc<dyn ProviderSignInLegs>>,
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
    stopping: CancellationToken,
}

/// The attempts in flight, by id.
#[derive(Default)]
struct LiveAttempts {
    attempts: HashMap<AttemptId, LiveAttempt>,
    waiting: Vec<WaitingAttempt>,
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
    holds_browser: bool,
    is_replaced: bool,
    is_canceled_by_person: bool,
    stage: AttemptStage,
}

/// The account a tracked sign-in start will reserve after making any new home.
enum StartingHome {
    Registered(ProviderAccountId, CredentialHome),
    New(ProviderId),
}

/// An attempt awaiting its account and, for an interactive browser login, the machine's browser.
struct StartingAttempt {
    attempt_id: AttemptId,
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
    /// Its flow has ended and its status read is being stored; a start on its account waits for it
    /// to settle, and nothing else reaches it.
    Settling,
}

impl ProviderSignInBroker {
    /// A broker writing through `registry`, starting each provider's flow through its entry in
    /// `legs` and storing its end under the account's hold on `home_lock`, a new account's home
    /// that no row took signed out through its provider's entry in `account_legs`, where its flow
    /// showed an address, and removed, holding each account in `accounts_in_flight` while its
    /// attempt runs, sending its notifications to `publisher` and each account it signs in to
    /// `watcher`.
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
                accounts_in_flight,
                attempts: Arc::new(Mutex::new(LiveAttempts::default())),
                tasks: TaskTracker::new(),
                stopping,
            },
            legs,
        }
    }

    /// Starts the provider's own sign-in for `request`'s account, or for a new account whose id
    /// and home it mints, on the arm `request` names or, naming none, the one `origin` calls for,
    /// and answers what the person needs. An open attempt on that account, or the machine’s
    /// open browser attempt when another browser sign-in is requested, is ended
    /// first as replaced, and a switch onto the account or its home's reset is waited out; the
    /// start then takes the account once its home is free. A registered account's home that went
    /// missing is made again there, under the home's hold, as its registration made it, since
    /// neither provider signs in to a home that is not there. Fails with
    /// [`ProviderSignInError::BrowserFromAnotherDevice`], before anything is read or minted, where
    /// another device names the browser arm; [`ProviderSignInError::PastedCredential`], nothing
    /// reserved or started, for an account with a pasted key or token;
    /// [`ProviderSignInError::Unsupported`] for a provider with no legs, the registry's error for
    /// an account not registered or a home that cannot be made, the driver's where the flow does
    /// not start, and [`ProviderSignInError::StartEnded`], before anything is read or minted, once
    /// the broker has stopped, where it stops while the start waits, or where the attempt's task
    /// ended first. If the opening reply cannot reach its caller, the broker cancels the
    /// provider flow and signs out any new home. Failed cleanups remain marked for recovery.
    pub async fn start(
        &self,
        request: ProviderAccountSignInRequest,
        origin: SignInOrigin,
    ) -> Result<ProviderAccountSignInResponse, ProviderSignInError> {
        let reading = self.begin_account_change()?;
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
        lock(&place.attempts).waiting.push(WaitingAttempt {
            id: attempt_id.clone(),
            account,
            browser: arm == ProviderSignInArm::Browser,
        });
        let (legs, home) = match request {
            ProviderAccountSignInRequest::Registered(registered) => {
                let account = self.attempt.registry.read(registered.account_id).await?;
                if account.has_pasted_credential() {
                    return Err(ProviderSignInError::PastedCredential);
                }
                let legs = self.legs_of(&account.provider)?;
                (
                    legs,
                    StartingHome::Registered(account.account_id, account.credential_home),
                )
            }
            ProviderAccountSignInRequest::New(new) => (
                self.legs_of(&new.provider)?,
                StartingHome::New(new.provider),
            ),
        };
        let (mut answer, answered) = oneshot::channel();
        // Keep ownership from the first disk operation through cleanup if the caller leaves.
        self.attempt.tasks.spawn(async move {
            if services.stopping.is_cancelled() || answer.is_closed() {
                return;
            }
            let (account_id, home, minted) = match home {
                StartingHome::Registered(id, home) => (id, home, None),
                // Mint before replacing an attempt so a failed creation ends no open attempt.
                StartingHome::New(provider) => match services.registry.mint(provider).await {
                    Ok(minted) => (
                        minted.account_id().clone(),
                        minted.home().clone(),
                        Some(minted),
                    ),
                    Err(error) => {
                        let _unheard = answer.send(Err(error.into()));
                        return;
                    }
                },
            };
            let starting = StartingAttempt {
                attempt_id,
                holds_browser: arm == ProviderSignInArm::Browser,
                account_id,
                home,
                minted,
            };
            let reserved = services.reserve(starting, &mut answer).await;
            drop(place);
            if let Some(reservation) = reserved {
                reservation.run_attempt(legs, arm, answer).await;
            }
        });
        drop(reading);
        answered
            .await
            .map_err(|_ended| ProviderSignInError::StartEnded)?
    }

    /// Writes `code` to the input of attempt `attempt_id` while it waits for one, and to nothing
    /// else; an attempt not waiting, ended or unknown answers `notFound` and nothing is written.
    /// Fails with the driver's error where the flow no longer takes input.
    pub async fn submit_code(
        &self,
        attempt_id: &AttemptId,
        code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> Result<SignInCodeSubmitStatus, ProviderSignInError> {
        let input = {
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
                    *is_waiting_for_code = false;
                    Arc::clone(input)
                }
                Some(
                    AttemptStage::Starting { .. }
                    | AttemptStage::Open { .. }
                    | AttemptStage::Settling,
                )
                | None => return Ok(SignInCodeSubmitStatus::NotFound),
            }
        };
        input.write_code(code).await?;
        Ok(SignInCodeSubmitStatus::Submitted)
    }

    /// Cancels attempt `attempt_id` through its provider's own cancel; its end then settles as
    /// canceled. An attempt whose flow is still starting is canceled as soon as it has started.
    /// An ended attempt, an unknown one, or one whose flow had already ended on its own answers
    /// `notFound`, no refusal. Fails with the driver's error where the cancel could not be sent.
    pub async fn cancel(
        &self,
        attempt_id: &AttemptId,
    ) -> Result<SignInAttemptCancelStatus, ProviderSignInError> {
        let asked = lock(&self.attempt.attempts)
            .attempts
            .get_mut(attempt_id)
            .map_or(CancelAsk::Ended, LiveAttempt::ask_cancel_for_person);
        match asked {
            CancelAsk::Deferred => Ok(SignInAttemptCancelStatus::Canceled),
            CancelAsk::Send(input) => Ok(input.cancel().await?),
            CancelAsk::Ended => Ok(SignInAttemptCancelStatus::NotFound),
        }
    }

    /// Ends every attempt, as the daemon's stop does: one still waiting for its account to be free
    /// or for its home starts nothing, a new account's minted home removed, and an open flow is
    /// canceled through its provider's own cancel and settles as canceled, a new account's minted
    /// home signed out and removed; then waits up to `bound` for every attempt to settle, answering
    /// whether all did. Every later start is refused.
    pub async fn stop(&self, bound: Duration) -> bool {
        self.attempt.stopping.cancel();
        self.wait_for_accounts(bound).await
    }

    /// Drain account activity before the erase takes its inventory. Only a timeout
    /// before that inventory lets later starts through, unless the daemon has stopped.
    pub async fn prepare_erase(&self, bound: Duration) -> bool {
        lock(&self.starts).cancel();
        if self.wait_for_accounts(bound).await {
            return true;
        }
        *lock(&self.starts) = self.attempt.stopping.child_token();
        false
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

    fn legs_of(
        &self,
        provider: &ProviderId,
    ) -> Result<Arc<dyn ProviderSignInLegs>, ProviderSignInError> {
        self.legs
            .get(provider)
            .cloned()
            .ok_or(ProviderSignInError::Unsupported)
    }
}

impl AccountsInFlight {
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

    /// Waits until `take` answers, trying it now and again each time any account is let go, with
    /// no timer: `take` is where the caller puts its account in flight through [`Self::begin`],
    /// under its own lock, once nothing holds it. Dropping the wait leaves nothing behind.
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
    // where another start took it first. `None`, the minted home removed, where the broker stops or
    // the caller stops waiting first.
    async fn reserve(
        &self,
        starting: StartingAttempt,
        answer: &mut oneshot::Sender<Result<ProviderAccountSignInResponse, ProviderSignInError>>,
    ) -> Option<Reservation> {
        let reserved = self
            .accounts_in_flight
            .take_when_free(|| self.reserve_or_replace(&starting));
        // The stop is checked first, so a start waiting as the broker stops starts nothing.
        let in_flight_guard = tokio::select! {
            biased;
            () = self.stopping.cancelled() => None,
            () = answer.closed() => None,
            in_flight_guard = reserved => Some(in_flight_guard),
        };
        let StartingAttempt {
            attempt_id,
            account_id,
            home,
            minted,
            ..
        } = starting;
        let Some(in_flight_guard) = in_flight_guard else {
            if let Some(minted) = minted {
                abandon(&self.registry, minted, None).await;
            }
            return None;
        };
        Some(Reservation {
            _in_flight_guard: in_flight_guard,
            signing_in: None,
            services: self.clone(),
            attempt_id,
            account_id,
            home,
            minted,
            started_generation: None,
        })
    }

    // Lists `starting` and puts its account in flight, in one hold of the live attempts, where
    // nothing is in its way, answering the account's guard; else ends each open attempt in its way
    // as replaced, the cancel sent on a task of its own, and answers `None`. While a switch onto
    // the account or its home's reset holds it, it answers `None` and ends nothing, so no attempt
    // is ended for a start that cannot yet take its account.
    fn reserve_or_replace(&self, starting: &StartingAttempt) -> Option<InFlightGuard> {
        let mut live = lock(&self.attempts);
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
                holds_browser: starting.holds_browser,
                is_replaced: false,
                is_canceled_by_person: false,
                stage: AttemptStage::Starting {
                    is_cancel_asked: false,
                },
            },
        );
        Some(in_flight_guard)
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
    // Cancel each conflicting attempt once, even when multiple new starts are waiting for it.
    fn replace_attempts_in_the_way(
        &mut self,
        account_id: &ProviderAccountId,
        holds_browser: bool,
    ) -> Option<Vec<Arc<dyn ProviderSignInInput>>> {
        let mut is_in_the_way = false;
        let mut cancels = Vec::new();
        for attempt in self.attempts.values_mut() {
            let is_on_machine = holds_browser && attempt.holds_browser;
            if attempt.account_id != *account_id && !is_on_machine {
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
