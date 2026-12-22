//! One switching service per place holds each account change until its outstanding requests
//! finish. Each login then moves the sessions on that service and watches their first requests.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::contract::account::{
    SessionAccountMove, SessionToMove, SwitchMovesAccepted,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::wsl::session_distribution;
use tokio::sync::oneshot;

use super::CodexAccountLegs;
use crate::service::home::{CodexConversationHome, CodexHomeKind};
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
    let mut groups: HashMap<Option<WslPlace>, Vec<SessionToMove>> = HashMap::new();
    let mut results = Vec::new();
    for session in sessions {
        match session_distribution(
            &legs.dependencies.spawner,
            &legs.dependencies.pool,
            session.session_id,
        )
        .await
        {
            Ok(place) => groups.entry(place).or_default().push(session),
            Err(error) => results.push(Err((session.session_id, error))),
        }
    }
    let mut waits = Vec::new();
    let mut moves = Vec::new();
    for (place, sessions) in groups {
        let (held, wait) = oneshot::channel();
        waits.push(wait);
        moves.push(move_in_place(
            legs,
            place,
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

async fn move_in_place(
    legs: &CodexAccountLegs,
    place: Option<WslPlace>,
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
    } = match switch_service(legs, place, to, named, actor, accepted).await {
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
                async move {
                    let session_id = session.session_id;
                    if is_replaced {
                        return Ok(SessionAccountMove::replaced(session_id, landed_on));
                    }
                    wait_for_move(
                        landed,
                        &*legs.bindings,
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
/// `to` through `bindings` at once. Fails with the move's error.
pub(crate) async fn wait_for_move(
    landed: oneshot::Receiver<Result<(), DriverError>>,
    bindings: &dyn RuntimeBindingWriter,
    binding_id: RuntimeBindingId,
    to: ProviderAccountId,
) -> Result<(), DriverError> {
    match landed.await {
        Ok(moved) => moved,
        Err(_untaken) => bindings
            .move_account(binding_id, to)
            .await
            .map_err(DriverError::Internal),
    }
}

/// Repeats a renewed login on the services carrying this account in memory. Stopped services
/// read it when they start. Fails if the login cannot be read or the provider refuses it.
pub(super) async fn hand_switching_service_again(
    legs: &CodexAccountLegs,
    provider_account_id: &ProviderAccountId,
    codex_home: &Path,
) -> Result<(), DriverError> {
    let services = legs.registry.account_services(provider_account_id);
    join_all(services.iter().map(|service| async move {
        let carries_tokens = matches!(service.home().kind, CodexHomeKind::Switching)
            || (service.dependencies().guest.is_some()
                && !service.uses_mounted_home()
                && matches!(service.home().kind, CodexHomeKind::Account(_)));
        if carries_tokens && let Ok(connection) = service.connection() {
            service
                .dependencies()
                .switching
                .hand_again_if_renewed(&connection, provider_account_id, codex_home)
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
    place: Option<WslPlace>,
    to: ProviderAccountId,
    named: Vec<CodexNamedMove>,
    actor: DeviceId,
    accepted: SwitchMovesAccepted,
) -> Result<CodexSwitchLanding, CodexError> {
    let guest = match place {
        Some(place) => Some(legs.registry.personal_guest(&place).await?),
        None => None,
    };
    let service = legs
        .registry
        .conversation_service(&to, CodexConversationHome::Switching, guest)
        .await
        .map_err(CodexError::Driver)?;
    service
        .ensure_started(legs.dependencies.startup_timeout)
        .await?;
    service
        .dependencies()
        .switching
        .hand_switch(&service, to, named, actor, accepted)
        .await
}

#[cfg(test)]
mod tests;
