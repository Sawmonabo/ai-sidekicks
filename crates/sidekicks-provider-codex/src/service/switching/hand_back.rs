//! A switch's account read can provoke a token refresh. Only a model request
//! can establish whether the new API key works. A definitive refusal causes
//! a fresh login on the previous account. Only its acknowledgment moves sessions.

use std::error::Error;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::account::FirstRequestAfterMove;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::account::CodexAccountLegs;
use crate::account::switch::move_detached;
use crate::auth_status::{CodexAccountReading, read_codex_account_state, read_codex_auth_mode};
use crate::lifecycle::account_move::{CodexMoveBindings, CommittedMove};
use crate::service::command::catalog::CatalogCredential;
use crate::service::supervisor::CodexService;
use crate::service::switching::{
    CarriedAccount, CarriedSignIn, CodexBindingMoveResult, CodexSwitchingAccount, PreparedLogin,
    attached_by_session, carry, queue_agent_moves, queue_attached_move, queue_watched_move,
};
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInbound;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::transport::connection::CodexAppServerConnection;

mod model;
pub(in crate::service) use model::KeyRequest;

/// The account read and any later login lock acquisition each get this long.
/// Time spent draining admitted requests uses neither budget.
const CODEX_HAND_BACK_CHECK_WAIT: Duration = Duration::from_secs(20);

/// Where a moved session's first request on the account it moved to settles.
pub(crate) type FirstRequestWatch = oneshot::Sender<Result<FirstRequestAfterMove, DriverError>>;

// Each handed-back session with where its move back lands.
type WatchedSessionMoves = Vec<(WatchedSession, oneshot::Receiver<CodexBindingMoveResult>)>;

/// A session a switch moved, whose first request the window watches.
pub(crate) struct WatchedSession {
    /// The session.
    pub(crate) session_id: SessionId,
    /// No binding is eligible for detached rollback until the session confirms its write.
    pub(crate) committed: Arc<OnceLock<CommittedMove>>,
    /// Where its first request settles.
    pub(crate) watch: FirstRequestWatch,
}

/// The switching service's hand-back window, at most one open: the last switch's, until its check
/// ends, a hand-back takes it, or a new hand closes it.
#[derive(Default)]
pub(crate) struct HandBackWindows(Mutex<WindowSlot>);

#[derive(Default)]
struct WindowSlot {
    // An explicit close also supersedes rollback already queued for a window.
    revision: u64,
    open: Option<HandBackWindow>,
}

// One switch's window: the account it left and the one it moved onto, the service it ran on, and
// the sessions it moved.
struct HandBackWindow {
    serial: u64,
    previous: ProviderAccountId,
    to: ProviderAccountId,
    service: Weak<CodexService>,
    connection: Weak<CodexAppServerConnection>,
    model: Option<model::KeyCheck>,
    sessions: Vec<WatchedSession>,
}

impl HandBackWindows {
    /// Opens the window of a switch from `previous` onto `to` on `service`, watching `sessions`,
    /// once a window still open is closed as unobserved.
    pub(crate) fn open(
        &self,
        previous: ProviderAccountId,
        to: ProviderAccountId,
        service: &Arc<CodexService>,
        connection: Weak<CodexAppServerConnection>,
        sessions: Vec<WatchedSession>,
    ) {
        // Arm the key check before releasing parked pre-hooks at the login acknowledgment.
        let model = service
            .dependencies()
            .switching
            .key_start(service, &to)
            .map(model::KeyCheck::new);
        let closed = {
            let mut slot = lock(&self.0);
            slot.revision += 1;
            let window = HandBackWindow {
                serial: slot.revision,
                previous,
                to,
                service: Arc::downgrade(service),
                connection,
                model,
                sessions,
            };
            slot.open.replace(window)
        };
        if let Some(closed) = closed {
            closed.settle(FirstRequestAfterMove::Unobserved);
        }
    }

