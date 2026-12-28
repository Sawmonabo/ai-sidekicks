//! The stand-ins the switch's tests are built over: a keychain holding no token, switch legs and a
//! level control that record what they were asked and answer as the test scripts.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use secrecy::SecretString;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::account::sign_in::AccountsInFlight;
use sidekicks_provider::driver::contract::account::{
    FirstRequestAfterMove, ProviderSwitchLegs, SessionAccountMove, SessionMoveReport,
    SessionToMove, SwitchMovesAccepted,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStore;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::credential_store::{KeychainRefusal, SecretKeychain};
use tokio::sync::oneshot;

use super::replaced::HoldingSwitchLegs;
use crate::orchestration::account_switch::SessionLevelMoves;

// A keychain holding no token, which no account the tests register reads.
pub(super) struct NoTokens;

impl SecretKeychain for NoTokens {
    fn write<'call>(
        &'call self,
        _account: &'call str,
        _value: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), KeychainRefusal>> {
        async {
            Err(KeychainRefusal::of_test_keychain(
                KeychainRefusalCause::Unavailable,
            ))
        }
        .boxed()
    }

    fn read<'call>(
        &'call self,
        _account: &'call str,
    ) -> BoxFuture<'call, Result<Option<SecretString>, KeychainRefusal>> {
        async { Ok(None) }.boxed()
    }

    fn remove<'call>(
        &'call self,
        _account: &'call str,
    ) -> BoxFuture<'call, Result<bool, KeychainRefusal>> {
        async { Ok(false) }.boxed()
    }

    fn accounts(&self) -> BoxFuture<'_, Result<Vec<String>, KeychainRefusal>> {
        async { Ok(Vec::new()) }.boxed()
    }
}

// How a scripted move of one session goes: it lands and its first request reads as given, it lands
// and the hand-back its first request asks for cannot be made, it lands and its first request never
// comes, or the provider refuses it.
#[derive(Clone, Copy)]
pub(super) enum ScriptedMove {
    Lands(FirstRequestAfterMove),
    HandBackFails,
    FirstRequestNeverComes,
    Refused,
}

// Switch legs recording each call and whether its target was in flight while it ran, and answering
// each session as scripted once a gate the test set, if any, opens; a session not scripted lands
// with its first request run.
pub(super) struct RecordedSwitchLegs {
    pub(super) bindings: Arc<RuntimeBindingStore>,
    pub(super) holding: Option<HoldingSwitchLegs>,
    pub(super) script: Mutex<HashMap<SessionId, ScriptedMove>>,
    pub(super) calls: Mutex<Vec<(ProviderAccountId, Vec<SessionToMove>)>>,
    pub(super) accounts_in_flight: Arc<AccountsInFlight>,
    pub(super) is_target_in_flight: Mutex<Vec<bool>>,
    pub(super) gate: Mutex<Option<oneshot::Receiver<()>>>,
}

impl ProviderSwitchLegs for RecordedSwitchLegs {
    fn move_sessions(
        &self,
        to: ProviderAccountId,
        sessions: Vec<SessionToMove>,
        _actor: DeviceId,
        accepted: SwitchMovesAccepted,
        report: SessionMoveReport,
    ) -> BoxFuture<'_, ()> {
        lock(&self.is_target_in_flight).push(self.accounts_in_flight.is_in_flight(&to));
        lock(&self.calls).push((to.clone(), sessions.clone()));
        let script = lock(&self.script).clone();
        let gate = lock(&self.gate).take();
        async move {
            // A held move accepts immediately. Otherwise accept only when every move lands.
            let (to, replaced, _accepted) = if let Some(holding) = &self.holding {
                let (to, replaced) = holding.join(&sessions, to, accepted).await;
                (to, replaced, None)
            } else {
                (to, HashSet::new(), Some(accepted))
            };
            if let Some(gate) = gate {
                gate.await.expect("the test opens the gate");
            }
            for session in sessions {
                let session_id = session.target.session_id;
                if replaced.contains(&session_id) {
                    report(Ok(SessionAccountMove::replaced(session.target, to.clone()))).await;
                    continue;
                }
                let scripted = script
                    .get(&session_id)
                    .copied()
                    .unwrap_or(ScriptedMove::Lands(FirstRequestAfterMove::Ran));
                let first_request = match scripted {
                    ScriptedMove::Lands(first) => futures::future::ready(Ok(first)).boxed(),
                    ScriptedMove::HandBackFails => {
                        futures::future::ready(Err(refused_login())).boxed()
                    }
                    ScriptedMove::FirstRequestNeverComes => futures::future::pending().boxed(),
                    ScriptedMove::Refused => {
                        report(Err((session.target, refused_login()))).await;
                        continue;
                    }
                };
                let previous = self
                    .bindings
                    .move_account(Some(session_id), &session.binding_id.into(), &[], &to)
                    .await
                    .expect("the conversation moves");
                report(Ok(SessionAccountMove::landed(
                    session.target,
                    to.clone(),
                    previous,
                    first_request,
                )))
                .await;
            }
        }
        .boxed()
    }
}

// The level control's move, recorded.
#[derive(Default)]
pub(super) struct RecordedLevelMoves(pub(super) Mutex<Vec<SessionId>>);

impl SessionLevelMoves for RecordedLevelMoves {
    fn reconcile_reviewed(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.0).push(session_id);
        async { Ok(()) }.boxed()
    }
}

fn refused_login() -> DriverError {
    DriverError::from(DomainError::new(
        "The provider refused the login",
        RefusalCode::ProviderAccountNotAuthenticated,
    ))
}
