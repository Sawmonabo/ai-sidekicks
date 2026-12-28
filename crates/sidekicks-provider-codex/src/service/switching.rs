//! The sign-in of each switching service, which keeps none of its own. The account it carries,
//! whose tokens the daemon reads from that account's own home and hands it with Codex's
//! `account/login/start {type: "chatgptAuthTokens"}`, or whose sealed API key it hands with
//! `{type: "apiKey"}` once the service is signed out of any other kind of sign-in, Codex refusing a
//! key over handed tokens; either is held in memory alone. The sign-in is handed
//! at each start or rejoin of the service, before it answers, so before any resume or admission
//! there; at a switch, and at any hand onto another account than the one carried, its answer the
//! place among its frames where every session on it moves with it, between model requests;
//! and when a limits read in the
//! carried account's home finds its access token renewed, and when the API key of the account it
//! carries on its key is re-supplied. Never on a timer, since each such login refreshes the tool
//! servers of every conversation loaded there.
//! One hand at a time: each holds the switching service's hand through its login's answer, so a
//! renewal never hands an account back over a switch that landed meanwhile. A login written and
//! never answered leaves the service's account unknown, carried as none until the next hand.
//! When Codex refuses the login it runs on, it asks for fresh tokens, which the renewer attached
//! here answers. A switch off another account opens a hand-back window over the sessions it moved,
//! checked by one `account/read` once the hand is let go: a login refused there hands the previous
//! account back.
//! A switch, a session start's hand onto another account and a re-supplied key's hand are held
//! until every in-flight request finishes, in `held`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::future::join_all;
use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::contract::account::{FirstRequestAfterMove, MoveTarget};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::runtime_binding::store::RuntimeBindingMove;
use sidekicks_std::keyed_lock::read_write::{KeyReadHold, KeyedReadWriteLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::unix_time::read_unix_time_ms;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use self::held::{CodexSwitchAsker, CodexSwitchLanding, HeldSwitch};
use crate::account::auth_file::CodexAuthTokens;
use crate::account::login::CodexLoginAccountParams;
use crate::account::switch::{changed_service, move_detached};
use crate::account::token_refresh::CodexTokenRenewer;
use crate::lifecycle::account_move::{CodexMoveBindings, CommittedMove};
use crate::service::command::catalog::CatalogCredential;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::service::switching::hand_back::{FirstRequestWatch, HandBackWindows, WatchedSession};
use crate::session::errors::CodexError;
use crate::session::inbound::{
    CodexAccountMove, CodexMoveReport, CodexSessionInbound, CodexSessionInboundSender,
};
use crate::transport::connection::CodexAppServerConnection;

pub(crate) mod hand_back;
pub(crate) mod held;
mod login;
mod refresh;
mod renewed;
/// What a test of the switching service's moves runs its sessions and binding store on.
#[cfg(test)]
pub(crate) mod test_moves;
/// What a test signs its accounts in with: each account's home holding a `ChatGPT` sign-in Codex
/// wrote, an accounts reader resolving each account to its home and to its pasted key, and a hand
/// answered through its login, tokens or key alike.
#[cfg(test)]
pub(crate) mod test_sign_in;

/// How many changes of its carried account a switching service remembers, so a request exported
/// after a switch is still charged to the account it ran on.
const ACCOUNT_SWITCHES_KEPT: usize = 16;

/// The session's previous payer at the ordered binding move, or its write failure.
pub(crate) type CodexBindingMoveResult = Result<Option<ProviderAccountId>, DriverError>;

// An attached session reports its own move with the first-request answer. The window keeps
// the other side of that channel and the same receipt for its binding write.
type AttachedWatch = (
    oneshot::Receiver<Result<FirstRequestAfterMove, DriverError>>,
    Arc<OnceLock<CommittedMove>>,
);

// Named moves answer their caller. The login waits for all other attached queues here.
type AttachedMoves = Vec<oneshot::Receiver<CodexBindingMoveResult>>;

/// A named conversation and the receipt for its binding move at login acknowledgment.
struct CodexNamedMove {
    /// The conversation to move.
    target: MoveTarget,
    /// The binding named when the switch was requested.
    binding_id: RuntimeBindingId,
    /// Where the move reports its previous payer after recording the spend before it.
    moved: oneshot::Sender<CodexBindingMoveResult>,
    /// Where its first request on the account moved to settles, kept by the hand-back window.
    first_request: FirstRequestWatch,
}

/// The account the switching service carries, the sign-in it was last handed for it, the renewer
/// its token refreshes are answered through, the hand-back window of its last switch, and the
/// switch held until the service's requests finish.
pub(crate) struct CodexSwitchingAccount {
    provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    // Before taking the list of services to retire or rekey, wait for every
    // hand that could still publish the older credential. Different services
    // can start on the same account concurrently.
    pub(super) handing: Arc<KeyedReadWriteLock<ProviderAccountId>>,
    /// A pending login and a fresh home lookup share one withdrawal boundary.
    pub(super) admissions: Arc<crate::service::registry::AccountAdmissions>,
    pub(super) withdrawing: CancellationToken,
    // Shared with the hook a switch's answer runs on the connection's reader.
    carried: Arc<Mutex<Option<CarriedAccount>>>,
    // Each change of the carried account, shared with that hook too.
    switches: Arc<Mutex<AccountSwitches>>,
    // Held by each hand from its tokens' read through its login's answer.
    hands: Arc<tokio::sync::Mutex<()>>,
    // Attached once the account legs are built; a refresh before then is refused.
    renewer: Arc<OnceLock<CodexTokenRenewer>>,
    // Shared with the hook a switch's answer runs, which opens it, and with its check's task.
    windows: Arc<HandBackWindows>,
    // The one switch waiting for outstanding answers, which a newer one joins.
    held: Mutex<Option<HeldSwitch>>,
    // Every queued login holds new model requests. Only an actual hand suspends
    // tools that still belong to the previous payer.
    login_holds: watch::Sender<usize>,
    changing_login: AtomicBool,
    // An unconfirmed replacement must never authorize further use of the old key.
    key_admission: Mutex<KeyAdmission>,
    // Only the latest renewal needs to wait for already admitted requests.
    renewal: Mutex<Option<CancellationToken>>,
    // The service that owns this login. A replacement receives its own instance.
    serving: Mutex<Weak<CodexService>>,
}

// A key replacement revokes pending writes immediately. Turns already accepted
// remain on the same payer until their leases end.
#[derive(Default)]
struct KeyAdmission {
    blocked: Option<ProviderAccountId>,
    starts: CancellationToken,
}

// The account the service carries and the kind of sign-in last handed for it.
struct CarriedAccount {
    provider_account_id: ProviderAccountId,
    sign_in: CarriedSignIn,
    credential: Option<Arc<CatalogCredential>>,
    // Learning of a new token on disk cannot repair this service's rejected login.
    rejected: bool,
    withdrawn: CancellationToken,
}

impl Drop for CarriedAccount {
    fn drop(&mut self) {
        self.withdrawn.cancel();
    }
}

// The changes of the carried account, oldest first, each when it landed, in Unix milliseconds by
// the wall clock Codex stamps its records with, and the account carried before it.
#[derive(Default)]
struct AccountSwitches {
    changes: VecDeque<(u64, Option<PreviousLogin>)>,
    // The oldest reliable interval starts after the last eviction or clock overlap.
    retained_since_ms: u64,
    // Only the restored launch holds this receipt, never a later fresh launch.
    pending_join: Weak<OnceLock<u64>>,
    // Set on the first login. Once a different payer has appeared, trimming history
    // must never make an undated export look unambiguous again.
    only_account: Option<ProviderAccountId>,
}

// Late usage needs the sign-in kind without retaining credentials.
struct PreviousLogin {
    account: ProviderAccountId,
    uses_plan: bool,
}

impl CarriedAccount {
    fn uses_plan(&self) -> bool {
        matches!(self.sign_in, CarriedSignIn::Tokens { .. })
    }
}

// The sign-in a carried account was handed.
enum CarriedSignIn {
    // The workspace and access token last handed.
    Tokens {
        workspace: String,
        access_token: SecretString,
    },
    // Its sealed API key, which Codex never asks to refresh.
    ApiKey,
}

// A startup connection is still private until the runner adopts it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginOrigin {
    Starting,
    Serving,
}

