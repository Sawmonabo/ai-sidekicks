//! The move of a provider's running sessions onto the account made its current one: the refusals
//! that keep the mark where it is, the mark moved, then each session whose lead follows the current
//! account and whose conversation runs on another moved by the provider's own switch legs. A
//! session pinned to an account, or one that has not run, is left: its next run opens on the
//! account it names or on the current one.
//!
//! - A switch runs under its provider's lock from the refusals until the driver has every move
//!   landed or waiting for a turn to end, so a second switch on that provider waits until then;
//!   one asked while the first's moves wait joins them in the driver, which lands the newest. It
//!   decides whether a session whose move waits moves by the account that move heads for, so a
//!   switch back onto the account the session still runs on names it too, and names the account
//!   its binding stands on as the one it leaves, which a refused login hands back.
//! - A dead target refuses before the mark moves or any session is sent anything: an account not
//!   registered or being removed, a home that is gone, or a sign-in its stored reading says is
//!   gone and that the provider, asked again through `Check now` with the hold released,
//!   still reads gone. Where that read cannot run now or fails, the stored reading
//!   stands. The switch puts the account in flight in the same step that finds it free and holds it
//!   there until every move has landed, so no sign-in or reset starts in the home meanwhile; a
//!   second switch onto the same account shares that hold. An account a sign-in or a reset holds
//!   takes the mark at the press all the same, and its sessions move once that act lets it go: the
//!   switch waits without the provider's lock, then takes the account's hold and the lock again,
//!   and moves the leads it reads only if this choice still holds the mark, so a newer
//!   switch meanwhile leaves this one nothing to move and nothing to record.
//! - A lead lands between its turns, when its process starts on the new account on Claude Code and
//!   when the held login lands on Codex, with one `agent.providerBinding.changed` onto the account
//!   the driver says it landed on, the driver's move of the lead's binding carrying each binding a
//!   live or interrupted helper or bridged run of its session rides in the same write, so no helper
//!   spends the account the lead left; or with `agent.providerBinding.changeFailed` where the move
//!   failed. A move a newer switch replaced records nothing, since that switch records the landing.
//!   A first request the provider then refuses for the new account's login hands the previous
//!   account back, recorded by one `changeFailed`, which also records a hand-back that could not
//!   be made.
//! - The leads to move are read against each session's own binding, so a switch to the account
//!   already current still moves a session a failed move left on another; a session whose lead
//!   cannot be read is skipped and logged, and the rest move.
//! - A lead at a level the new account's model cannot run moves to the nearest more careful one
//!   through the level control's own move, with one `levelUnavailable` notice.
//! - At the daemon's start the same move reaches every session the last stop left on another
//!   account than its provider's current one, before the runs the stop left waiting are admitted;
//!   the start waits for the moves, never for a moved lead's first request.
//! - The follow of a provider's current account moves the leads that follow it and stand on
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
//!   first request's hand-back. The record only reads the session's lead and level and lands it
//!   on a task of its own, so a driver may report from inside its own session's task or its
//!   service's start.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::{BoxFuture, join_all};
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountCurrentUpdate, ProviderAccountRegister,
};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::account::record::readiness::ProviderReadiness;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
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
use sidekicks_provider::driver::contract::account::{
    ProviderSwitchLegs, SessionAccountMoveOutcome, SessionToMove,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountReader};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::permission_level::read_session_permission_level;
use sidekicks_session::run::agent::{SessionLead, read_provider_session_leads};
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