    /// Register a stored binding only once its move has committed. A disconnection may have
    /// closed the window while it was writing.
    pub(super) fn watch_detached(&self, serial: u64, session: WatchedSession) {
        if let Some(window) = lock(&self.0).open.as_mut()
            && window.serial == serial
        {
            window.sessions.push(session);
        }
    }

    /// Closes the window open, as a new hand does, settling every watch as unobserved.
    pub(crate) fn close(&self) {
        let closed = {
            let mut slot = lock(&self.0);
            slot.revision += 1;
            slot.open.take()
        };
        if let Some(closed) = closed {
            closed.settle(FirstRequestAfterMove::Unobserved);
        }
    }

    /// Identifies the last credential hand, even after its window was taken.
    pub(super) fn revision(&self) -> u64 {
        lock(&self.0).revision
    }

    /// The serial of the window open, which its check closes it by.
    pub(crate) fn open_serial(&self) -> Option<u64> {
        lock(&self.0).open.as_ref().map(|window| window.serial)
    }

    // Closes the window `serial` names where it is still open, settling every watch as
    // `first_request`.
    fn close_checked(&self, serial: u64, first_request: FirstRequestAfterMove) {
        let closed = {
            let mut slot = lock(&self.0);
            if slot.open.as_ref().map(|window| window.serial) != Some(serial) {
                return;
            }
            slot.open.take()
        };
        if let Some(closed) = closed {
            closed.settle(first_request);
        }
    }

    // A token refresh can claim only a switch onto tokens.
    fn take_onto(&self, to: &ProviderAccountId) -> Option<HandBackWindow> {
        let mut slot = lock(&self.0);
        if slot
            .open
            .as_ref()
            .is_some_and(|window| window.to == *to && window.model.is_none())
        {
            return slot.open.take();
        }
        None
    }
}

impl HandBackWindow {
    // Settles every watch as `first_request`; a session that stopped watching is skipped.
    fn settle(self, first_request: FirstRequestAfterMove) {
        for session in self.sessions {
            let _unheard = session.watch.send(Ok(first_request));
        }
    }

    // Fails every watch with `error`: the hand-back could not be made.
    fn fail(self, error: DriverError) {
        let error = Arc::new(error);
        for session in self.sessions {
            let _unheard = session.watch.send(Err(DriverError::shared(&error)));
        }
    }
}

impl CodexSwitchingAccount {
    /// One account read checks a `ChatGPT` workspace. Codex answers it locally for a key,
    /// so leave that window to the model hooks until the key or its connection goes away.
    pub(crate) fn check_window(
        &self,
        service: &CodexService,
        connection: Arc<CodexAppServerConnection>,
        serial: u64,
    ) {
        let windows = Arc::clone(&self.windows);
        let key = lock(&windows.0)
            .open
            .as_ref()
            .filter(|window| window.serial == serial)
            .and_then(|window| window.model.as_ref())
            .map(model::KeyCheck::watch);
        service.dependencies().tasks.spawn(async move {
            let checked = read_codex_account_state(&connection, CODEX_HAND_BACK_CHECK_WAIT).await;
            if let Some((settled, superseded)) = key {
                // The default provider may report its own account or none. Only a provider
                // requiring OpenAI authentication can contradict the loaded thread's key.
                let mismatch = match checked {
                    Ok((account, Some(true))) => match account {
                        CodexAccountReading::SignedIn { kind, .. } => {
                            read_codex_auth_mode(&kind) != ProviderAuthMode::ApiKey
                        }
                        CodexAccountReading::SignedOut => true,
                        CodexAccountReading::Unreadable => false,
                    },
                    Ok((_, Some(false) | None)) | Err(_) => false,
                };
                if mismatch {
                    windows.close_checked(serial, FirstRequestAfterMove::Unobserved);
                    return;
                }
                let disconnected = connection.disconnected();
                drop(connection);
                tokio::select! {
                    () = settled.cancelled() => return,
                    () = superseded.cancelled() => {},
                    () = disconnected.cancelled() => {},
                }
                windows.close_checked(serial, FirstRequestAfterMove::Unobserved);
                return;
            }
            // A read that failed says nothing of the login, so it never hands back.
            let first_request = match checked {
                Ok((CodexAccountReading::SignedIn { .. }, _)) => FirstRequestAfterMove::Ran,
                Ok((CodexAccountReading::SignedOut | CodexAccountReading::Unreadable, _))
                | Err(_) => FirstRequestAfterMove::Unobserved,
            };
            windows.close_checked(serial, first_request);
        });
    }