// What a hand gives the service: an account's `ChatGPT` tokens, read from its home, or its sealed
// API key.
enum CodexHandedLogin {
    Tokens(CodexAuthTokens),
    ApiKey(SecretString),
}

// A hand's login ready to send: its request's params, the sign-in carried once it is answered,
// and whether the service was signed out for it.
struct PreparedLogin {
    params: CodexLoginAccountParams,
    sign_in: CarriedSignIn,
    is_signed_out: bool,
}

impl CodexSwitchingAccount {
    /// Carrying no account yet, each account's home and the current account read through
    /// `provider_accounts`.
    pub(crate) fn new(
        provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    ) -> Self {
        Self {
            provider_accounts,
            handing: Arc::default(),
            admissions: Arc::default(),
            withdrawing: CancellationToken::new(),
            carried: Arc::default(),
            switches: Arc::default(),
            hands: Arc::default(),
            renewer: Arc::default(),
            windows: Arc::default(),
            held: Mutex::default(),
            login_holds: watch::channel(0).0,
            changing_login: AtomicBool::new(false),
            key_admission: Mutex::default(),
            renewal: Mutex::default(),
            serving: Mutex::default(),
        }
    }

    /// Keeps a separate sign-in per service, with refreshes serialized on the same account.
    pub(crate) fn for_service(&self) -> Self {
        Self {
            handing: Arc::clone(&self.handing),
            admissions: Arc::clone(&self.admissions),
            renewer: Arc::clone(&self.renewer),
            ..Self::new(Arc::clone(&self.provider_accounts))
        }
    }

