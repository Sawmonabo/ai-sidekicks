//! Move sessions on the supervisor that actually owns each conversation. During
//! a build change an older supervisor can keep serving busy sessions in this place.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    SessionAccountMove, SessionToMove, SwitchMovesAccepted,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::session_distribution;
use tokio::sync::oneshot;

use super::CodexAccountLegs;
use crate::service::home::{CodexConversationHome, CodexHomeKind};
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::service::switching::CodexNamedMove;
use crate::service::switching::held::CodexSwitchLanding;
use crate::session::errors::CodexError;

/// Moves each session on its own switching service. A failure in one place leaves the other
/// moves running, and the next switch can start once every place has accepted or failed.
pub(crate) async fn move_codex_sessions(
    legs: &CodexAccountLegs,
    to: ProviderAccountId,
    sessions: Vec<SessionToMove>,
    actor: DeviceId,
    accepted: SwitchMovesAccepted,
) -> Vec<Result<SessionAccountMove, (SessionId, DriverError)>> {
    let mut groups: HashMap<CodexServiceId, (Arc<CodexService>, Vec<SessionToMove>)> =
        HashMap::new();
    let mut results = Vec::new();
    for session in sessions {
        match service_for_move(legs, &to, session.session_id).await {
            Ok(service) => {
                let (_, sessions) = groups
                    .entry(service.id())
                    .or_insert_with(|| (service, Vec::new()));
                sessions.push(session);
            }
            Err(error) => results.push(Err((session.session_id, error))),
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
        ));
    }
    let (landings, ()) = tokio::join!(join_all(moves), async move {
        // A failed start drops its sender before any session waits on the provider.
        join_all(waits).await;
        let _ = accepted.send(());
    });
    results.extend(landings.into_iter().flatten());
    results
}

// Never treat an attached session as dormant just because its supervisor
// no longer owns the home socket. A concurrent transfer must settle first.
fn attached_service(
    legs: &CodexAccountLegs,
    to: &ProviderAccountId,
    session: SessionId,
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
                    .any(|sender| sender.session_id() == session)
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
    session: SessionId,
) -> Result<Arc<CodexService>, DriverError> {
    if let Some(service) = attached_service(legs, to, session)? {
        return Ok(service);
    }
    let place =
        session_distribution(&legs.dependencies.spawner, &legs.dependencies.pool, session).await?;
    let guest = match place {
        Some(place) => Some(legs.registry.personal_guest(&place).await?),
        None => None,
    };
    legs.registry
        .conversation_service(to, CodexConversationHome::Switching, guest)
        .await
}

async fn move_on_service(
    legs: &CodexAccountLegs,
    service: Arc<CodexService>,
    to: ProviderAccountId,
    sessions: Vec<SessionToMove>,
    actor: DeviceId,
    accepted: SwitchMovesAccepted,
) -> Vec<Result<SessionAccountMove, (SessionId, DriverError)>> {
    let (named, landings): (Vec<_>, Vec<_>) = sessions
        .into_iter()
        .map(|session| {
            let (moved, landed) = oneshot::channel();
            let (watch, first_request) = oneshot::channel();
            let named = CodexNamedMove {
                session_id: session.session_id,
                binding_id: session.binding_id.clone(),
                moved,
                first_request: watch,
            };
            (named, (session, landed, first_request))
        })
        .unzip();
    let CodexSwitchLanding {
        landed_on,
        replaced,
    } = match switch_service(legs, Arc::clone(&service), to, named, actor, accepted).await {
        Ok(landing) => landing,
        Err(error) => {
            let error = Arc::new(DriverError::from(error));
            return landings
                .into_iter()
                .map(|(session, _landed, _first_request)| {
                    Err((session.session_id, DriverError::shared(&error)))
                })
                .collect();
        }
    };
    join_all(
        landings
            .into_iter()
            .map(|(session, landed, first_request)| {
                let landed_on = landed_on.clone();
                let is_replaced = replaced.contains(&session.session_id);
                let owner = service.id();
                async move {
                    let session_id = session.session_id;
                    if is_replaced {
                        return Ok(SessionAccountMove::replaced(session_id, landed_on));
                    }
                    wait_for_move(
                        landed,
                        legs,
                        owner,
                        session_id,
                        session.binding_id,
                        landed_on.clone(),
                    )
                    .await
                    .map_err(|error| (session_id, error))?;
                    Ok(SessionAccountMove::watched(
                        session_id,
                        landed_on,
                        first_request,
                    ))
                }
            }),
    )
    .await
}

/// Waits for a session's move queued among its frames to land on `landed`, its lead's binding
/// `binding_id` with it; a queue that took no move holds no frame of it, so the binding moves onto
/// `to` unless a different generation has the live session. Fails if the
/// owner changed or the move could not be written.
pub(crate) async fn wait_for_move(
    landed: oneshot::Receiver<Result<(), DriverError>>,
    legs: &CodexAccountLegs,
    owner: CodexServiceId,
    session: SessionId,
    binding_id: RuntimeBindingId,
    to: ProviderAccountId,
) -> Result<(), DriverError> {
    match landed.await {
        Ok(moved) => moved,
        Err(_untaken) => {
            if attached_service(legs, &to, session)?.is_some_and(|current| current.id() != owner) {
                return Err(changed_service());
            }
            legs.bindings
                .move_account(binding_id, to)
                .await
                .map_err(DriverError::Internal)
        }
    }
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
    named: Vec<CodexNamedMove>,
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
    for session in &named {
        if attached_service(legs, &to, session.session_id)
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
