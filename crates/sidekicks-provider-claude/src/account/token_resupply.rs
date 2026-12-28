//! A re-supplied setup token reaching the Claude Code processes running on its account. A token
//! reaches a process on its pipe at its start, so each live session on the account starts again
//! between turns, as a switch onto a token account starts it, and resumes its conversation by id
//! on the new token.

use std::sync::{Arc, Weak};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;

use super::ClaudeAccountLegs;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::restart::ClaudeSessionRestarts;
use crate::session::restart::account_move::{ClaudeAccountMoveAsker, ClaudeLegBinding};

/// Resume this account's live sessions and in-flight relaunches on the newly sealed token,
/// each on its own task once its turn settles. A person's switch supersedes the token restart.
/// Returns once the tasks start. Fails if the run engine is missing. Later failures go to the
/// driver's diagnostics and the relaunch reports its result to the session directory.
pub(super) fn relaunch_on_resupplied_token(
    legs: &ClaudeAccountLegs,
    provider_account_id: &ProviderAccountId,
) -> Result<(), DriverError> {
    // A driver that has not composed its sessions, or has stopped, runs no process.
    let owners = legs.establishments();
    if owners.is_empty() {
        return Ok(());
    }
    let run_engine = legs
        .ports
        .run_engine
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    for establishment in owners {
        let restarts = &establishment.task_services.restarts;
        for (session_id, admission) in restarts.retire_token_watches(provider_account_id) {
            let restarts = Arc::clone(restarts);
            let run_engine = Arc::clone(run_engine);
            let bindings = Arc::clone(&legs.bindings);
            let provider_account_id = provider_account_id.clone();
            tokio::spawn(async move {
                let relaunched = relaunch_session(
                    &restarts,
                    &*run_engine,
                    bindings,
                    session_id,
                    admission,
                    provider_account_id,
                )
                .await;
                if let Err(error) = relaunched {
                    record_unheard_claude_failure(
                        DriverDiagnosticKind::ProcessReportFailed,
                        session_id,
                        "the start on a re-supplied token",
                        &error,
                    );
                }
            });
        }
    }
    Ok(())
}

// Starts this admission again on `provider_account_id`'s account under its stored leg, the
// one a switch moves. Fails for a session with no stored leg, and as the read or the relaunch
// fails.
async fn relaunch_session(
    restarts: &Arc<ClaudeSessionRestarts>,
    run_engine: &dyn RunHost,
    bindings: Arc<dyn RuntimeBindingWriter>,
    session_id: SessionId,
    admission: Weak<()>,
    provider_account_id: ProviderAccountId,
) -> Result<(), DriverError> {
    // A starting process may already have read the old token. Wait for its binding before
    // reading the leg. A draining process will have yielded to a new admission by then.
    if restarts.settle(session_id).await.is_err() {
        return Ok(());
    }
    let Some(live) = restarts.slots().live_session(session_id).filter(|live| {
        live.account
            .admission()
            .is_some_and(|(_, current)| current.ptr_eq(&admission))
    }) else {
        return Ok(());
    };
    let agent = live
        .spawn_bound_legs
        .agent
        .as_ref()
        .map(|agent| agent.agent_id);
    let leg = run_engine
        .read_session_leg(session_id, crate::DESCRIPTOR.provider_id(), agent)
        .await
        .map_err(DriverError::Internal)?
        .ok_or_else(|| DriverError::Internal("the session has no stored leg to resume".into()))?;
    let leg = ClaudeLegBinding {
        bindings,
        binding_id: leg.id,
    };
    restarts
        .relaunch_on_account(
            session_id,
            provider_account_id,
            leg,
            ClaudeAccountMoveAsker::Token(admission),
        )
        .await
        .map(drop)
}

#[cfg(test)]
mod tests;
