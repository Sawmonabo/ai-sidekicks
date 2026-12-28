//! Hold the next model request across the shared service and let all outstanding answers
//! finish before changing sign-in. A switch asked while waiting replaces the destination,
//! so everyone waiting shares one login.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::{BoxFuture, join_all};
use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::account::home_lock::AccountHomeLock;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    MoveTarget, SessionAccountMove, SessionMoveReport, SessionToMove,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::account::api_key::{connection_once_back, log_in_with_api_key};
use crate::service::command::catalog::CatalogCredential;
use crate::service::home::CodexHomeKind;
use crate::service::process::LaunchFolders;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::service::switching::{CodexNamedMove, CodexSwitchingAccount};
use crate::session::errors::CodexError;

/// Who asks the switching service a switch.
pub(crate) enum CodexSwitchAsker {
    /// The person's switch, which takes the held switch's account.
    Person(DeviceId),
    /// A session start's carry onto the current account, which joins a held switch as it is.
    SessionStart,
    /// A transferred or resting conversation can change an empty service's payer.
    Adoption,
}

/// Where a held switch landed for one caller: the account the service carries by it, and the
/// sessions this caller named that a newer switch named too, which that switch reports.
pub(crate) struct CodexSwitchLanding {
    /// The account.
    pub(crate) landed_on: ProviderAccountId,
    /// The sessions the newer switch reports.
    pub(crate) replaced: Vec<MoveTarget>,
}

/// Keep the reporter with the requested session so a replacement also replaces its reporter.
pub(crate) type NamedSwitch = (SessionToMove, SessionMoveReport);

// A switch held until every model request finishes: the account it moves to, the
// sessions it names, the person whose switch it is and each caller it lands for.
pub(super) struct HeldSwitch {
    hold: LoginHold,
    requires_empty: bool,
    to: ProviderAccountId,
    named: Vec<(usize, NamedSwitch)>,
    actor: Option<DeviceId>,
    callers: Vec<HeldCaller>,
}

// One caller of a held switch: where its landing goes, and the sessions it named that a newer
// switch named too.
struct HeldCaller {
    landing: oneshot::Sender<Result<CodexSwitchLanding, CodexError>>,
    replaced: Vec<MoveTarget>,
}

impl HeldSwitch {
    // Joins a caller asking `to` with `named` for `asker`.
    fn join(
        &mut self,
        to: ProviderAccountId,
        named: Vec<NamedSwitch>,
        asker: CodexSwitchAsker,
        landing: oneshot::Sender<Result<CodexSwitchLanding, CodexError>>,
    ) {
        let caller = self.callers.len();
        for (session, report) in named {
            if let Some(at) = self
                .named
                .iter()
                .position(|(_, (held, _))| held.target == session.target)
            {
                let (older, _) = self.named.remove(at);
                self.callers[older].replaced.push(session.target);
            }
            self.named.push((caller, (session, report)));
        }
        match asker {
            CodexSwitchAsker::Person(actor) => {
                self.to = to;
                self.actor = Some(actor);
                self.requires_empty = false;
            }
            CodexSwitchAsker::SessionStart | CodexSwitchAsker::Adoption => {}
        }
        self.callers.push(HeldCaller {
            landing,
            replaced: Vec::new(),
        });
    }
}

/// Prevents new requests through one queued or active login.
pub(super) struct LoginHold(watch::Sender<usize>);

impl Drop for LoginHold {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// The brief interval with an exclusive hand and no outstanding answers.
/// A tool on a still-running answer retains its payer while a switch queues.
pub(super) struct LoginChange<'a> {
    _hand: tokio::sync::MutexGuard<'a, ()>,
    changing: &'a AtomicBool,
}

impl Drop for LoginChange<'_> {
    fn drop(&mut self) {
        self.changing.store(false, Ordering::Release);
    }
}

impl CodexSwitchingAccount {
    /// Each independent login releases only its own hold, even on cancellation.
    pub(super) fn hold_requests(&self) -> LoginHold {
        self.login_holds.send_modify(|count| *count += 1);
        LoginHold(self.login_holds.clone())
    }

