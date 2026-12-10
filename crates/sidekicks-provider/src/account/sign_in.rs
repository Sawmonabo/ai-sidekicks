//! The sign-in broker: runs a provider's own interactive sign-in in one account's home through
//! that provider's sign-in legs, and settles every attempt in exactly one end.
//!
//! - The arm is the one the request names, else the browser arm at this machine and the
//!   device-code arm from another device, whose browser cannot reach a callback here; another
//!   device naming the browser arm is refused.
//! - One attempt per account at a time, and one per provider of those that hold what the machine
//!   has only one of, such as a fixed callback port. A start that meets an open attempt in its way
//!   ends it through its provider's own cancel, which settles it as failed with no reason, and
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

/// The accounts with a sign-in, a switch onto them, a session's start on them or a home's reset in
/// flight, each from its start until it settles, one act per account at a time but for switches
/// and starts, which share one hold: each begins in the same step that finds the account free, so
/// none of them starts in a home another is using, and the observer reads none of them. A
/// sign-in, a switch and a start wait for an account held to be let go; a reset is refused.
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
    /// The account has a sign-in, a switch onto it, a session's start on it or another reset in
    /// flight, which its home's reset does not wait out.
    #[error("a sign-in, a switch, a start or a reset is already in flight for the account")]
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
}

/// One attempt in flight, listed from its reservation until it settles: the account it signs in,
/// its provider, whether it holds what the machine has only one of, whether a newer start replaced
/// it, whether the person asked to cancel it, and how far it has come.
struct LiveAttempt {
    account_id: ProviderAccountId,
    provider: ProviderId,
    is_one_per_machine: bool,
    is_replaced: bool,
    is_canceled_by_person: bool,
    stage: AttemptStage,
}

/// A started attempt before its reservation: its id, its provider, whether it holds what the
/// machine has only one of, the account it signs in with its home, and a new account's minted id
/// and home.
struct StartingAttempt {
    attempt_id: AttemptId,
    provider: ProviderId,
    is_one_per_machine: bool,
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
        Self {
            attempt: AttemptServices {
                registry,
                account_legs: Arc::new(account_legs),
                publisher,
                watcher,
                home_lock,
                accounts_in_flight,
                attempts: Arc::new(Mutex::new(LiveAttempts::default())),
                tasks: TaskTracker::new(),
                stopping: CancellationToken::new(),
            },
            legs,
        }
    }

    /// Starts the provider's own sign-in for `request`'s account, or for a new account whose id
    /// and home it mints, on the arm `request` names or, naming none, the one `origin` calls for,
    /// and answers what the person needs. An open attempt on the account, or, for a start that
    /// holds what the machine has only one of, the provider's open attempt holding it, is ended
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
    /// ended first; a failed start, or one whose caller stopped waiting, leaves no minted home.
    pub async fn start(
        &self,
        request: ProviderAccountSignInRequest,
        origin: SignInOrigin,
    ) -> Result<ProviderAccountSignInResponse, ProviderSignInError> {
        if self.has_stopped() {
            return Err(ProviderSignInError::StartEnded);
        }
        let requested_arm = match &request {
            ProviderAccountSignInRequest::Registered(registered) => registered.arm,
            ProviderAccountSignInRequest::New(new) => new.arm,
        };
        let arm = resolve_sign_in_arm(requested_arm, origin)?;
        let attempt_id = mint_attempt_id()?;
        let (legs, starting) = match request {
            ProviderAccountSignInRequest::Registered(registered) => {
                let account = self.attempt.registry.read(registered.account_id).await?;
                if account.has_pasted_credential() {
                    return Err(ProviderSignInError::PastedCredential);
                }
                let legs = self.legs_of(&account.provider)?;
                let starting = StartingAttempt {
                    attempt_id,
                    is_one_per_machine: legs.is_one_per_machine(arm),
                    provider: account.provider,
                    account_id: account.account_id,
                    home: account.credential_home,
                    minted: None,
                };
                (legs, starting)
            }
            ProviderAccountSignInRequest::New(new) => {
                let legs = self.legs_of(&new.provider)?;
                // Minted before anything in the way is ended, so a start that cannot make its home
                // ends no open attempt.
                let minted = self.attempt.registry.mint(new.provider.clone())?;
                let starting = StartingAttempt {
                    attempt_id,
                    is_one_per_machine: legs.is_one_per_machine(arm),
                    provider: new.provider,
                    account_id: minted.account_id().clone(),
                    home: minted.home().clone(),
                    minted: Some(minted),
                };
                (legs, starting)
            }
        };
        let (mut answer, answered) = oneshot::channel();
        let services = self.attempt.clone();
        // The wait runs on the broker's own task, which removes a minted home whatever ends it.
        self.attempt.tasks.spawn(async move {
            if let Some(reservation) = services.reserve(starting, &mut answer).await {
                reservation.run_attempt(legs, arm, answer).await;
            }
        });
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
        self.attempt.tasks.close();
        tokio::time::timeout(bound, self.attempt.tasks.wait())
            .await
            .is_ok()
    }

    /// Whether [`Self::stop`] has run, after which nothing may mint a new account's home.
    pub fn has_stopped(&self) -> bool {
        self.attempt.stopping.is_cancelled()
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
    /// Whether `account_id` has a sign-in, a switch onto it, a session's start on it or its home's
    /// reset in flight.
    pub fn is_in_flight(&self, account_id: &ProviderAccountId) -> bool {
        lock(&self.accounts).contains(account_id)
    }

    /// Puts `account_id` in flight until the answered guard is dropped; `None` where it is in
    /// flight already, by a sign-in, a switch onto it, a session's start on it or its home's reset.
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
    /// A sign-in, a switch, a session's start or another reset in flight refuses a home's reset
    /// `provider.account.signInInFlight`; a provider with no legs, the browser arm from another
    /// device and an account with a pasted key or token refuse
    /// `provider.account.signInUnsupported`; the registry's and the driver's failures answer as
    /// their own conversions say, and a failed mint is the daemon's.
    fn from(error: ProviderSignInError) -> Self {
        match error {
            ProviderSignInError::InFlight => Self::Refused(DomainError::new(
                "A sign-in, a switch, a start or a reset is already in flight for the provider \
                 account",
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
        let is_held_by_attempt = live
            .attempts
            .values()
            .any(|attempt| attempt.account_id == starting.account_id);
        if !is_held_by_attempt && self.accounts_in_flight.is_in_flight(&starting.account_id) {
            return None;
        }
        if let Some(cancels) = live.replace_attempts_in_the_way(
            &starting.account_id,
            &starting.provider,
            starting.is_one_per_machine,
        ) {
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
                provider: starting.provider.clone(),
                is_one_per_machine: starting.is_one_per_machine,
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

impl LiveAttempts {
    // Marks each open attempt a new start on `account_id` meets replaced, and asks each one newly
    // marked to end as a cancel asks it: the account's own, and, for a start that
    // `is_one_per_machine`, the provider's open attempt holding what the machine has only one of.
    // `None` where none is in the way; else the inputs a cancel goes to now.
    fn replace_attempts_in_the_way(
        &mut self,
        account_id: &ProviderAccountId,
        provider: &ProviderId,
        is_one_per_machine: bool,
    ) -> Option<Vec<Arc<dyn ProviderSignInInput>>> {
        let mut is_in_the_way = false;
        let mut cancels = Vec::new();
        for attempt in self.attempts.values_mut() {
            let is_on_machine =
                is_one_per_machine && attempt.is_one_per_machine && attempt.provider == *provider;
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