    /// Attaches the renewer the service's token refreshes are answered through. A driver builds
    /// its account legs once, so a second attach is ignored and the first renewer kept.
    pub(crate) fn attach_renewer(&self, renewer: CodexTokenRenewer) {
        let _first_kept = self.renewer.set(renewer);
    }

    /// The account home's renewal owner, shared by every service after registration.
    pub(crate) fn token_renewer(&self) -> Option<&CodexTokenRenewer> {
        self.renewer.get()
    }

    /// The account the switching service carries; `None` before its first hand and after a login
    /// that went unanswered.
    pub(crate) fn carried_account(&self) -> Option<ProviderAccountId> {
        lock(&self.carried)
            .as_ref()
            .map(|carried| carried.provider_account_id.clone())
    }

    /// A receipt for the account currently carried, invalidated even if a
    /// subsequent hand comes back to the same account.
    pub(super) fn current_payment(&self, account: &ProviderAccountId) -> Option<CancellationToken> {
        lock(&self.carried)
            .as_ref()
            .filter(|carried| &carried.provider_account_id == account)
            .map(|carried| carried.withdrawn.child_token())
    }

    fn is_serving(&self, service: &CodexService) -> bool {
        lock(&self.serving)
            .upgrade()
            .is_some_and(|owner| owner.id() == service.id())
    }

    /// Forget renewal history even when no services remain.
    pub(super) fn forget_account(&self, account: &ProviderAccountId) {
        if let Some(renewer) = self.renewer.get() {
            renewer.forget(account);
        }
    }

    /// End this service's login authority before its retirement begins.
    pub(super) fn withdraw(&self) {
        self.withdrawing.cancel();
        self.carry_none();
        self.windows.close();
    }