    /// Reserve this exact switch's rollback. The transport starts it only
    /// once Codex has received the refusal for the failed renewal.
    pub(super) fn hand_back(
        &self,
        refused: &ProviderAccountId,
        primary: &Arc<CodexAppServerConnection>,
        superseded: CancellationToken,
    ) -> Option<impl FnOnce() + Send + 'static + use<>> {
        let window = self.windows.take_onto(refused)?;
        if !window.connection.ptr_eq(&Arc::downgrade(primary)) {
            window.settle(FirstRequestAfterMove::Unobserved);
            return None;
        }
        self.queue_hand_back(window, superseded)
    }

    fn queue_hand_back(
        &self,
        window: HandBackWindow,
        superseded: CancellationToken,
    ) -> Option<impl FnOnce() + Send + 'static + use<>> {
        let service = window.service.upgrade()?;
        let switching = Arc::clone(&service.dependencies().switching);
        let hold = self.hold_requests();
        Some(move || {
            service
                .dependencies()
                .tasks
                .spawn(switching.restore_login(window, hold, superseded));
        })
    }

    // Signing out to offer a key is reversible only after a definite refusal.
    // Re-read the original account under its home lock and accept no change of
    // workspace, service, connection or pending selection during the rollback.
    pub(super) async fn restore_signed_out(
        &self,
        service: &Arc<CodexService>,
        connection: &Arc<CodexAppServerConnection>,
        account: ProviderAccountId,
        workspace: String,
        revision: u64,
    ) -> Result<(), CodexError> {
        let homes = service
            .dependencies()
            .account_home_lock
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        let disconnected = connection.disconnected();
        let (_home, change) = tokio::select! {
            biased;
            () = disconnected.cancelled() => return Ok(()),
            () = self.withdrawing.cancelled() => return Ok(()),
            locks = self.take_home_and_hand(
                service, homes, &account, CODEX_HAND_BACK_CHECK_WAIT,
            ) => locks?,
        };
        let current = || {
            self.windows.revision() == revision
                && self.carried_account().is_none()
                && lock(&self.held).is_none()
                && self.serves_connection(service, connection)
        };
        if !current() {
            return Ok(());
        }
        let _registration = self.reserve_login(&account).await?;
        let (folders, super::CodexHandedLogin::Tokens(tokens), credential) =
            self.read_login(service, &account).await?
        else {
            return Ok(());
        };
        if tokens.chatgpt_account_id != workspace || !current() {
            return Ok(());
        }
        let sign_in = CarriedSignIn::Tokens {
            workspace,
            access_token: tokens.access_token.clone(),
        };
        let acknowledged = Arc::downgrade(service);
        let expected = Arc::clone(connection);
        let restored = account.clone();
        super::compose_login(tokens)
            .hand(
                connection,
                &folders,
                Some(Box::new(move || {
                    let Some(service) = acknowledged.upgrade() else {
                        return false;
                    };
                    let owner = &service.dependencies().switching;
                    let held = lock(&owner.held);
                    if held.is_some()
                        || owner.windows.revision() != revision
                        || owner.carried_account().is_some()
                        || !owner.serves_connection(&service, &expected)
                    {
                        return false;
                    }
                    service.restart_rate_limits(|| {
                        carry(
                            &owner.carried,
                            &owner.switches,
                            account,
                            sign_in,
                            credential,
                        );
                    });
                    true
                })),
            )
            .await?;
        // The refused switch moved no bindings. Once the original payer is confirmed,
        // let each conversation replace the tool grant lost at sign-out.
        service.confirm_login_settings(connection).await;
        drop(change);
        for session in service
            .attached_sessions()
            .into_iter()
            .chain(service.attached_agents())
        {
            let _closed = session.push(CodexSessionInbound::Lifecycle(
                CodexLifecycleCall::LoginRestored {
                    refresh_tools: true,
                    account: restored.clone(),
                    connection: Arc::clone(connection),
                },
            ));
        }
        Ok(())
    }

    async fn restore_login(
        self: Arc<Self>,
        window: HandBackWindow,
        _hold: super::held::LoginHold,
        superseded: CancellationToken,
    ) {
        let Some(service) = window.service.upgrade() else {
            return;
        };
        let Some(connection) = window.connection.upgrade() else {
            return;
        };
        let Some(renewer) = self.renewer.get() else {
            return;
        };
        let (Some(legs), Some(homes)) = (renewer.account_legs(), renewer.home_lock()) else {
            return;
        };
        let Some(payment) = self.current_payment(&window.to) else {
            window.settle(FirstRequestAfterMove::Unobserved);
            return;
        };
        let disconnected = connection.disconnected();
        let acquired = tokio::select! {
            biased;
            () = disconnected.cancelled() => None,
            () = superseded.cancelled() => None,
            () = payment.cancelled() => None,
            locks = self.take_home_and_hand(
                &service, &homes, &window.previous, CODEX_HAND_BACK_CHECK_WAIT,
            ) => Some(locks),
        };
        let (_home, hand) = match acquired {
            Some(Ok(locks)) => locks,
            Some(Err(error)) => {
                window.fail(error.into());
                return;
            }
            None => {
                window.settle(FirstRequestAfterMove::Unobserved);
                return;
            }
        };
        let unlanded = Arc::new(Mutex::new(Some(window)));
        let sent = self
            .send_previous_login(&service, &connection, &unlanded, legs, superseded)
            .await;
        drop(hand);
        let remaining = lock(&unlanded).take();
        if let Some(window) = remaining {
            match sent {
                Ok(()) => window.settle(FirstRequestAfterMove::Unobserved),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the previous Codex account could not be handed back"
                    );
                    window.fail(DriverError::from(error));
                }
            }
        }
    }

    // Resolve the previous credential only after taking both holds. A newer
    // choice, including a replacement key on the same account, wins.
    async fn send_previous_login(
        &self,
        service: &Arc<CodexService>,
        connection: &Arc<CodexAppServerConnection>,
        unlanded: &Arc<Mutex<Option<HandBackWindow>>>,
        legs: Arc<CodexAccountLegs>,
        superseded: CancellationToken,
    ) -> Result<(), CodexError> {
        let current = || {
            let held = lock(unlanded);
            let window = held.as_ref()?;
            (!superseded.is_cancelled()
                && self.windows.revision() == window.serial
                && self.carried_account().as_ref() == Some(&window.to)
                && lock(&self.held).is_none()
                && self.serves_connection(service, connection))
            .then(|| window.previous.clone())
        };
        let Some(previous) = current() else {
            return Ok(());
        };
        let _registration = self.reserve_login(&previous).await?;
        let (folders, login, credential) = self.read_login(service, &previous).await?;
        if current().is_none() {
            return Ok(());
        }
        let PreparedLogin {
            params,
            sign_in,
            is_signed_out,
        } = self.prepare_login(connection, login).await?;
        if current().is_none() {
            if is_signed_out {
                self.carry_none();
            }
            return Ok(());
        }
        let carried = Arc::clone(&self.carried);
        let landing = Arc::clone(unlanded);
        let acknowledged = Arc::downgrade(service);
        let (unqueued, detached) = oneshot::channel();
        let answer = params
            .hand(
                connection,
                &folders,
                Some(Box::new(move || {
                    let Some(service) = acknowledged.upgrade() else {
                        return false;
                    };
                    let Some(window) = lock(&landing).take() else {
                        return false;
                    };
                    let owner = &service.dependencies().switching;
                    let queued = lock(&owner.held);
                    if queued.is_some()
                        || superseded.is_cancelled()
                        || owner.windows.revision() != window.serial
                        || owner.carried_account().as_ref() != Some(&window.to)
                        || window
                            .connection
                            .upgrade()
                            .is_none_or(|live| !owner.serves_connection(&service, &live))
                    {
                        window.settle(FirstRequestAfterMove::Unobserved);
                        return false;
                    }
                    let refused = window.to.clone();
                    let pending = land_hand_back(&carried, &service, window, sign_in, credential);
                    let _gone = unqueued.send((refused, pending));
                    true
                })),
            )
            .await;
        self.settle_handed_login(answer, is_signed_out)?;
        // A further login must not overtake a binding that has no queue to order its writes.
        let (refused, pending) = detached
            .await
            .expect("only the callback returning the unqueued moves confirms a hand-back");
        for session in pending {
            let Some(committed) = session.committed.get() else {
                // A switch queued behind LetGo or refused by the writer changed no binding.
                continue;
            };
            let result = match (&committed.bindings, &committed.previous) {
                (Some(bindings), Some(previous)) => {
                    let mut restore = bindings.clone();
                    restore.required_payer = Some(refused.clone());
                    move_detached(
                        &legs,
                        service,
                        session.session_id,
                        restore,
                        previous.clone(),
                    )
                    .await
                }
                (Some(_), None) => Err(DriverError::Internal(
                    "the previous Codex account of the stored binding is unknown".into(),
                )),
                (None, _) => Err(DriverError::Internal(
                    "the session ended before its previous account was handed back".into(),
                )),
            };
            let _gone = session
                .watch
                .send(result.map(|_| FirstRequestAfterMove::HandedBack));
        }
        service.confirm_login_settings(connection).await;
        Ok(())
    }
}

