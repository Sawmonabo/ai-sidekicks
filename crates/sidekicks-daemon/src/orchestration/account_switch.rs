//! The move of a provider's running sessions onto the account made its current one: the refusals
//! that keep the mark where it is, the mark moved, then each following lead and independent
//! agent moved by the provider. Pinned conversations stay put. New ones resolve the payer
//! at dispatch.
//!
//! - A switch runs under its provider's lock until the driver has accepted every move.
//!   A later switch can then join pending moves in the driver. It compares its target with
//!   each conversation's pending destination, so switching back can replace a pending move too.
//!   Each effective move records its own result. A refused login hands back
//!   the account on which the conversation ran.
//! - A dead target refuses before the mark moves or any session is sent anything: an account not
//!   registered or being removed, a home that is gone, or a sign-in its stored reading says is
//!   gone and that the provider, asked again through `Check now` with the hold released,
//!   still reads gone. Where that read cannot run now or fails, the stored reading
//!   stands. The switch puts the account in flight in the same step that finds it free and holds it
//!   there until every move has landed, so no sign-in or reset starts in the home meanwhile; a
//!   second switch onto the same account shares that hold. An account a sign-in or a reset holds
//!   takes the mark at the press all the same, and its sessions move once that act lets it go: the
//!   switch waits without the provider's lock, then takes the account's hold and the lock again,
//!   and moves the followers it reads only if this choice still holds the mark, so a newer
//!   switch meanwhile leaves this one nothing to move and nothing to record.
//! - Claude Code restarts between turns. Codex switches before the next model request once
//!   outstanding answers finish on the shared service. The driver moves the bindings of live
//!   or interrupted native helpers in the same write as their parent. Each conversation
//!   records `agent.providerBinding.changed` for the account the driver reports or
//!   `agent.providerBinding.changeFailed` if the move failed.
//!   A first request the provider then refuses for the new account's login hands the previous
//!   account back, recorded by one `changeFailed`, which also records a hand-back that could not
//!   be made.
//! - The followers to move are read against each session's own binding, so a switch to the account
//!   already current still moves a session a failed move left on another; a session whose lead
//!   cannot be read is skipped and logged, and the rest move.
//! - A landing guards the latest lead binding and payer in the same write as its event,
//!   then rechecks the lead's current Reviewed choice against its actual account.
//!   A temporary move to Ask and its restoration use the ordinary level control.
//! - At the daemon's start the same move reaches every session the last stop left on another
//!   account than its provider's current one, before the runs the stop left waiting are admitted;
//!   the start waits for the moves, never for a moved lead's first request.
//! - The follow of a provider's current account moves the followers that follow it and stand on
//!   another account onto it the same way, on a task of its own: after every removal, each lead's
//!   binding naming from its start the home that holds its conversation; each time the account
//!   notices show the current account able to run, a sign-in on it
//!   succeeded or its health crossed into signed in; at each signed-in reading of it while a move
//!   of the provider's last follow failed; and after a pasted token or key leaves the current
//!   account able to run.
//! - A session a driver moves with no switch waiting on the move, as one attached to a service
//!   that changes account outside a switch or one a switch did not name, lands through
//!   [`move_record::SessionAccountMoveRecord`] as a switch's lead lands: the same `changed`, by
//!   the person whose switch moved it or else this machine's own device, the level move and the
//!   first request's hand-back. Only the guarded append runs on the caller. Level changes and
//!   first-request watches run independently so a driver can report on its own session task.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::{BoxFuture, join_all};
use sidekicks_contracts::agent::provider_binding::{SwitchId, mint_switch_id};
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountCurrentUpdate, ProviderAccountRegister,
};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::account::record::readiness::ProviderReadiness;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::observer::ProviderAccountObserver;
use sidekicks_provider::account::readiness::derive_account_readiness;
use sidekicks_provider::account::registry::publication::AccountPublication;
use sidekicks_provider::account::registry::{CurrentAccountMark, ProviderAccountRegistry};
use sidekicks_provider::account::sign_in::{
    AccountsInFlight, InFlightGuard, SignedInAccountWatcher,
};
use sidekicks_provider::driver::contract::account::{MoveTarget, ProviderSwitchLegs};
use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountReader};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::agent::followers::{Follower, MoveOwnership, read_followers};
use sidekicks_std::keyed_lock::read_write::{KeyWriteHold, KeyedReadWriteLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use self::follow::MoveIntent;
use crate::ipc::handlers::provider_account::notifications::ProviderAccountNotifications;

mod dead_target;
pub(crate) mod follow;
mod landing;
pub(crate) mod move_record;
mod transfer;

/// Rechecks a lead's permission level against its actual account after a move.
pub(crate) trait SessionLevelMoves: Send + Sync {
    /// Fails if the level cannot be applied or recorded.
    fn reconcile_reviewed(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// What the switch acts through.
pub(crate) struct AccountSwitchDeps {
    /// The accounts, whose current mark the switch moves.
    pub(crate) accounts: Arc<ProviderAccountRegistry>,
    /// The same feed used by sign-ins and account mutations.
    pub(crate) publisher: Arc<ProviderAccountNotifications>,
    /// The accounts with a sign-in or a reset in flight, whose sessions a switch moves only once
    /// they are let go, and where a switch holds its account in flight until its moves land.
    pub(crate) accounts_in_flight: Arc<AccountsInFlight>,
    /// Resolves an account's folders, refusing one whose home is gone, and each provider's current
    /// account.
    pub(crate) account_reader: Arc<dyn ProviderAccountReader>,
    /// Each provider's move of its sessions onto another account.
    pub(crate) switch_legs: HashMap<ProviderId, Arc<dyn ProviderSwitchLegs>>,
    /// The level control's own move.
    pub(crate) level_moves: Arc<dyn SessionLevelMoves>,
    /// Where each move's settlement is appended.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// The daemon's read connections.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The last good point of each session whose history is damaged.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The background observer, which reads an account's sign-in again before a switch refuses
    /// it.
    pub(crate) observer: Arc<ProviderAccountObserver>,
}

/// The current-account switch, one for the daemon; see the module doc.
pub(crate) struct AccountSwitch {
    deps: AccountSwitchDeps,
    // Starts share a read hold through the binding write. A switch takes the writer before
    // reading those bindings and keeps it until every move has landed or reached a live driver.
    locks: Arc<KeyedReadWriteLock<ProviderId>>,
    // The in-flight hold of each account a switch moves onto or a session starts on, shared by
    // every switch and start on it until the last one's moves land or start ends.
    in_flight_holds: Mutex<HashMap<ProviderAccountId, Weak<InFlightGuard>>>,
    // Each session whose move a switch handed its driver and has not seen settle, with the account
    // it moves to, so a later switch decides by where the session is heading rather than where its
    // lead's binding still stands.
    held_moves: Mutex<HeldMoves>,
    // Each provider whose last follow of its current account saw a move fail, so a later reading
    // of that account as signed in runs the follow again, with the sessions a follow's failure was
    // already recorded for, which a retry that fails again only logs.
    follows_owed: Mutex<HashMap<ProviderId, HashSet<MoveTarget>>>,
    // Each provider a failed resume asked to follow and whose follow is under way, so a resume
    // failing meanwhile asks no second one.
    follows_asked: Mutex<HashSet<ProviderId>>,
}

// The moves handed to the drivers and not yet settled, each under the number of the switch that
// handed it, so a switch forgets only its own once they settle.
#[derive(Default)]
struct HeldMoves {
    next_switch: u64,
    targets: HashMap<MoveTarget, (u64, ProviderAccountId)>,
    frozen: HashMap<(SessionId, ProviderId), Arc<transfer::DeferredMove>>,
}

/// A direct choice changes only the mark. A registration already committed an account change.
pub(crate) enum SwitchTarget {
    /// The account picked on an existing row.
    Manual(ProviderAccountId),
    /// The account just added or re-supplied.
    Registration {
        account_id: ProviderAccountId,
        provider: ProviderId,
    },
}

/// The mark published under the provider lock and the work moving its following sessions.
pub(crate) struct CurrentAccountMade {
    /// The default and any previous default, as the change left them.
    pub(crate) mark: CurrentAccountMark,
    /// The sessions being moved onto the account; for an account a sign-in or a reset held at the
    /// press, those read then, which move once it is let go unless a newer switch moves the mark.
    pub(crate) moving_sessions: Vec<SessionId>,
    /// Ends once every move has landed and each moved lead's first request on the account has
    /// been answered or is no longer to come; where a sign-in or a reset held the account at the
    /// press, not before that act let it go.
    pub(crate) settled: JoinHandle<()>,
}

// The driver may report on different tasks. Each conversation can settle only once. Startup
// waits for the level checks and failure records, never for a first request.
struct NamedLandings {
    switch: Arc<AccountSwitch>,
    provider: ProviderId,
    to: ProviderAccountId,
    actor: DeviceId,
    switch_number: u64,
    is_following: bool,
    followers: Mutex<HashMap<MoveTarget, PendingLanding>>,
    settlements: Mutex<Vec<JoinHandle<()>>>,
    watches: Mutex<Vec<JoinHandle<()>>>,
}

// Keep ownership only until the driver settles the move, never through a first-request wait.
struct PendingLanding {
    landing: Landing,
    ownership: MoveOwnership,
}

// One conversation whose move lands, with its declared binding.
struct Landing {
    // A later hand-back corrects this landing, even after it has been recorded.
    switch_id: SwitchId,
    target: MoveTarget,
    lead: SessionLead,
}

enum MoveSource {
    Manual,
    Follow,
    Thaw,
}

// What a switch moves once the mark stands on `to`.
struct SwitchPlan {
    provider: ProviderId,
    to: ProviderAccountId,
    followers: Vec<Follower>,
}

// A successful write keeps the order of publications until both rows have been sent.
struct StartedSwitch<'a> {
    plan: SwitchPlan,
    mark: CurrentAccountMark,
    guard: Option<Arc<InFlightGuard>>,
    publication: AccountPublication<'a>,
}

// The switch's answer to its caller, sent before the moves land.
type SwitchAnswer = Result<(CurrentAccountMark, Vec<SessionId>), HandlerError>;

// Why the followers could not be read.
#[derive(Debug, thiserror::Error)]
enum ConversationReadError {
    #[error("no connection could read the sessions")]
    Read(#[from] DatabaseReadError),
    #[error("the sessions could not be read")]
    Query(#[from] rusqlite::Error),
}

// The switch's own task ended before it answered.
#[derive(Debug, thiserror::Error)]
#[error("the account switch ended before it answered")]
struct SwitchEnded;

impl AccountSwitch {
    /// The switch over `deps`.
    pub(crate) fn new(deps: AccountSwitchDeps) -> Self {
        Self {
            deps,
            locks: Arc::default(),
            in_flight_holds: Mutex::default(),
            held_moves: Mutex::default(),
            follows_owed: Mutex::default(),
            follows_asked: Mutex::default(),
        }
    }

    /// Makes `target` its provider's current account for `actor`, then moves every running
    /// session of that provider not already on it. Answers once the mark has moved; the moves land
    /// after, under the provider's lock, and, for an account with a sign-in or a reset in flight,
    /// once that act has let it go. Refused `provider.account.notFound` for an account not
    /// registered or being removed, and, each with the account's remedy,
    /// `provider.account.credentialHome.unavailable` for a home that is gone and
    /// `provider.account.notAuthenticated` for a sign-in its stored reading says is gone, read
    /// again from the provider first and refused only where that answer still says so or no read
    /// could run, each with the mark unmoved and no session sent anything.
    pub(crate) async fn make_current(
        self: &Arc<Self>,
        target: SwitchTarget,
        actor: DeviceId,
    ) -> Result<CurrentAccountMade, HandlerError> {
        let (provider, account_id, is_registration, method) = match target {
            SwitchTarget::Manual(id) => (
                self.deps.accounts.read(id.clone()).await?.provider,
                id,
                false,
                ProviderAccountCurrentUpdate::DESCRIPTOR.method,
            ),
            SwitchTarget::Registration {
                account_id,
                provider,
            } => (
                provider,
                account_id,
                true,
                ProviderAccountRegister::DESCRIPTOR.method,
            ),
        };
        let (answer, answered) = oneshot::channel::<SwitchAnswer>();
        let switch = Arc::clone(self);
        // A switch once begun lands whole, whether or not its caller still waits.
        let settled = tokio::spawn(async move {
            let hold = switch.locks.write(provider.clone()).await;
            match switch.begin(provider.clone(), account_id.clone()).await {
                Err(refusal) => {
                    // A refused switch leaves a registration committed. A competing removal
                    // may since have withdrawn it, or a sign-in may have renewed it.
                    if is_registration {
                        let publication = switch.deps.accounts.publication().await;
                        match publication.read(account_id.clone()).await {
                            Ok(current) => {
                                switch
                                    .deps
                                    .publisher
                                    .publish_change(method, &actor, &current);
                                switch.deps.observer.watch_signed_in(&current);
                            }
                            Err(ProviderAccountRegistryError::NotFound) => {}
                            Err(error) => {
                                switch.deps.observer.recover_watch(&account_id);
                                tracing::warn!(
                                    error = &error as &(dyn Error + 'static),
                                    "a registered account could not be read after a refused switch"
                                );
                            }
                        }
                    }
                    let _unheard = answer.send(Err(refusal));
                }
                Ok(StartedSwitch {
                    plan,
                    mark,
                    guard,
                    mut publication,
                }) => {
                    let choice = publication.choose(&provider);
                    // Publish before answering or releasing the lock. Losing the caller
                    // cannot suppress either half of the change.
                    if let Some(left) = &mark.left {
                        switch.deps.publisher.publish_change(method, &actor, left);
                    }
                    if mark.is_moved || is_registration {
                        switch
                            .deps
                            .publisher
                            .publish_change(method, &actor, &mark.account);
                    }
                    if is_registration {
                        switch.deps.observer.watch_signed_in(&mark.account);
                    }
                    drop(publication);
                    // A declined switch leaves media untouched. The provider writer still
                    // excludes a new start, including when the target login is deferred.
                    if mark.is_moved {
                        switch
                            .deps
                            .accounts_in_flight
                            .changed_default(&provider, &account_id)
                            .await;
                    }
                    let mut moving = plan
                        .followers
                        .iter()
                        .filter(|follower| follower.ownership.is_some())
                        .map(|follower| follower.conversation.target.session_id)
                        .collect::<Vec<_>>();
                    moving.dedup();
                    let _unheard = answer.send(Ok((mark, moving)));
                    let first_requests = if let Some(in_flight_guard) = guard {
                        let _choice = choice;
                        switch
                            .carry_out(plan, actor, Some(in_flight_guard), hold, MoveSource::Manual)
                            .await
                    } else {
                        drop(plan);
                        drop(hold);
                        switch
                            .carry_out_once_free(
                                provider,
                                account_id,
                                actor,
                                MoveIntent::Manual(choice),
                            )
                            .await
                    };
                    first_requests.await;
                }
            }
        });
        let (mark, moving_sessions) = answered
            .await
            .map_err(|_ended| HandlerError::Internal(Box::new(SwitchEnded)))??;
        Ok(CurrentAccountMade {
            mark,
            moving_sessions,
            settled,
        })
    }

    /// Moves every session the last stop left on another account than its provider's current one
    /// onto that account, provider by provider under each one's lock, settled for `actor`, this
    /// machine's own device; answers once every move has landed, each moved lead's first request
    /// watched on its own task, since an idle session's may come only when the person next writes.
    /// Fails as a provider's current account or its list of sessions cannot be read, every
    /// provider tried.
    pub(crate) async fn follow_current_accounts(
        self: &Arc<Self>,
        actor: &DeviceId,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let followed = join_all(self.deps.switch_legs.keys().map(|provider| async move {
            let hold = self.locks.write(provider.clone()).await;
            if let Some(plan) = self.plan_follow(provider.clone()).await? {
                let first_requests = self
                    .carry_out(plan, actor.clone(), None, hold, MoveSource::Follow)
                    .await;
                // The watch settles on its own; the start goes on.
                drop(tokio::spawn(first_requests));
            }
            Ok::<_, Box<dyn Error + Send + Sync>>(())
        }))
        .await;
        followed.into_iter().collect()
    }

    // Finish the fallible planning under the provider lock before moving the mark.
    async fn begin(
        &self,
        provider: ProviderId,
        account_id: ProviderAccountId,
    ) -> Result<StartedSwitch<'_>, HandlerError> {
        let followers = self
            .read_targets(provider.clone(), account_id.clone(), None)
            .await
            .map_err(HandlerError::Internal)?;
        let mut rechecked = false;
        let mut reason = None;
        loop {
            let guard = self.hold_in_flight(&account_id)?;
            let placed = async {
                // An open sign-in or reset defers both checks until it lets the account go.
                let account = self.deps.accounts.read(account_id.clone()).await?;
                if guard.is_some() {
                    self.check_switch_home(&account).await?;
                }
                let publication = self.deps.accounts.publication().await;
                let mark = self
                    .deps
                    .accounts
                    .make_current(&account_id, &provider, guard.is_none())
                    .await?;
                if mark.is_none() && rechecked {
                    return Err(dead_target::sign_in_gone(&account, reason.take()));
                }
                Ok(mark.map(|mark| (mark, publication)))
            }
            .await;
            match placed {
                Ok(Some((mark, publication))) => {
                    let plan = SwitchPlan {
                        provider,
                        to: account_id,
                        followers,
                    };
                    return Ok(StartedSwitch {
                        plan,
                        mark,
                        guard,
                        publication,
                    });
                }
                Err(error) => {
                    self.let_go_in_flight(guard);
                    return Err(error);
                }
                Ok(None) => {
                    // Only an actual lost login in the write reaches here. The observer
                    // skips accounts in flight, so let it take the home before trying again.
                    self.let_go_in_flight(guard);
                    reason = self.read_sign_in_again(&account_id).await;
                    rechecked = true;
                }
            }
        }
    }

    // The followers to move onto `provider`'s current account at the start, `None` where it has none.
    async fn plan_follow(
        &self,
        provider: ProviderId,
    ) -> Result<Option<SwitchPlan>, Box<dyn Error + Send + Sync>> {
        let CurrentProviderAccount::Current(to) = self
            .deps
            .account_reader
            .current_account(provider.clone())
            .await?
        else {
            return Ok(None);
        };
        let followers = self
            .read_targets(provider.clone(), to.clone(), None)
            .await?;
        Ok(Some(SwitchPlan {
            provider,
            to,
            followers,
        }))
    }

    // The followers on `provider` that follow its current account and whose conversation neither runs
    // on nor is being moved onto `to`, a conversation being moved by a switch held in its driver
    // read as on the account it heads for. Log and skip unreadable followers.
    async fn read_targets(
        &self,
        provider: ProviderId,
        to: ProviderAccountId,
        thawed: Option<(SessionId, MoveOwnership)>,
    ) -> Result<Vec<Follower>, Box<dyn Error + Send + Sync>> {
        let damaged_from = Arc::clone(&self.deps.read_damaged_from_sequence);
        let heading: HashMap<MoveTarget, ProviderAccountId> = lock(&self.held_moves)
            .targets
            .iter()
            .map(|(target, (_switch, account))| (*target, account.clone()))
            .collect();
        let followers = self
            .deps
            .reads
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, ConversationReadError> {
                    let mut followers = Vec::new();
                    for standing in read_followers(reader, &provider, &*damaged_from, thawed)? {
                        let standing = match standing {
                            Ok(standing) => standing,
                            Err(unreadable) => {
                                skip_unreadable(unreadable.session_id, &unreadable);
                                continue;
                            }
                        };
                        if heading
                            .get(&standing.conversation.target)
                            .unwrap_or(&standing.account)
                            != &to
                        {
                            followers.push(standing);
                        }
                    }
                    Ok(followers)
                },
            )
            .await?;
        Ok(followers)
    }

    // Wait outside the provider lock. Once back inside, check the choice as well as the
    // target, so a switch away and back cannot revive an earlier request or its actor.
    async fn carry_out_once_free(
        self: &Arc<Self>,
        provider: ProviderId,
        to: ProviderAccountId,
        actor: DeviceId,
        intent: MoveIntent,
    ) -> BoxFuture<'static, ()> {
        let in_flight_guard = match self.wait_for_account(&to).await {
            Ok(guard) => guard,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "the account is unavailable, so its sessions stay where they are"
                );
                return futures::future::ready(()).boxed();
            }
        };
        let hold = self.locks.write(provider.clone()).await;
        let Some(followers) = self
            .read_current_followers(provider.clone(), to.clone(), &intent)
            .await
        else {
            drop(hold);
            self.let_go_in_flight(Some(in_flight_guard));
            return futures::future::ready(()).boxed();
        };
        let plan = SwitchPlan {
            provider,
            to,
            followers,
        };
        self.carry_out(
            plan,
            actor,
            Some(in_flight_guard),
            hold,
            if matches!(intent, MoveIntent::Manual(_)) {
                MoveSource::Manual
            } else {
                MoveSource::Follow
            },
        )
        .await
    }

    // Only the latest choice can move followers. A change while waiting for the home may have
    // invalidated either its mark or its login.
    async fn read_current_followers(
        &self,
        provider: ProviderId,
        to: ProviderAccountId,
        intent: &MoveIntent,
    ) -> Option<Vec<Follower>> {
        if !self
            .deps
            .accounts
            .publication()
            .await
            .is_latest(&provider, &intent.choice())
        {
            return None;
        }
        let account = match self.deps.accounts.read(to.clone()).await {
            Ok(account) if account.is_default => account,
            Ok(_) | Err(ProviderAccountRegistryError::NotFound) => return None,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "an account made current while it was in use could not be read, so its \
                     sessions stay where they are"
                );
                return None;
            }
        };
        let checked = match intent {
            MoveIntent::Removal(_) | MoveIntent::Resume(_) => Ok(()),
            MoveIntent::Login(_)
                if !matches!(
                    derive_account_readiness(&account),
                    ProviderReadiness::Authenticated { .. }
                ) =>
            {
                return None;
            }
            MoveIntent::Manual(_) | MoveIntent::Login(_) => self.refuse_dead_target(&account).await,
        };
        match checked {
            Ok(()) => {}
            // The mark stays where the press put it, and no session is sent onto an account that
            // cannot run.
            Err(HandlerError::Refused(_)) => return None,
            Err(error @ (HandlerError::Internal(_) | HandlerError::Canceled)) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "an account made current while it was in use could not be checked, so its \
                     sessions stay where they are"
                );
                return None;
            }
        }
        match self.read_targets(provider, to, None).await {
            Ok(followers) => Some(followers),
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "the sessions to move onto an account made current while it was in use could \
                     not be read, so they stay where they are"
                );
                None
            }
        }
    }

    // A queued move or start wakes both on release and when a sign-in cannot release.
    async fn wait_for_account(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<Arc<InFlightGuard>, DomainError> {
        self.deps
            .accounts_in_flight
            .take_when_free(|| self.hold_in_flight(account_id).transpose())
            .await
    }

    // Share a switch or start's hold. Only a temporary sign-in or reset returns None.
    fn hold_in_flight(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<Option<Arc<InFlightGuard>>, DomainError> {
        let mut holds = lock(&self.in_flight_holds);
        if let Some(guard) = holds.get(account_id).and_then(Weak::upgrade) {
            return Ok(Some(guard));
        }
        let Some(guard) = self.deps.accounts_in_flight.begin_or_wait(account_id)? else {
            return Ok(None);
        };
        let guard = Arc::new(guard);
        holds.insert(account_id.clone(), Arc::downgrade(&guard));
        Ok(Some(guard))
    }

    // A new plan supersedes only the sessions it moves. A repeat press can name no sessions.
    fn hold_moves(&self, plan: &SwitchPlan, is_following: bool) -> u64 {
        let mut held = lock(&self.held_moves);
        let switch_number = held.next_switch;
        held.next_switch += 1;
        for lead in &plan.followers {
            held.targets
                .insert(lead.conversation.target, (switch_number, plan.to.clone()));
        }
        // Retire failures no longer eligible for a retry while the plan still owns the writer.
        // Clearing them when a whole batch ends could erase failures from a newer switch.
        if is_following {
            self.update_failures(&plan.provider, |told| {
                told.retain(|session| held.targets.contains_key(session));
            });
        }
        switch_number
    }

    fn update_failures(
        &self,
        provider: &ProviderId,
        update: impl FnOnce(&mut HashSet<MoveTarget>),
    ) {
        let mut owed = lock(&self.follows_owed);
        if let Some(told) = owed.get_mut(provider) {
            update(told);
            if told.is_empty() {
                owed.remove(provider);
            }
        }
    }

    // Lets a switch's in-flight hold go, under the lock a later switch shares holds through, so
    // that switch finds either the hold or the account free.
    fn let_go_in_flight(&self, guard: Option<Arc<InFlightGuard>>) {
        let mut holds = lock(&self.in_flight_holds);
        drop(guard);
        holds.retain(|_, guard| guard.strong_count() > 0);
    }

    // Send one provider batch. Release the provider once every move is accepted and the
    // target once every move lands. A superseded result leaves the newer move's record
    // and retry state alone. Failed follows report once and log repeats until success.
    async fn carry_out(
        self: &Arc<Self>,
        mut plan: SwitchPlan,
        actor: DeviceId,
        in_flight_guard: Option<Arc<InFlightGuard>>,
        hold: KeyWriteHold<'_, ProviderId>,
        source: MoveSource,
    ) -> BoxFuture<'static, ()> {
        if !matches!(source, MoveSource::Thaw) {
            self.defer_transfers(&mut plan, &actor);
        }
        let is_following = matches!(source, MoveSource::Follow);
        let Some(legs) = self.deps.switch_legs.get(&plan.provider) else {
            if !plan.followers.is_empty() {
                tracing::warn!(
                    provider = plan.provider.as_str(),
                    "the provider moves no session between accounts, so its sessions stay"
                );
            }
            drop(hold);
            self.let_go_in_flight(in_flight_guard);
            return futures::future::ready(()).boxed();
        };
        // Automatic moves can also follow a removal or a restored login.
        if is_following && !plan.followers.is_empty() {
            self.deps
                .accounts_in_flight
                .changed_default(&plan.provider, &plan.to)
                .await;
        }
        let switch_number = self.hold_moves(&plan, is_following);
        let SwitchPlan {
            provider,
            to,
            followers,
        } = plan;
        if followers.is_empty() {
            self.let_go_in_flight(in_flight_guard);
            drop(hold);
            return futures::future::ready(()).boxed();
        }
        let (sessions, followers): (Vec<_>, HashMap<_, _>) = followers
            .into_iter()
            .map(|follower| {
                let target = follower.conversation.target;
                let landing = Landing {
                    switch_id: mint_switch_id(),
                    target,
                    lead: follower.agent,
                };
                (
                    follower.conversation,
                    (
                        target,
                        PendingLanding {
                            landing,
                            ownership: follower
                                .ownership
                                .expect("transfer holds were checked before dispatch"),
                        },
                    ),
                )
            })
            .unzip();
        let landings = Arc::new(NamedLandings {
            switch: Arc::clone(self),
            provider,
            to: to.clone(),
            actor: actor.clone(),
            switch_number,
            is_following,
            followers: Mutex::new(followers),
            settlements: Mutex::default(),
            watches: Mutex::default(),
        });
        let recorder = Arc::clone(&landings);
        let (accepted, is_accepted) = oneshot::channel();
        let moves = legs.move_sessions(
            to,
            sessions,
            actor,
            accepted,
            Arc::new(move |moved| Arc::clone(&recorder).settle(moved).boxed()),
        );
        let landed = async {
            moves.await;
            self.let_go_in_flight(in_flight_guard);
        };
        let let_go_lock = async move {
            // A dropped sender also leaves no outstanding admission.
            let _answer = is_accepted.await;
            drop(hold);
        };
        // When the driver accepts and lands together, release the target first.
        futures::join!(landed, let_go_lock);
        let settlements = std::mem::take(&mut *lock(&landings.settlements));
        finish_landings(settlements).await;
        let first_requests = std::mem::take(&mut *lock(&landings.watches));
        lock(&self.held_moves)
            .targets
            .retain(|_session_id, (switch, _target)| *switch != switch_number);
        finish_landings(first_requests).boxed()
    }
}

impl SessionLevelMoves for ProviderSessions {
    fn reconcile_reviewed(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            ProviderSessions::reconcile_reviewed(self, session_id)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }
}

// These tasks are already running independently of the other sessions in the switch.
async fn finish_landings(tasks: Vec<JoinHandle<()>>) {
    for result in join_all(tasks).await {
        if let Err(error) = result {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "an account move stopped during settlement"
            );
        }
    }
}

// Logs a session the switch skips because `error` kept its lead from reading.
fn skip_unreadable(session_id: SessionId, error: &(dyn Error + 'static)) {
    tracing::warn!(
        %session_id,
        error,
        "a conversation whose binding could not be read was left on its account"
    );
}

#[cfg(test)]
mod tests;