    /// A zero count admits new requests once all pending logins have settled.
    pub(crate) fn held_login(&self) -> Option<watch::Receiver<usize>> {
        let held = *self.login_holds.borrow() != 0;
        held.then(|| self.login_holds.subscribe())
    }

    // Keep the rejection on this exact hand until this service receives a
    // confirmed replacement. Another service can change the shared observation.
    fn usable_login(&self) -> bool {
        let mut carried = lock(&self.carried);
        let Some(login) = carried.as_mut() else {
            return false;
        };
        if let super::CarriedSignIn::Tokens { access_token, .. } = &login.sign_in
            && self
                .renewer
                .get()
                .is_some_and(|renewer| renewer.is_dead(&login.provider_account_id, access_token))
        {
            login.rejected = true;
        }
        !login.rejected
    }

    /// Refuses new work after an ambiguous login or on a service that has
    /// yielded this account to a replacement. A fresh confirmed hand restores it.
    pub(crate) fn check_sign_in(&self, service: &CodexService) -> Result<(), CodexError> {
        service.check_login_settings()?;
        let blocked = lock(&self.key_admission).blocked.clone();
        let payer = service.provider_account_id();
        if self.withdrawing.is_cancelled()
            || payer
                .as_ref()
                .is_some_and(|id| self.admissions.withdrawing(id))
            || self.changing_login.load(Ordering::Acquire)
            || blocked.is_some() && blocked == payer
            || service.uses_handed_login() && (!self.is_serving(service) || !self.usable_login())
        {
            return Err(CodexError::Transport {
                detail: "Codex has not confirmed the account for this service.".to_owned(),
                cause: None,
            });
        }
        Ok(())
    }