    /// Hold both the account leaving this service and the one arriving until
    /// the login settles. A withdrawal can only claim this supervisor while
    /// that pair is stable. Fails when withdrawal has already claimed it.
    pub(super) async fn reserve_login(
        &self,
        to: &ProviderAccountId,
    ) -> Result<Vec<KeyReadHold<'_, ProviderAccountId>>, CodexError> {
        let mut keys = vec![to.clone()];
        if let Some(from) = self.carried_account().filter(|from| from != to) {
            keys.push(from);
            keys.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        }
        let lookups = keys
            .iter()
            .map(|key| self.admissions.begin(key))
            .collect::<Result<Vec<_>, _>>()?;
        let mut holds = Vec::with_capacity(keys.len());
        for key in &keys {
            holds.push(self.handing.read(key.clone()).await);
        }
        for lookup in &lookups {
            self.admissions.check(lookup)?;
        }
        if self.withdrawing.is_cancelled() {
            return Err(crate::service::supervisor::refusals::shut_down_refusal());
        }
        Ok(holds)
    }

    /// A retained process can have an unknown payer until its startup hand completes.
    pub(super) fn launch_login(&self, joined: bool) -> Option<Arc<OnceLock<u64>>> {
        let login = joined.then(|| Arc::new(OnceLock::new()));
        lock(&self.switches).pending_join = login.as_ref().map_or_else(Weak::new, Arc::downgrade);
        login
    }

    /// Read the current login and its changes together, in the same order as a hand.
    pub(super) fn carried_account_during(
        &self,
        start_ms: u64,
        end_ms: u64,
        known_origin: bool,
    ) -> Option<ProviderAccountId> {
        let carried = lock(&self.carried);
        lock(&self.switches).carried_during(start_ms, end_ms, carried.as_ref(), known_origin)
    }

    /// Whether the service was handed a plan login for this account, including a recent switch.
    pub(crate) fn uses_plan(&self, account: &ProviderAccountId) -> Option<bool> {
        let current = lock(&self.carried);
        if let Some(carried) = current
            .as_ref()
            .filter(|carried| &carried.provider_account_id == account)
        {
            return Some(carried.uses_plan());
        }
        lock(&self.switches)
            .changes
            .iter()
            .rev()
            .filter_map(|(_, login)| login.as_ref())
            .find(|login| &login.account == account)
            .map(|login| login.uses_plan)
    }

    /// Hands a starting service its pinned login or the login it carries. An unpinned
    /// service with no login or a rejected one starts on the current account and moves
    /// its attached sessions as a switch does.
    /// An API-key account's key is handed once the service is signed out of any other kind of
    /// sign-in; a key refused after that sign-out leaves it carrying none. Signed in, the service
    /// is the one a held switch lands on. Fails with the refusal of a provider with no account
    /// registered, no `ChatGPT` sign-in in its home or no key sealed, as its home or key cannot be
    /// read, and with Codex's refusal of the sign-out or the login.
    pub(crate) async fn hand_at_start(
        &self,
        service: &Arc<CodexService>,
        connection: &Arc<CodexAppServerConnection>,
        selected: Option<&ProviderAccountId>,
    ) -> Result<(), CodexError> {
        let _hand = self.hands.lock().await;
        let joined = std::mem::take(&mut lock(&self.switches).pending_join);
        let (account, carried) = self.starting_account(service, selected).await?;
        if selected.is_some() && !carried && self.carried_account().is_some() {
            self.carry_none();
        }
        // Include publication in the hand. A key replacement or withdrawal
        // taking its snapshot next must find this supervisor and its payer.
        let _registration = self.reserve_login(&account).await?;
        if carried {
            let (folders, login, credential) = self.read_login(service, &account).await?;
            let prepared = self.prepare_login(connection, login).await?;
            self.windows.close();
            self.settle_handed_login(
                prepared.params.hand(connection, &folders, None).await,
                prepared.is_signed_out,
            )?;
            service.restart_rate_limits(|| {
                carry(
                    &self.carried,
                    &self.switches,
                    account,
                    prepared.sign_in,
                    credential,
                );
            });
        } else {
            self.hand_switch_holding(
                LoginOrigin::Starting,
                service,
                connection,
                account,
                Vec::new(),
                None,
            )
            .await?;
        }
        *lock(&self.key_admission) = KeyAdmission::default();
        if let Some(login) = joined.upgrade() {
            let _first_login = login.set(read_unix_time_ms());
        }
        *lock(&self.serving) = Arc::downgrade(service);
        Ok(())
    }

    /// Hands the switching `service` the sign-in of `to`'s account, the switch's one call for
    /// `actor`, once it has no requests in flight, new requests waiting meanwhile, telling
    /// `accepted` once the switch is held; a person's switch asked while this one is held takes its
    /// place, so one login onto the newest account lands both. At the login's answer's place among
    /// the service's frames its readings start afresh, it carries the account landed on, and every
    /// attached conversation is queued its move there, each of `named` with its binding and
    /// its switch's wait, every other one reported as moved by `actor`; a refused login moves
    /// nothing. A refusal after sign-out for a key restores the prior account
    /// only through a confirmed login. A switch off another account then checks
    /// its hand-back window. Answers where it landed, with the sessions of `named`
    /// a newer switch named too, once each named landing is recorded. Fails as
    /// [`Self::hand_at_start`] does, before anything is sent where the account has no sign-in to
    /// hand, and while the service has no connection; a caller whose switch another joined gets a
    /// copy of the failure.
    pub(crate) async fn hand_switch(
        &self,
        service: &Arc<CodexService>,
        to: ProviderAccountId,
        named: Vec<held::NamedSwitch>,
        actor: DeviceId,
        accepted: oneshot::Sender<()>,
    ) -> Result<CodexSwitchLanding, CodexError> {
        self.hold_switch(
            service,
            to,
            named,
            CodexSwitchAsker::Person(actor),
            Some(accepted),
        )
        .await
    }

    /// Hands the switching `service` `to`'s sign-in as a switch does, held the same way, where it
    /// carries another account or none, so a session following the current account starts on `to`
    /// though no switch moved the service there, and every session already on it moves with it; a
    /// switch held already is joined as it is, the session opening once it lands. A service
    /// carrying `to` with no switch held is handed nothing. Fails as [`Self::hand_switch`] does.
    pub(crate) async fn carry_for_session(
        &self,
        service: &Arc<CodexService>,
        to: &ProviderAccountId,
    ) -> Result<(), CodexError> {
        self.carry_for(service, to, CodexSwitchAsker::SessionStart)
            .await
    }

    /// An idle service may remember the account from before a conversation moved.
    /// Fails if aligning its login would change another conversation's payer.
    pub(crate) async fn carry_for_adoption(
        &self,
        service: &Arc<CodexService>,
        to: &ProviderAccountId,
    ) -> Result<(), CodexError> {
        if service.home().kind == crate::service::home::CodexHomeKind::Switching {
            self.carry_for(service, to, CodexSwitchAsker::Adoption)
                .await?;
        }
        Ok(())
    }

    /// Hold the moving session's payer across transfer. Fails if another payer owns the service.
    pub(crate) async fn hold_for_transfer(
        &self,
        service: &Arc<CodexService>,
        to: &ProviderAccountId,
    ) -> Result<CodexTurnLease, CodexError> {
        self.carry_for_adoption(service, to).await?;
        let connection = service.connection()?;
        service.hold_payer(to, &connection)
    }

    async fn carry_for(
        &self,
        service: &Arc<CodexService>,
        to: &ProviderAccountId,
        asker: CodexSwitchAsker,
    ) -> Result<(), CodexError> {
        if self.held_login().is_none()
            && self.carried_account().as_ref() == Some(to)
            && self.check_sign_in(service).is_ok()
        {
            return Ok(());
        }
        self.hold_switch(service, to.clone(), Vec::new(), asker, None)
            .await?;
        // A key replacement or a newer switch can have owned the hold.
        self.check_sign_in(service)?;
        if self.carried_account().as_ref() != Some(to) {
            return Err(CodexError::Transport {
                detail: "The Codex account changed while the session was opening.".to_owned(),
                cause: None,
            });
        }
        Ok(())
    }

    // The switch's login under the login lock. Its answer is the place among the
    // service's frames where the service and every session attached to it move onto `to`; each
    // session not in `named` is reported as moved by `actor`, the person whose switch it is, or
    // else by no one. A key's sign-out before it moves nothing. A switch off another account opens
    // the hand-back window over every session it moved, whose serial it answers.
    async fn hand_switch_holding(
        &self,
        source: LoginOrigin,
        service: &Arc<CodexService>,
        connection: &Arc<CodexAppServerConnection>,
        to: ProviderAccountId,
        named: Vec<CodexNamedMove>,
        actor: Option<DeviceId>,
    ) -> Result<Option<u64>, CodexError> {
        let serving = source == LoginOrigin::Serving;
        let starting_hold = (!serving).then(|| self.hold_requests());
        let _registration = if serving {
            Some(self.reserve_login(&to).await?)
        } else {
            // The start holds the reservation through publication.
            None
        };
        let (folders, login, credential) = self.read_login(service, &to).await?;
        if serving && !self.serves_connection(service, connection) {
            return Err(CodexError::Transport {
                detail: "The Codex connection changed before the account switch.".to_owned(),
                cause: None,
            });
        }
        let PreparedLogin {
            params,
            sign_in,
            is_signed_out,
        } = self.prepare_login(connection, login).await?;
        let carried = Arc::clone(&self.carried);
        let switches = Arc::clone(&self.switches);
        let windows = Arc::clone(&self.windows);
        let acknowledged = Arc::downgrade(service);
        let origin = Arc::downgrade(connection);
        self.windows.close();
        let revision = self.windows.revision();
        let (unqueued, detached) = oneshot::channel();
        let answer = params
            .hand(
                connection,
                &folders,
                Some(Box::new(move || {
                    let Some(service) = acknowledged.upgrade() else {
                        return false;
                    };
                    if windows.revision() != revision
                        || serving
                            && origin.upgrade().is_none_or(|expected| {
                                !service
                                    .dependencies()
                                    .switching
                                    .serves_connection(&service, &expected)
                            })
                    {
                        return false;
                    }
                    *lock(&service.dependencies().switching.key_admission) =
                        KeyAdmission::default();
                    let mut previous = None;
                    service.restart_rate_limits(|| {
                        previous = carry(&carried, &switches, to.clone(), sign_in, credential);
                    });
                    let (watched, pending, attached) =
                        move_attached_sessions(&service, &to, named, actor.as_ref());
                    if let Some(previous) = previous.filter(|previous| *previous != to) {
                        windows.open(previous, to.clone(), &service, origin, watched);
                    }
                    let _gone = unqueued.send((to, pending, attached));
                    true
                })),
            )
            .await;
        self.settle_handed_login(answer, is_signed_out)?;
        // Refresh and subsequent logins both take this same hand. Finish unqueued writes and
        // capture their actual payers before either can observe or replace this login.
        let serial = self.windows.open_serial();
        let (to, pending, attached) = detached
            .await
            .expect("only the callback returning the unqueued moves confirms a login");
        let legs = self.renewer.get().and_then(CodexTokenRenewer::account_legs);
        for session in pending {
            let bindings = RuntimeBindingMove::from(session.binding_id);
            let result = match &legs {
                Some(legs) => {
                    move_detached(legs, service, session.target, bindings.clone(), to.clone()).await
                }
                None => Err(changed_service()),
            };
            if let (Some(serial), Ok(previous)) = (serial, &result) {
                self.windows.watch_detached(
                    serial,
                    WatchedSession {
                        target: session.target,
                        committed: Arc::new(OnceLock::from(CommittedMove {
                            bindings: Some(bindings),
                            previous: previous.clone(),
                        })),
                        watch: session.first_request,
                    },
                );
            }
            let _gone = session.moved.send(result);
        }
        if serving {
            join_all(attached).await;
            service.confirm_login_settings(connection).await;
        } else if let Some(hold) = starting_hold
            && !attached.is_empty()
        {
            // Recovery may itself be waiting on startup. Publish the connection, but keep
            // model requests parked until the queues consume their ordered writes.
            service.dependencies().tasks.spawn(async move {
                join_all(attached).await;
                drop(hold);
            });
        }
        Ok(serial)
    }
}

