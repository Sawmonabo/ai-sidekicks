//! Move sessions on the supervisor that actually owns each conversation. During
//! a build change an older supervisor can keep serving busy sessions in this place.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    MoveTarget, SessionAccountMove, SessionMoveReport, SessionToMove, SwitchMovesAccepted,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::runtime_binding::store::RuntimeBindingMove;
use sidekicks_provider::wsl::session_distribution;
use tokio::sync::oneshot;

use super::CodexAccountLegs;
use crate::service::home::{CodexConversationHome, CodexHomeKind};
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::service::switching::CodexBindingMoveResult;
use crate::service::switching::held::{CodexSwitchLanding, NamedSwitch};
use crate::session::errors::CodexError;

/// Moves each session on its own switching service. A failure in one place leaves the other
/// moves running, and the next switch can start once every place has accepted or failed.
pub(crate) async fn move_codex_sessions(
    legs: &CodexAccountLegs,
    to: ProviderAccountId,
    sessions: Vec<SessionToMove>,
    actor: DeviceId,
    accepted: SwitchMovesAccepted,
    report: SessionMoveReport,
) {
    let mut groups: HashMap<CodexServiceId, (Arc<CodexService>, Vec<SessionToMove>)> =
        HashMap::new();
    for session in sessions {
        match service_for_move(legs, &to, session.target).await {
            Ok(None) => {
                // A resting agent can belong to a workflow in another place. Its next
                // opening selects the service there. No live queue needs a login now.
                let result = legs
                    .bindings
                    .move_account(session.binding_id.into(), to.clone())
                    .await
                    .map(|previous| {
                        SessionAccountMove::unobserved(session.target, to.clone(), previous)
                    })
                    .map_err(|error| (session.target, DriverError::Internal(error)));
                report(result).await;
            }
            Ok(Some(service)) => {
                let (_, sessions) = groups
                    .entry(service.id())
                    .or_insert_with(|| (service, Vec::new()));
                sessions.push(session);
            }
            Err(error) => report(Err((session.target, error))).await,
        }
    }
    let mut waits = Vec::new();
    let mut moves = Vec::new();
    for (service, sessions) in groups.into_values() {
        let (held, wait) = oneshot::channel();
        waits.push(wait);
        moves.push(move_on_service(
            legs,
            service,
            to.clone(),
            sessions,
            actor.clone(),
            held,
            Arc::clone(&report),
        ));
    }
    tokio::join!(join_all(moves), async move {
        // A failed start drops its sender before any session waits on the provider.
        join_all(waits).await;
        let _sent = accepted.send(());
    });
}

// Never treat an attached session as dormant just because its supervisor
// no longer owns the home socket. A concurrent transfer must settle first.
fn attached_service(
    legs: &CodexAccountLegs,
    to: &ProviderAccountId,
    target: MoveTarget,
) -> Result<Option<Arc<CodexService>>, DriverError> {
    let mut owners = legs
        .registry
        .account_services(to)
        .into_iter()
        .filter(|service| {
            service.home().kind == CodexHomeKind::Switching
                && service
                    .attached_sessions()
                    .into_iter()
                    .chain(service.attached_agents())
                    .any(|sender| sender.target == target)
        });
    let first = owners.next();
    if owners.next().is_some() {
        return Err(changed_service());
    }
    Ok(first)
}

/// A move cannot be applied to a conversation on another generation.
pub(crate) fn changed_service() -> DriverError {
    DriverError::from(CodexError::Transport {
        detail: "The Codex conversation changed services during the account switch.".to_owned(),
        cause: None,
    })
}

async fn service_for_move(
    legs: &CodexAccountLegs,
    to: &ProviderAccountId,
    target: MoveTarget,
) -> Result<Option<Arc<CodexService>>, DriverError> {
    let attached = attached_service(legs, to, target)?;
    if attached.is_some() || target.independent_agent.is_some() {
        return Ok(attached);
    }
    let place = session_distribution(
        &legs.dependencies.spawner,
        &legs.dependencies.pool,
        target.session_id,
    )
    .await?;
    let guest = match place {
        Some(place) => Some(legs.registry.personal_guest(&place).await?),
        None => None,
    };
    legs.registry
        .conversation_service(to, CodexConversationHome::Switching, guest)
        .await
        .map(Some)
}