    /// Reserve the payer before checking it. If a login is already changing,
    /// return its wait to the caller outside the queue that must acknowledge it.
    /// A merely queued switch may itself be waiting for the parent tool.
    pub(crate) fn lease_opening(
        &self,
        service: &CodexService,
    ) -> Result<CodexTurnLease, BoxFuture<'static, ()>> {
        let lease = service.lease_turn();
        if !self.changing_login.load(Ordering::Acquire) {
            return Ok(lease);
        }
        let hands = Arc::clone(&self.hands);
        Err(async move {
            drop(hands.lock().await);
        }
        .boxed())
    }

    /// Waits until no switch is held on `service`, then counts a copy's turn there among its
    /// running turns until the lease is dropped, so a switch held after this waits for that turn.
    pub(crate) async fn lease_copy_turn(
        &self,
        service: &CodexService,
    ) -> Result<CodexTurnLease, CodexError> {
        loop {
            if let Some(mut is_held) = self.held_login() {
                // The sender lives as long as `self`, so the wait ends only once none is held.
                drop(is_held.wait_for(|count| *count == 0).await);
            }
            let lease = service.lease_turn();
            // A switch held between the read and the lease would not have seen the lease.
            if self.held_login().is_none() {
                self.check_sign_in(service)?;
                return Ok(lease);
            }
        }
    }

    /// Waits until no switch is held, so a switching service started next signs in with the
    /// account any held switch lands on.
    pub(crate) async fn wait_for_held_switch_to_land(&self) {
        let mut is_held = self.login_holds.subscribe();
        // The sender lives as long as `self`, so the wait ends only once none is held.
        drop(is_held.wait_for(|count| *count == 0).await);
    }

    // Holds the switch onto `to` for `asker`, joining any held already, telling `accepted` once
    // it is held; the first hold starts the task that lands it. Answers as its login does.
    pub(super) async fn hold_switch(
        &self,
        service: &Arc<CodexService>,
        to: ProviderAccountId,
        named: Vec<NamedSwitch>,
        asker: CodexSwitchAsker,
        accepted: Option<oneshot::Sender<()>>,
    ) -> Result<CodexSwitchLanding, CodexError> {
        let (landing, landed) = oneshot::channel();
        let is_first_hold = {
            let mut held = lock(&self.held);
            if let Some(waiting) = held.as_mut() {
                waiting.join(to, named, asker, landing);
                false
            } else {
                let mut first = HeldSwitch {
                    hold: self.hold_requests(),
                    requires_empty: matches!(asker, CodexSwitchAsker::Adoption),
                    to: to.clone(),
                    named: Vec::new(),
                    actor: None,
                    callers: Vec::new(),
                };
                first.join(to, named, asker, landing);
                *held = Some(first);
                true
            }
        };
        if let Some(accepted) = accepted {
            // The caller may have stopped waiting.
            accepted.send(()).unwrap_or(());
        }
        if is_first_hold {
            // On a task of its own, so a caller that stops waiting never leaves the switch held.
            let landing_service = Arc::clone(service);
            service.dependencies().tasks.spawn(async move {
                let switching = Arc::clone(&landing_service.dependencies().switching);
                switching.land_held_switch(&landing_service).await;
            });
        }
        landed.await.unwrap_or_else(|_dropped| {
            Err(CodexError::Transport {
                detail: "The Codex switching service stopped before its held switch landed."
                    .to_owned(),
                cause: None,
            })
        })
    }

    // Lands the held switch on this generation once its model requests have finished,
    // then checks the hand-back window it opened. The refresh is answered
    // under the hand. A switch asking only to carry the account the service carries sends
    // nothing. The requests go on once the login
    // is answered and no newer switch is held, and every caller is answered.
    async fn land_held_switch(&self, held_on: &Arc<CodexService>) {
        let service = held_on;
        let hand = self.take_hand_between_requests(service).await;
        let HeldSwitch {
            hold,
            requires_empty,
            to,
            named,
            actor,
            callers,
        } = lock(&self.held)
            .take()
            .expect("a held switch is taken once, by the task its hold started");
        let (named, reports): (Vec<_>, Vec<_>) = named
            .into_iter()
            .map(|(_, (session, report))| {
                let target = session.target;
                let landed_on = to.clone();
                let (moved, landed) = oneshot::channel();
                let (watch, first_request) = oneshot::channel();
                let movement = CodexNamedMove {
                    target,
                    binding_id: session.binding_id,
                    moved,
                    first_request: watch,
                };
                let settle = async move {
                    let result = landed
                        .await
                        .unwrap_or_else(|error| Err(DriverError::Internal(Box::new(error))))
                        .map(|previous| {
                            SessionAccountMove::watched(target, landed_on, previous, first_request)
                        })
                        .map_err(|error| (target, error));
                    report(result).await;
                };
                (movement, settle)
            })
            .unzip();
        let mut restore = None;
        let landed = if named.is_empty()
            && actor.is_none()
            && self.carried_account().as_ref() == Some(&to)
            && self.usable_login()
        {
            Ok(None)
        } else if requires_empty
            && (!service.attached_sessions().is_empty() || !service.attached_agents().is_empty())
        {
            Err(CodexError::Driver(crate::account::switch::changed_service()))
        } else {
            match service.connection() {
                Ok(connection) => {
                    let previous = self.carried_workspace();
                    let opened = self
                        .hand_switch_holding(
                            super::LoginOrigin::Serving,
                            service,
                            &connection,
                            to.clone(),
                            named,
                            actor,
                        )
                        .await;
                    if matches!(opened, Err(CodexError::ProviderRequest { .. }))
                        && self.carried_account().is_none()
                    {
                        restore = previous.map(|login| (Arc::clone(&connection), login));
                    }
                    opened.map(|opened| opened.map(|window| (connection, window)))
                }
                Err(error) => Err(error),
            }
        };
        // The queue returns its ordered binding write without waiting for another
        // login. Keep later hands and model requests out through the daemon's append.
        if landed.is_ok() {
            join_all(reports).await;
        }
        // Release our admission hold only after the payer can be verified again.
        let revision = self.windows.revision();
        drop(hand);
        if let Some((connection, (account, workspace))) = restore
            && let Err(error) = self
                .restore_signed_out(service, &connection, account, workspace, revision)
                .await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the previous Codex login could not be restored after a key refusal"
            );
        }
        drop(hold);
        let landed = match landed {
            Ok(Some((connection, window))) => {
                self.check_window(service, connection, window);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        answer_held_switch(callers, &to, landed);
    }

    /// Serialize logins once all outstanding answers finish. Recheck for an
    /// overlapping admission after acquiring the hand.
    pub(super) async fn take_hand_between_requests(
        &self,
        service: &CodexService,
    ) -> LoginChange<'_> {
        loop {
            service.wait_for_no_model_requests().await;
            let hand = self.hands.lock().await;
            if let Some(change) = self.begin_login_if_idle(service, hand) {
                return change;
            }
        }
    }

    /// Drain answers before taking the home and then the login lock. Refuse a home with an
    /// unconfirmed writer or lock contention exceeding one budget across idle races.
    pub(super) async fn take_home_and_hand<'a>(
        &'a self,
        service: &CodexService,
        homes: &'a AccountHomeLock,
        account: &ProviderAccountId,
        mut lock_wait: Duration,
    ) -> Result<(KeyHold<'a, ProviderAccountId>, LoginChange<'a>), CodexError> {
        loop {
            service.wait_for_no_model_requests().await;
            let start = Instant::now();
            let (home, hand) = tokio::time::timeout(lock_wait, async {
                let home = homes.hold_after_sign_in(account).await?;
                Ok::<_, DriverError>((home, self.hands.lock().await))
            })
            .await
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
            .map_err(CodexError::Driver)?;
            if let Some(change) = self.begin_login_if_idle(service, hand) {
                return Ok((home, change));
            }
            lock_wait = lock_wait.saturating_sub(start.elapsed());
            if lock_wait.is_zero() {
                return Err(CodexError::Driver(DriverError::Internal(
                    "the Codex login locks could not be acquired while idle".into(),
                )));
            }
        }
    }

    /// Atomically exclude new leases only after all admitted calls have ended.
    pub(super) fn begin_login_if_idle<'a>(
        &'a self,
        service: &CodexService,
        hand: tokio::sync::MutexGuard<'a, ()>,
    ) -> Option<LoginChange<'a>> {
        service.when_idle(|| {
            self.changing_login.store(true, Ordering::Release);
            LoginChange {
                _hand: hand,
                changing: &self.changing_login,
            }
        })
    }

    /// Whether this service holds the named account's key, including a handed login.
    pub(crate) fn uses_key(&self, service: &CodexService, account: &ProviderAccountId) -> bool {
        matches!(&service.home().kind, CodexHomeKind::ApiKeyAccount(id) if id == account)
            || self.is_serving(service)
                && matches!(self.carried_token(), Some((id, None)) if id == *account)
    }

    /// Only writes still waiting to start depend on the specific key the service holds.
    pub(crate) fn key_start(
        &self,
        service: &CodexService,
        account: &ProviderAccountId,
    ) -> Option<CancellationToken> {
        self.uses_key(service, account)
            .then(|| lock(&self.key_admission).starts.child_token())
    }

    /// Quarantine the prior key while the registry still excludes earlier hands.
    /// Even cancellation before delivery must leave this service unable to use it.
    pub(in crate::service) fn block_previous_key(
        &self,
        service: &CodexService,
        account: &ProviderAccountId,
    ) {
        if self.uses_key(service, account) {
            let mut key = lock(&self.key_admission);
            key.starts.cancel();
            key.blocked = Some(account.clone());
        }
    }

    /// Confirm the newly sealed key independently of a queued account change.
    /// Fails on reconnect or login failure and blocks further use of the old key.
    pub(crate) async fn hand_resupplied_key(
        &self,
        service: &Arc<CodexService>,
        account: &ProviderAccountId,
        folders: &ProviderAccountFolders,
        api_key: SecretString,
    ) -> Result<(), CodexError> {
        if !self.uses_key(service, account) {
            return Ok(());
        }
        let _hold = self.hold_requests();
        self.block_previous_key(service, account);
        let connected = connection_once_back(service).await;
        if matches!(connected, Ok(None)) {
            return Ok(());
        }
        let _change = self.take_hand_between_requests(service).await;
        if !self.uses_key(service, account) {
            return Ok(());
        }
        let _registration = self.reserve_login(account).await?;
        let Some(connection) = connected? else {
            return Ok(());
        };
        let changed = || CodexError::Transport {
            detail: "The Codex connection changed during the key replacement.".to_owned(),
            cause: None,
        };
        if !service.is_current_connection(&connection) {
            return Err(changed());
        }
        // A switching service has no fixed account. A pinned service must still
        // own the supplied home and any temporary database it started with.
        let selected = match service.launch_check().map(|check| check.folders) {
            Some(LaunchFolders::Switching(_)) | None
                if service.home().kind == CodexHomeKind::Switching =>
            {
                LaunchFolders::account(folders, None)
            }
            Some(LaunchFolders::Account(bound, sqlite)) if bound.as_ref() == folders => {
                LaunchFolders::Account(bound, sqlite)
            }
            _ => {
                return Err(CodexError::Transport {
                    detail: "The Codex account folder changed.".to_owned(),
                    cause: None,
                });
            }
        };
        self.windows.close();
        let payment = self.current_payment(account);
        let credential = CatalogCredential::for_hand(service, account).await;
        log_in_with_api_key(&connection, &selected, api_key).await?;
        if !service.is_current_connection(&connection)
            || service.uses_handed_login() && !self.is_serving(service)
        {
            return Err(changed());
        }
        service.restart_rate_limits(|| {
            if service.uses_handed_login() {
                // Custody keeps the replacement generation fixed through this receipt.
                // Clear a refusal only on the exact login that received the new key.
                let mut carried = lock(&self.carried);
                let Some(login) = carried.as_mut().filter(|login| {
                    login.provider_account_id == *account
                        && matches!(login.sign_in, super::CarriedSignIn::ApiKey)
                        && payment
                            .as_ref()
                            .is_some_and(|receipt| !receipt.is_cancelled())
                }) else {
                    return Err(CodexError::Driver(crate::account::switch::changed_service()));
                };
                login.rejected = false;
                login.credential = credential;
            } else {
                service.register_login();
            }
            Ok::<_, CodexError>(())
        })?;
        self.confirm_key(account);
        service.confirm_login_settings(&connection).await;
        Ok(())
    }

    /// A confirmed initial login also supersedes a failed earlier replacement.
    pub(in crate::service) fn confirm_key(&self, account: &ProviderAccountId) {
        let mut key = lock(&self.key_admission);
        if key.blocked.as_ref() == Some(account) {
            *key = super::KeyAdmission::default();
        }
    }
}

// Answers each caller of a landed switch with its one login's outcome: where it landed, with the
// sessions it named that a newer switch reports, or the failure as it is where one caller waits
// and a copy to each where several do.
fn answer_held_switch(
    callers: Vec<HeldCaller>,
    to: &ProviderAccountId,
    landed: Result<(), CodexError>,
) {
    let mut callers = callers.into_iter();
    let failure = match landed {
        Ok(()) => None,
        Err(error) if callers.len() == 1 => {
            if let Some(caller) = callers.next() {
                // A caller that stopped waiting needs no answer.
                let _unheard = caller.landing.send(Err(error));
            }
            return;
        }
        Err(error) => Some(Arc::new(DriverError::from(error))),
    };
    for caller in callers {
        let answer = match &failure {
            Some(shared) => Err(CodexError::Driver(DriverError::shared(shared))),
            None => Ok(CodexSwitchLanding {
                landed_on: to.clone(),
                replaced: caller.replaced,
            }),
        };
        // A caller that stopped waiting needs no answer.
        let _unheard = caller.landing.send(answer);
    }
}