impl AccountSwitches {
    // Notes a change from `before` to `after` now; a hand onto the same account changes nothing.
    fn note(&mut self, before: Option<&CarriedAccount>, after: Option<&ProviderAccountId>) {
        if before.map(|carried| &carried.provider_account_id) == after {
            return;
        }
        if self.changes.is_empty() {
            self.only_account = after.cloned();
        } else if after.is_some() && after != self.only_account.as_ref() {
            self.only_account = None;
        }
        let now = read_unix_time_ms();
        if let Some(&(last, _)) = self.changes.back()
            && now < last
        {
            // A repeated wall-clock interval cannot distinguish two logins.
            self.retained_since_ms = self.retained_since_ms.max(last);
        }
        if self.changes.len() >= ACCOUNT_SWITCHES_KEPT
            && let Some((at_ms, _)) = self.changes.pop_front()
        {
            self.retained_since_ms = self.retained_since_ms.max(at_ms);
        }
        let previous = before.map(|carried| PreviousLogin {
            account: carried.provider_account_id.clone(),
            uses_plan: carried.uses_plan(),
        });
        self.changes.push_back((now, previous));
    }

    // Walk back to the request's interval. Earlier events need the same proof
    // as undated records, unavailable for a launch another daemon started.
    fn carried_during(
        &self,
        start_ms: u64,
        end_ms: u64,
        current: Option<&CarriedAccount>,
        known_origin: bool,
    ) -> Option<ProviderAccountId> {
        if start_ms <= self.retained_since_ms {
            return if known_origin {
                self.only_account.clone()
            } else {
                None
            };
        }
        let mut account = current.map(|login| &login.provider_account_id);
        for (index, (at, before)) in self.changes.iter().enumerate().rev() {
            if *at < start_ms {
                break;
            }
            let prior = before.as_ref().map(|login| &login.account);
            if *at > end_ms {
                account = prior;
            } else if start_ms != end_ms {
                // Codex rounds the turn start down to whole seconds. On a fresh
                // launch that span can include the first login, before which no
                // request could run. A later missing login can be an unanswered hand.
                if known_origin && self.retained_since_ms == 0 && index == 0 && prior.is_none() {
                    break;
                }
                // Even a hand back leaves another payer or a gap in the window.
                return None;
            } else if let Some(prior) = prior {
                // An event and several changes can share one millisecond. Every
                // possible paying account in that interval must agree.
                if account.is_some_and(|payer| payer != prior) {
                    return None;
                }
                account = Some(prior);
            }
        }
        account.cloned()
    }
}

