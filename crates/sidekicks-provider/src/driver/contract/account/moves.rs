//! Named account switches. Each driver reports the move at its own safe boundary.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use tokio::sync::oneshot;

use crate::driver::contract::error::DriverError;

/// One running session a switch moves: the session, and the binding its lead runs on, which moves
/// with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionToMove {
    /// The session.
    pub session_id: SessionId,
    /// The binding its lead runs on.
    pub binding_id: RuntimeBindingId,
}

/// How a moved session's first request on the account it moved to went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstRequestAfterMove {
    /// The provider answered it on the new account.
    Ran,
    /// The provider refused it for the new account's login, so the session was handed its
    /// previous account back, bindings included.
    HandedBack,
    /// No request was seen: the session ran no process, or its process ended first.
    Unobserved,
}

/// One session's move onto another account, settled once the move landed.
pub struct SessionAccountMove {
    /// The session.
    pub session_id: SessionId,
    /// How the move ended for the switch that asked it.
    pub outcome: SessionAccountMoveOutcome,
}

/// How one session's move ended for the switch that asked it: landed by it, or replaced by a
/// newer move asked while it waited, whose own answer records the landing.
pub enum SessionAccountMoveOutcome {
    /// The session runs on `provider_account_id`'s account by this move.
    Landed {
        /// The account the session landed on.
        provider_account_id: ProviderAccountId,
        /// The payer the driver replaced at the handoff, if known.
        previous_provider_account_id: Option<ProviderAccountId>,
        /// Settles once the session's first request after the move is answered, refused for its
        /// login or no longer to come; fails with the driver's error where a hand-back could not
        /// be made, the session then left on the account it moved to.
        first_request: BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>>,
    },
    /// A newer move took this one's place while it waited, and the session landed on
    /// `landed_on`'s account by that move, which reports the landing itself.
    Replaced {
        /// The account the session landed on.
        landed_on: ProviderAccountId,
    },
}

/// Sent once each move has landed or waits for the driver's next safe handoff. A newer switch
/// can replace a waiting move. A dropped sender also ends the wait for acceptance.
pub type SwitchMovesAccepted = oneshot::Sender<()>;

/// One session's result, including its identity on failure.
pub type SessionMoveResult = Result<SessionAccountMove, (SessionId, DriverError)>;

/// Acknowledge an effective move before admitting work on the new payer. The callback
/// records the landing without calling back into the driver or awaiting the first request.
pub type SessionMoveReport = Arc<dyn Fn(SessionMoveResult) -> BoxFuture<'static, ()> + Send + Sync>;

/// Moves sessions and their bindings when the provider can change accounts safely.
pub trait ProviderSwitchLegs: Send + Sync {
    /// Move each session onto `to` for `actor`, telling `accepted` once every move has landed
    /// or is waiting in the driver. Await one report per named session as it settles,
    /// including failures and replacements. Report unnamed sessions separately for `actor`.
    fn move_sessions(
        &self,
        to: ProviderAccountId,
        sessions: Vec<SessionToMove>,
        actor: DeviceId,
        accepted: SwitchMovesAccepted,
        report: SessionMoveReport,
    ) -> BoxFuture<'_, ()>;
}

impl SessionAccountMove {
    /// `session_id`'s move onto `provider_account_id`'s account whose first request settles as
    /// `first_request` does.
    pub fn landed(
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        previous_provider_account_id: Option<ProviderAccountId>,
        first_request: BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>>,
    ) -> Self {
        Self {
            session_id,
            outcome: SessionAccountMoveOutcome::Landed {
                provider_account_id,
                previous_provider_account_id,
                first_request,
            },
        }
    }

    /// `session_id`'s move onto `provider_account_id`'s account whose first request the driver
    /// does not watch, which settles at once as [`FirstRequestAfterMove::Unobserved`].
    pub fn unobserved(
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        previous_provider_account_id: Option<ProviderAccountId>,
    ) -> Self {
        Self::landed(
            session_id,
            provider_account_id,
            previous_provider_account_id,
            futures::future::ready(Ok(FirstRequestAfterMove::Unobserved)).boxed(),
        )
    }

    /// `session_id`'s move onto `provider_account_id`'s account whose first request settles as
    /// `first_request` answers, a dropped sender settling it as
    /// [`FirstRequestAfterMove::Unobserved`].
    pub fn watched(
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        previous_provider_account_id: Option<ProviderAccountId>,
        first_request: oneshot::Receiver<Result<FirstRequestAfterMove, DriverError>>,
    ) -> Self {
        Self::landed(
            session_id,
            provider_account_id,
            previous_provider_account_id,
            first_request
                .map(|answer| answer.unwrap_or(Ok(FirstRequestAfterMove::Unobserved)))
                .boxed(),
        )
    }

    /// `session_id`'s move a newer one replaced, the session landing on `landed_on`'s account.
    pub fn replaced(session_id: SessionId, landed_on: ProviderAccountId) -> Self {
        Self {
            session_id,
            outcome: SessionAccountMoveOutcome::Replaced { landed_on },
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl SessionAccountMove {
    /// Collect the reports of a driver invocation for its caller's assertions.
    pub fn collect_reports() -> (SessionMoveReport, impl FnOnce() -> Vec<SessionMoveResult>) {
        let moves = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = Arc::clone(&moves);
        let report: SessionMoveReport = Arc::new(move |result| {
            sidekicks_std::mutex_lock::lock(&received).push(result);
            futures::future::ready(()).boxed()
        });
        (report, move || {
            std::mem::take(&mut *sidekicks_std::mutex_lock::lock(&moves))
        })
    }

    /// The landed move's first request, for a test of a move it knows landed; panics on a move a
    /// newer one replaced.
    pub fn into_first_request(
        self,
    ) -> BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>> {
        match self.outcome {
            SessionAccountMoveOutcome::Landed { first_request, .. } => Some(first_request),
            SessionAccountMoveOutcome::Replaced { .. } => None,
        }
        .expect("the test's move landed, no newer one replacing it")
    }
}
