//! The Claude Code switch leg: each running session moves onto another account by starting its
//! process again between turns on that account, which resumes its conversation by id, whether the
//! account signs in through its store or a pasted token; Claude Code reads a store pointed at in
//! place only once its store-read cache lapses, so no move is made in place. A login refusal on the
//! first request after the move hands the previous account back the same way.

use std::sync::{Arc, Weak};

use futures::FutureExt;
use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::account::{
    FirstRequestAfterMove, MoveTarget, SessionAccountMove, SessionMoveReport, SessionToMove,
    SwitchMovesAccepted,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use tokio::sync::oneshot;

use super::ClaudeAccountLegs;
use crate::delivery::stream::ClaudeFirstRequest;
use crate::session::establishment::ClaudeSessionEstablishment;
use crate::session::restart::ClaudeSessionStanding;
use crate::session::restart::account_move::{
    ClaudeAccountLanding, ClaudeAccountMoveAsker, ClaudeLegBinding,
};

// A session's move once asked: landed already, or waiting in the restarts for its relaunch.
enum ClaudeMoveAsked {
    Landed(SessionAccountMove),
    Waiting(ClaudeMoveWaiting, oneshot::Sender<()>),
}

// A move waiting for its relaunch: where its landing is told, and what a login refusal on its
// first request hands back.
struct ClaudeMoveWaiting {
    establishment: Arc<ClaudeSessionEstablishment>,
    bindings: Arc<dyn RuntimeBindingWriter>,
    target: MoveTarget,
    heard: oneshot::Receiver<ClaudeFirstRequest>,
    landing: oneshot::Receiver<Result<ClaudeAccountLanding, DriverError>>,
}

// The launch that owns this conversation's first request and the payer to restore
// if Claude refuses it. An independent agent can open a new binding before then.
struct ClaudeHandBack {
    establishment: Arc<ClaudeSessionEstablishment>,
    bindings: Arc<dyn RuntimeBindingWriter>,
    session_id: SessionId,
    binding_id: RuntimeBindingId,
    previous: ProviderAccountId,
}

/// Moves each of `sessions` onto `to` through `legs`, every move at once, telling
/// `accepted` once each has landed or waits, as
/// [`sidekicks_provider::driver::contract::account::ProviderSwitchLegs::move_sessions`] says.
pub(super) async fn move_claude_sessions(
    legs: &ClaudeAccountLegs,
    to: ProviderAccountId,
    sessions: Vec<SessionToMove>,
    accepted: SwitchMovesAccepted,
    report: SessionMoveReport,
) {
    let mut waits = Vec::new();
    let moves = sessions
        .into_iter()
        .map(|session| {
            let target = session.target;
            let to = to.clone();
            let report = Arc::clone(&report);
            let (held, wait) = oneshot::channel::<()>();
            waits.push(wait);
            async move {
                match ask_claude_move(legs, to, session).await {
                    Ok(ClaudeMoveAsked::Waiting(waiting, recorded)) => {
                        // A newer switch may now replace this request while the turn runs.
                        drop(held);
                        let landing = waiting.land().await.map_err(|error| (target, error));
                        report(landing).await;
                        drop(recorded);
                    }
                    // A cold binding has no relaunch reservation. Keep the provider writer
                    // until the daemon has seen its move.
                    Ok(ClaudeMoveAsked::Landed(moved)) => report(Ok(moved)).await,
                    Err(error) => report(Err((target, error))).await,
                }
            }
        })
        .collect::<Vec<_>>();
    tokio::join!(join_all(moves), async move {
        join_all(waits).await;
        let _sent = accepted.send(());
    });
}

// Asks one session's move: a session with no live process moves at once, a live one's relaunch
// is asked of the restarts.
async fn ask_claude_move(
    legs: &ClaudeAccountLegs,
    to: ProviderAccountId,
    session: SessionToMove,
) -> Result<ClaudeMoveAsked, DriverError> {
    let target = session.target;
    let session_id = target.session_id;
    let stopped = || DriverError::Internal("the Claude Code driver has stopped".into());
    let establishment = if let Some(agent) = target.independent_agent {
        let agents = legs.agents.upgrade().ok_or_else(stopped)?;
        // An open bridge can outlive the run that supplied its last binding.
        let Some((owner, parts)) = agents.live(agent) else {
            return move_resting(legs, &session, to).await;
        };
        if owner != session_id
            || agents
                .running(session.run_id)
                .is_some_and(|running| !Arc::ptr_eq(&running, &parts))
        {
            return Err(session_process_unavailable(session_id).into());
        }
        Arc::clone(&parts.establishment)
    } else {
        legs.sessions
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(stopped)?
    };
    let restarts = &establishment.task_services.restarts;
    loop {
        match restarts.standing(session_id) {
            ClaudeSessionStanding::Live(_) => break,
            // Its restart composes its start from the moved account, as does its next open. The
            // binding moves first, so a failure leaves the restart on its original payer.
            ClaudeSessionStanding::Held { ended, .. } => {
                restarts.check_stored_move(&session).await?;
                if !matches!(
                    restarts.standing(session_id),
                    ClaudeSessionStanding::Held { ended: ref now, .. }
                        if Arc::ptr_eq(now, &ended)
                ) {
                    continue;
                }
                let previous = ended.admitted_provider_account_id();
                let is_moved = move_held_binding(&*legs.bindings, &session, &previous, &to, || {
                    restarts.move_held_account(&ended, to.clone())
                })
                .await?;
                if is_moved {
                    return Ok(ClaudeMoveAsked::Landed(SessionAccountMove::unobserved(
                        target,
                        to,
                        Some(previous),
                    )));
                }
            }
            ClaudeSessionStanding::Settling(settled) => {
                settled.wait().await;
            }
            ClaudeSessionStanding::Down => {
                restarts.check_stored_move(&session).await?;
                if !matches!(restarts.standing(session_id), ClaudeSessionStanding::Down) {
                    continue;
                }
                return move_resting(legs, &session, to).await;
            }
        }
    }
    // The binding moves just before the new process starts, after every frame of the turn
    // the relaunch waited for, so each reading of that turn stays on the account it ran on.
    let leg = ClaudeLegBinding {
        bindings: Arc::clone(&legs.bindings),
        binding_id: session.binding_id.clone(),
    };
    let (watch, heard) = oneshot::channel();
    let (recorded, wait) = oneshot::channel();
    let landing = restarts
        .ask_account_move(
            session_id,
            to,
            leg,
            ClaudeAccountMoveAsker::Person(watch),
            Some(wait),
        )
        .await;
    Ok(ClaudeMoveAsked::Waiting(
        ClaudeMoveWaiting {
            bindings: Arc::clone(&legs.bindings),
            establishment,
            target,
            heard,
            landing,
        },
        recorded,
    ))
}

impl ClaudeMoveWaiting {
    // Answers once the relaunch landed, with how the session's first request goes after; a move a
    // newer one replaced answers where the session landed, its first request that move's.
    async fn land(self) -> Result<SessionAccountMove, DriverError> {
        let target = self.target;
        let session_id = target.session_id;
        let landing = self
            .landing
            .await
            .unwrap_or_else(|_dropped| Err(session_process_unavailable(session_id).into()))?;
        if landing.is_replaced {
            return Ok(SessionAccountMove::replaced(
                target,
                landing.provider_account_id,
            ));
        }
        let heard = self.heard;
        let hand_back = ClaudeHandBack {
            establishment: self.establishment,
            bindings: self.bindings,
            session_id,
            binding_id: landing.binding_id,
            previous: landing.previous.clone(),
        };
        // Its own task, so the hand-back is made whether or not anyone waits on the answer.
        let watching = tokio::spawn(async move {
            match heard.await {
                Ok(ClaudeFirstRequest::Answered) => Ok(FirstRequestAfterMove::Ran),
                Ok(ClaudeFirstRequest::LoginRefused) => hand_back.hand_back().await,
                // The process ended, or a later move took the watch, before a request was answered.
                Err(_unheard) => Ok(FirstRequestAfterMove::Unobserved),
            }
        });
        Ok(SessionAccountMove::landed(
            target,
            landing.provider_account_id,
            Some(landing.previous),
            async move {
                watching
                    .await
                    .unwrap_or_else(|error| Err(DriverError::Internal(Box::new(error))))
            }
            .boxed(),
        ))
    }
}

impl ClaudeHandBack {
    // Moves the session back onto the account it left the way it moved: its process started
    // again on that account between turns, unless a person's switch waits, which stands. An
    // account left that no longer resolves, as one removed, takes nothing back: the session stays
    // on the account it moved to, failing with why.
    async fn hand_back(self) -> Result<FirstRequestAfterMove, DriverError> {
        // A later switch can supersede even a failed folder read. The restart decides
        // whether this refusal still owns the move before acting on the result.
        let folders = self
            .establishment
            .sources
            .account_folders(&self.previous)
            .await
            .map(drop);
        let session_id = self.session_id;
        let restarts = &self.establishment.task_services.restarts;
        let leg = ClaudeLegBinding {
            bindings: self.bindings,
            binding_id: self.binding_id,
        };
        let moved = restarts
            .relaunch_on_account(
                session_id,
                self.previous,
                leg,
                ClaudeAccountMoveAsker::HandBack(folders),
            )
            .await?;
        Ok(if moved {
            FirstRequestAfterMove::HandedBack
        } else {
            FirstRequestAfterMove::Unobserved
        })
    }
}

// With no process, the next opening will read the new payer and the original home.
async fn move_resting(
    legs: &ClaudeAccountLegs,
    session: &SessionToMove,
    to: ProviderAccountId,
) -> Result<ClaudeMoveAsked, DriverError> {
    let previous = move_binding(&*legs.bindings, session, &to).await?;
    Ok(ClaudeMoveAsked::Landed(SessionAccountMove::unobserved(
        session.target,
        to,
        previous,
    )))
}

async fn move_binding(
    bindings: &dyn RuntimeBindingWriter,
    session: &SessionToMove,
    provider_account_id: &ProviderAccountId,
) -> Result<Option<ProviderAccountId>, DriverError> {
    bindings
        .move_account(
            session.binding_id.clone().into(),
            provider_account_id.clone(),
        )
        .await
        .map_err(DriverError::Internal)
}

// If the restart began while the binding moved, restore that binding's prior payer until
// the live process can move between turns.
async fn move_held_binding(
    bindings: &dyn RuntimeBindingWriter,
    session: &SessionToMove,
    held_payer: &ProviderAccountId,
    to: &ProviderAccountId,
    move_held_account: impl FnOnce() -> bool,
) -> Result<bool, DriverError> {
    let previous = move_binding(bindings, session, to).await?;
    if move_held_account() {
        return Ok(true);
    }
    move_binding(bindings, session, previous.as_ref().unwrap_or(held_payer)).await?;
    Ok(false)
}