// Records a change of sign-in, returning the previous account where there was one.
fn carry(
    carried: &Mutex<Option<CarriedAccount>>,
    switches: &Mutex<AccountSwitches>,
    provider_account_id: ProviderAccountId,
    sign_in: CarriedSignIn,
    credential: Option<Arc<CatalogCredential>>,
) -> Option<ProviderAccountId> {
    let mut carried = lock(carried);
    let before = carried.take();
    let previous = before
        .as_ref()
        .map(|before| before.provider_account_id.clone());
    lock(switches).note(before.as_ref(), Some(&provider_account_id));
    *carried = Some(CarriedAccount {
        provider_account_id,
        sign_in,
        credential,
        rejected: false,
        withdrawn: CancellationToken::new(),
    });
    previous
}

// Queues each session attached to `service` its move onto `to` at this place among its frames:
// each of `named` with its requested binding and its switch's wait, every other one with its own
// binding alone, reported as moved by `actor`. Return unqueued moves to the login task.
fn move_attached_sessions(
    service: &CodexService,
    to: &ProviderAccountId,
    named: Vec<CodexNamedMove>,
    actor: Option<&DeviceId>,
) -> (Vec<WatchedSession>, Vec<CodexNamedMove>, AttachedMoves) {
    let mut unnamed = attached_by_target(service);
    let mut watched = Vec::new();
    let mut detached = Vec::new();
    let mut attached = Vec::new();
    for mut session in named {
        let queue = unnamed.remove(&session.target);
        let committed = Arc::default();
        if let Err(moved) = queue_move(
            service,
            queue,
            to,
            CodexMoveBindings::Switch {
                named: Some(session.binding_id.clone()),
                committed: Arc::clone(&committed),
            },
            session.moved,
            None,
        ) {
            session.moved = moved;
            detached.push(session);
            continue;
        }
        watched.push(WatchedSession {
            target: session.target,
            committed,
            watch: session.first_request,
        });
    }
    for session in unnamed.into_values() {
        let (watch, first_request) = oneshot::channel();
        let committed = Arc::default();
        let Some(landed) = queue_attached_move(
            service,
            &session,
            to,
            actor,
            Some((first_request, Arc::clone(&committed))),
        ) else {
            continue;
        };
        attached.push(landed);
        watched.push(WatchedSession {
            target: session.target,
            committed,
            watch,
        });
    }
    (watched, detached, attached)
}