/// The level control's own move of a session's level, which a switch takes a lead through when its
/// new account cannot run the level it stands at.
pub(crate) trait SessionLevelMoves: Send + Sync {
    /// Moves `session_id` to `level` as the level control does: its process, its record and the
    /// notice every client reads the level from. Fails as that move fails, nothing changed.
    fn change_level(
        &self,
        session_id: SessionId,
        level: PermissionLevel,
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
    /// The drivers, whose level list says what a model runs on an account.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The level control's own move.
    pub(crate) level_moves: Arc<dyn SessionLevelMoves>,
    /// Where each settlement and notice is appended.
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
    follows_owed: Mutex<HashMap<ProviderId, HashSet<SessionId>>>,
    // Each provider a failed resume asked to follow and whose follow is under way, so a resume
    // failing meanwhile asks no second one.
    follows_asked: Mutex<HashSet<ProviderId>>,
}

// The moves handed to the drivers and not yet settled, each under the number of the switch that
// handed it, so a switch forgets only its own once they settle.
#[derive(Default)]
struct HeldMoves {
    next_switch: u64,
    targets: HashMap<SessionId, (u64, ProviderAccountId)>,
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

// One lead whose move lands: its session, the lead, and the level the session stands at.
struct LandingLead {
    session_id: SessionId,
    lead: SessionLead,
    level: PermissionLevel,
}

// One lead the switch moves: the lead as it lands, the conversation that moves with it and the
// account that conversation's binding stands on, which the driver hands back after a refused
// login.
struct LeadToMove {
    landing: LandingLead,
    binding_id: RuntimeBindingId,
    from: ProviderAccountId,
}

// What a switch moves once the mark stands on `to`.
struct SwitchPlan {
    provider: ProviderId,
    to: ProviderAccountId,
    leads: Vec<LeadToMove>,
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

// Why the leads could not be read.
#[derive(Debug, thiserror::Error)]
enum SessionLeadsReadError {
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
                    let moving = plan
                        .leads
                        .iter()
                        .map(|lead| lead.landing.session_id)
                        .collect();
                    let _unheard = answer.send(Ok((mark, moving)));
                    let first_requests = if let Some(in_flight_guard) = guard {
                        let _choice = choice;
                        switch
                            .carry_out(plan, actor, Some(in_flight_guard), hold, false)
                            .await
                    } else {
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
                let first_requests = self.carry_out(plan, actor.clone(), None, hold, true).await;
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
        let leads = self
            .read_leads(provider.clone(), account_id.clone())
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
                        leads,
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

    // The leads to move onto `provider`'s current account at the start, `None` where it has none.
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
        let leads = self.read_leads(provider.clone(), to.clone()).await?;
        Ok(Some(SwitchPlan {
            provider,
            to,
            leads,
        }))
    }

    // The leads on `provider` that follow its current account and whose conversation neither runs
    // on nor is being moved onto `to`, a conversation being moved by a switch held in its driver
    // read as on the account it heads for, each with its level and the account its binding stands
    // on; a session whose lead or level cannot be read is logged and left where it is.
    async fn read_leads(
        &self,
        provider: ProviderId,
        to: ProviderAccountId,
    ) -> Result<Vec<LeadToMove>, Box<dyn Error + Send + Sync>> {
        let damaged_from = Arc::clone(&self.deps.read_damaged_from_sequence);
        let heading: HashMap<SessionId, ProviderAccountId> = lock(&self.held_moves)
            .targets
            .iter()
            .map(|(session_id, (_switch, target))| (*session_id, target.clone()))
            .collect();
        let leads = self
            .deps
            .reads
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, SessionLeadsReadError> {
                    let mut leads = Vec::new();
                    for standing in read_provider_session_leads(reader, &provider, &*damaged_from)?
                    {
                        let standing = match standing {
                            Ok(standing) => standing,
                            Err(unreadable) => {
                                skip_unreadable(unreadable.session_id, &unreadable);
                                continue;
                            }
                        };
                        let Some(conversation) = standing.conversation else {
                            continue;
                        };
                        let from = conversation.spawn_config.provider_account_id;
                        if heading.get(&standing.session_id).unwrap_or(&from) == &to {
                            continue;
                        }
                        let level =
                            match read_session_permission_level(reader, &standing.session_id) {
                                Ok(level) => level,
                                Err(error) => {
                                    skip_unreadable(standing.session_id, &error);
                                    continue;
                                }
                            };
                        leads.push(LeadToMove {
                            landing: LandingLead {
                                session_id: standing.session_id,
                                lead: standing.lead,
                                level,
                            },
                            binding_id: conversation.id,
                            from,
                        });
                    }
                    Ok(leads)
                },
            )
            .await?;
        Ok(leads)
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
        let Some(leads) = self
            .read_current_leads(provider.clone(), to.clone(), &intent)
            .await
        else {
            drop(hold);
            self.let_go_in_flight(Some(in_flight_guard));
            return futures::future::ready(()).boxed();
        };
        let plan = SwitchPlan {
            provider,
            to,
            leads,
        };
        self.carry_out(
            plan,
            actor,
            Some(in_flight_guard),
            hold,
            !matches!(intent, MoveIntent::Manual(_)),
        )
        .await
    }