// Live sessions follow the confirmed service login in frame order. Return any unqueued
// bindings to the login task, which still holds the hand.
fn land_hand_back(
    carried: &Mutex<Option<CarriedAccount>>,
    service: &CodexService,
    window: HandBackWindow,
    sign_in: CarriedSignIn,
    credential: Option<Arc<CatalogCredential>>,
) -> Vec<WatchedSession> {
    let HandBackWindow {
        previous,
        sessions,
        to,
        ..
    } = window;
    service.restart_rate_limits(|| {
        carry(
            carried,
            &service.dependencies().switching.switches,
            previous.clone(),
            sign_in,
            credential,
        );
    });
    service.dependencies().switching.confirm_key(&previous);
    let mut attached_since = attached_by_session(service);
    let mut landings = Vec::new();
    let mut detached = Vec::new();
    for session in sessions {
        attached_since.remove(&session.session_id);
        let (moved, landed) = oneshot::channel();
        if queue_watched_move(
            service,
            session.session_id,
            &previous,
            CodexMoveBindings::Restore {
                refused: to.clone(),
                committed: Arc::clone(&session.committed),
            },
            moved,
        )
        .is_ok()
        {
            landings.push((session, landed));
        } else {
            detached.push(session);
        }
    }
    for session in attached_since.into_values() {
        queue_attached_move(service, &session, &previous, None, None, false);
    }
    queue_agent_moves(service, &previous);
    service
        .dependencies()
        .tasks
        .spawn(settle_hand_back(landings));
    detached
}

// A queue that accepted a move owns its outcome, even after another hand has started.
async fn settle_hand_back(landings: WatchedSessionMoves) {
    join_all(landings.into_iter().map(|(session, landed)| async move {
        let moved = landed
            .await
            .unwrap_or_else(|error| Err(DriverError::Internal(Box::new(error))));
        if session.committed.get().is_some() {
            let _unheard = session
                .watch
                .send(moved.map(|_| FirstRequestAfterMove::HandedBack));
        }
    }))
    .await;
}

#[cfg(test)]
mod tests;