// The acknowledgment owns the disposition. Only a move refused here may bypass the queue.
fn queue_move(
    service: &CodexService,
    queue: Option<CodexSessionInboundSender>,
    to: &ProviderAccountId,
    bindings: CodexMoveBindings,
    moved: oneshot::Sender<CodexBindingMoveResult>,
    report: Option<CodexMoveReport>,
) -> Result<(), oneshot::Sender<CodexBindingMoveResult>> {
    let Some(queue) = queue else {
        return Err(moved);
    };
    let item = CodexSessionInbound::AccountMoved(CodexAccountMove {
        service: service.id(),
        target: queue.target,
        provider_account_id: to.clone(),
        bindings,
        moved,
        report,
    });
    queue.push(item).map_err(|refused| {
        let CodexSessionInbound::AccountMoved(CodexAccountMove { moved, .. }) = *refused else {
            unreachable!("a closed queue returns the offered move")
        };
        moved
    })
}

// Each independent agent has its own queue even when its lead shares this service.
fn attached_by_target(service: &CodexService) -> HashMap<MoveTarget, CodexSessionInboundSender> {
    service
        .attached_sessions()
        .into_iter()
        .chain(service.attached_agents())
        .map(|queue| (queue.target, queue))
        .collect()
}

// Queues `session` its move onto `to` with its own binding alone, reported as moved by `actor`,
// its first request settling on `watch` where the switch watches it.
fn queue_attached_move(
    service: &CodexService,
    session: &CodexSessionInboundSender,
    to: &ProviderAccountId,
    actor: Option<&DeviceId>,
    watch: Option<AttachedWatch>,
) -> Option<oneshot::Receiver<CodexBindingMoveResult>> {
    let (bindings, first_request) = match watch {
        Some((first_request, committed)) => (
            CodexMoveBindings::Switch {
                named: None,
                committed,
            },
            Some(first_request),
        ),
        None => (CodexMoveBindings::Current, None),
    };
    // A queue whose task ended takes nothing more; its session is closing.
    let (moved, landed) = oneshot::channel();
    let report = CodexMoveReport {
        actor: actor.cloned(),
        first_request,
    };
    queue_move(
        service,
        Some(session.clone()),
        to,
        bindings,
        moved,
        Some(report),
    )
    .ok()?;
    Some(landed)
}

fn compose_login(tokens: CodexAuthTokens) -> CodexLoginAccountParams {
    CodexLoginAccountParams::ChatgptAuthTokens {
        access_token: tokens.access_token,
        chatgpt_account_id: tokens.chatgpt_account_id,
        chatgpt_plan_type: tokens.chatgpt_plan_type,
    }
}

#[cfg(test)]
mod tests;