    // Only the latest choice can move leads. A change while waiting for the home may have
    // invalidated either its mark or its login.
    async fn read_current_leads(
        &self,
        provider: ProviderId,
        to: ProviderAccountId,
        intent: &MoveIntent,
    ) -> Option<Vec<LeadToMove>> {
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
        match self.read_leads(provider, to).await {
            Ok(leads) => Some(leads),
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

    // Notes each of `leads` as heading for `to` while its move is held in the driver, under the
    // number this switch is given, which it answers.
    fn hold_moves(&self, leads: &[LeadToMove], to: &ProviderAccountId) -> u64 {
        let mut held = lock(&self.held_moves);
        let switch_number = held.next_switch;
        held.next_switch += 1;
        for lead in leads {
            held.targets
                .insert(lead.landing.session_id, (switch_number, to.clone()));
        }
        switch_number
    }

    // Takes `session_id` out of the sessions told of a failed follow of `provider`, once any move
    // of it landed or was replaced, so a later follow failing for it writes its line again.
    fn forget_failure_told(&self, provider: &ProviderId, session_id: SessionId) {
        if let Some(told) = lock(&self.follows_owed).get_mut(provider) {
            told.remove(&session_id);
        }
    }

    // Lets a switch's in-flight hold go, under the lock a later switch shares holds through, so
    // that switch finds either the hold or the account free.
    fn let_go_in_flight(&self, guard: Option<Arc<InFlightGuard>>) {
        let mut holds = lock(&self.in_flight_holds);
        drop(guard);
        holds.retain(|_, guard| guard.strong_count() > 0);
    }

    // Moves every lead of `plan` onto its account, grouped by the account each leaves, every group
    // at once, freeing the provider's lock once the driver has each move landed or waiting and the
    // target's `in_flight_guard` once every move landed, then settling each where the driver says
    // it landed, and answers the watch of each moved lead's first request on the new account,
    // which ends once every one has settled. A follow of the current account, `is_following`,
    // leaves its provider owing another where a move failed and owing none where none did, and
    // records a session's failure once while its provider owes, logging each later one; any move
    // that lands or is replaced lets its session's next failure be recorded again.
    async fn carry_out(
        self: &Arc<Self>,
        plan: SwitchPlan,
        actor: DeviceId,
        in_flight_guard: Option<Arc<InFlightGuard>>,
        hold: KeyWriteHold<'_, ProviderId>,
        is_following: bool,
    ) -> BoxFuture<'static, ()> {
        let SwitchPlan {
            provider,
            to,
            leads,
        } = plan;
        let Some(legs) = self.deps.switch_legs.get(&provider) else {
            if !leads.is_empty() {
                tracing::warn!(
                    provider = provider.as_str(),
                    "the provider moves no session between accounts, so its sessions stay"
                );
            }
            drop(hold);
            self.let_go_in_flight(in_flight_guard);
            return futures::future::ready(()).boxed();
        };
        let switch_number = self.hold_moves(&leads, &to);
        let mut by_account: HashMap<ProviderAccountId, HashMap<SessionId, LeadToMove>> =
            HashMap::new();
        for lead in leads {
            by_account
                .entry(lead.from.clone())
                .or_default()
                .insert(lead.landing.session_id, lead);
        }
        let mut acceptances = Vec::new();
        let mut moving = Vec::new();
        for (from, leads) in by_account {
            let sessions = leads
                .values()
                .map(|lead| SessionToMove {
                    session_id: lead.landing.session_id,
                    binding_id: lead.binding_id.clone(),
                })
                .collect();
            let (accepted, is_accepted) = oneshot::channel();
            acceptances.push(is_accepted);
            let moves = legs.move_sessions(from, to.clone(), sessions, actor.clone(), accepted);
            moving.push(async move { (leads, moves.await) });
        }
        // Every move landed: the target is let go before the lock where both end together, so a
        // second switch onto it, waiting on that lock, finds it free.
        let landed = async {
            let moved = join_all(moving).await;
            self.let_go_in_flight(in_flight_guard);
            moved
        };
        // A second switch on the provider may begin once the driver holds every move.
        let let_go_lock = async move {
            join_all(acceptances).await;
            drop(hold);
        };
        // Polled in this order, so the moves' end lets the target go first.
        let (moved, ()) = futures::join!(landed, let_go_lock);
        lock(&self.held_moves)
            .targets
            .retain(|_session_id, (switch, _target)| *switch != switch_number);
        let mut first_requests = Vec::new();
        let mut has_failed_move = false;
        for (mut leads, moves) in moved {
            for moved in moves {
                let (session_id, landing) = match moved {
                    Ok(moved) => (moved.session_id, Ok(moved.outcome)),
                    Err((session_id, error)) => (session_id, Err(error)),
                };
                let Some(lead) = leads.remove(&session_id) else {
                    continue;
                };
                match landing {
                    Ok(SessionAccountMoveOutcome::Landed {
                        provider_account_id,
                        first_request,
                    }) => {
                        self.forget_failure_told(&provider, session_id);
                        let watch = self
                            .land(
                                lead.landing,
                                Some(lead.from),
                                provider_account_id,
                                actor.clone(),
                                first_request,
                            )
                            .await;
                        first_requests.push(watch);
                    }
                    Ok(SessionAccountMoveOutcome::Replaced { landed_on }) => {
                        self.forget_failure_told(&provider, session_id);
                        tracing::debug!(
                            %session_id,
                            landed_on = landed_on.as_str(),
                            "a newer switch replaced a session's move and records its landing"
                        );
                    }
                    Err(error) => {
                        has_failed_move = true;
                        // A retry of an owed follow tells each session of its failure once.
                        let is_told = is_following
                            && !lock(&self.follows_owed)
                                .entry(provider.clone())
                                .or_default()
                                .insert(session_id);
                        if is_told {
                            tracing::warn!(
                                %session_id,
                                error = &error as &(dyn Error + 'static),
                                "a session following the current account failed to move onto it \
                                 again"
                            );
                        } else {
                            self.record_failed(&lead.landing, &to, &actor, &error).await;
                        }
                    }
                }
            }
        }
        if is_following && !has_failed_move {
            lock(&self.follows_owed).remove(&provider);
        }
        join_all(first_requests).map(drop).boxed()
    }
}

impl SessionLevelMoves for ProviderSessions {
    fn change_level(
        &self,
        session_id: SessionId,
        level: PermissionLevel,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            ProviderSessions::change_level(self, session_id, level)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }
}

// Logs a session the switch skips because `error` kept its lead or level from reading.
fn skip_unreadable(session_id: SessionId, error: &(dyn Error + 'static)) {
    tracing::warn!(
        %session_id,
        error,
        "a session whose lead could not be read was left on its account"
    );
}

#[cfg(test)]
mod tests;