async fn move_on_service(
    legs: &CodexAccountLegs,
    service: Arc<CodexService>,
    to: ProviderAccountId,
    sessions: Vec<SessionToMove>,
    actor: DeviceId,
    accepted: SwitchMovesAccepted,
    report: SessionMoveReport,
) {
    let ids = sessions
        .iter()
        .map(|session| session.target)
        .collect::<Vec<_>>();
    let named = sessions
        .into_iter()
        .map(|session| (session, Arc::clone(&report)))
        .collect();
    // The service records successful moves before releasing its login. Only a failure
    // or a move replaced while it waited still needs an answer from this caller.
    match switch_service(legs, service, to, named, actor, accepted).await {
        Ok(CodexSwitchLanding {
            landed_on,
            replaced,
        }) => {
            for target in replaced {
                report(Ok(SessionAccountMove::replaced(target, landed_on.clone()))).await;
            }
        }
        Err(error) => {
            let error = Arc::new(DriverError::from(error));
            for target in ids {
                report(Err((target, DriverError::shared(&error)))).await;
            }
        }
    }
}

/// Move a binding no queue took while the login hand still orders the write. A replacement
/// service must not be able to take the conversation during the write.
pub(crate) async fn move_detached(
    legs: &CodexAccountLegs,
    service: &Arc<CodexService>,
    target: MoveTarget,
    bindings: RuntimeBindingMove,
    to: ProviderAccountId,
) -> CodexBindingMoveResult {
    let _enrolled = legs.registry.enroll(service, target.session_id)?;
    if attached_service(legs, &to, target)?.is_some_and(|current| current.id() != service.id()) {
        return Err(changed_service());
    }
    legs.bindings
        .move_account(bindings, to)
        .await
        .map_err(DriverError::Internal)
}

/// Repeats a renewed login on the services carrying this account in memory. Stopped services
/// read it when they start. Fails if the login cannot be read or the provider refuses it.
pub(super) async fn hand_switching_service_again(
    legs: &CodexAccountLegs,
    provider_account_id: &ProviderAccountId,
    folders: &ProviderAccountFolders,
) -> Result<(), DriverError> {
    let services = legs.registry.account_services(provider_account_id);
    join_all(services.iter().map(|service| async move {
        if service.uses_handed_login()
            && let Ok(connection) = service.connection()
        {
            service
                .dependencies()
                .switching
                .hand_again_if_renewed(&connection, provider_account_id, folders)
                .await?;
        }
        Ok(())
    }))
    .await
    .into_iter()
    .collect()
}

// Starts the switching service where it is not up and hands it `to`'s tokens for `actor`, telling
// `accepted` once the switch is held; at the answer the service's readings start afresh and each
// session on it, each of `named` among them, takes its move in its queue.
async fn switch_service(
    legs: &CodexAccountLegs,
    service: Arc<CodexService>,
    to: ProviderAccountId,
    named: Vec<NamedSwitch>,
    actor: DeviceId,
    accepted: SwitchMovesAccepted,
) -> Result<CodexSwitchLanding, CodexError> {
    if legs
        .registry
        .home_service(&service.home().codex_home)
        .is_some_and(|current| Arc::ptr_eq(&service, &current))
    {
        service
            .ensure_started(legs.dependencies.startup_timeout)
            .await?;
    } else {
        // A replacement must never cause this retired supervisor to relaunch.
        service.connection()?;
    }
    for (session, _) in &named {
        if attached_service(legs, &to, session.target)
            .map_err(CodexError::Driver)?
            .is_some_and(|current| !Arc::ptr_eq(&service, &current))
        {
            return Err(CodexError::Driver(changed_service()));
        }
    }
    service
        .dependencies()
        .switching
        .hand_switch(&service, to, named, actor, accepted)
        .await
}

#[cfg(test)]
mod tests;
