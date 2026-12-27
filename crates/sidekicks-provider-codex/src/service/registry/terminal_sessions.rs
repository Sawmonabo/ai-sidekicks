//! The sessions a person typed in a terminal inside the terminal service, each named, placed and
//! given its folder by a `thread/read` of its own, which a stop's confirmation and an update's wait
//! count, and answered from what the last listing saw while the service is away.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, join_all, select_all};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::controls::methods::{
    TerminalProviderSession, TerminalProviderSessionState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_ipc::caller_process::provider_services::ProviderHookOrigin;
use sidekicks_provider::driver::contract::params_and_results::SharedTerminalSession;
use sidekicks_provider::driver::session_messages::conversation_reference;
use tokio_util::sync::CancellationToken;

use super::CodexServiceRegistry;
use crate::DESCRIPTOR;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;
use crate::service::threads::CodexServiceThreads;
use crate::session::errors::CodexError;
use crate::terminal_session::conversations::read_terminal_session_state;
use crate::thread::view::{CodexThreadReading, CodexThreadStatus, request_thread_reading};
use crate::transport::connection::CodexAppServerConnection;

// How long a confirmation waits on one session's read before it shows the session as unreachable.
const TERMINAL_SESSION_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// A hook stays on the connection that authenticated it, even during a service move.
pub(crate) struct CodexHookService {
    /// The only supervisor whose published connection matched the caller.
    pub(crate) service: Arc<CodexService>,
    /// The original primary, including for a copy using a second connection.
    pub(crate) connection: Arc<CodexAppServerConnection>,
    /// Canceled on disconnect or withdrawal of this primary.
    retired: CancellationToken,
    /// A copy's hook also ends when its exact registration does.
    pub(crate) copy: Option<crate::service::threads::CopyHook>,
}

impl CodexHookService {
    /// Stop waiting for the hook when its service or confirmed copy goes away.
    pub(crate) async fn revoked(&self) {
        if let Some(copy) = &self.copy {
            tokio::select! {
                () = self.retired.cancelled() => {}
                () = copy.owner.cancelled() => {}
            }
        } else {
            self.retired.cancelled().await;
        }
    }

    /// A hook check can be withdrawn while the caller waits for an answer.
    pub(crate) fn is_current(&self) -> bool {
        self.service
            .connection_with_hooks()
            .is_ok_and(|(connection, commands)| {
                Arc::ptr_eq(&connection, &self.connection)
                    && commands.is_some() == (self.service.kind() == CodexServiceKind::Terminal)
                    && self
                        .copy
                        .as_ref()
                        .is_none_or(|copy| !copy.owner.is_cancelled())
            })
    }
}

impl CodexServiceRegistry {
    /// Capture membership and all current service watches before listing.
    pub(crate) fn when_terminal_sessions_change(&self) -> BoxFuture<'static, ()> {
        let mut membership = self.terminal_membership.subscribe();
        let mut changes: Vec<BoxFuture<'static, ()>> = vec![Box::pin(async move {
            let _closed = membership.changed().await;
        })];
        for service in self.terminal_services() {
            let mut availability = service.watch_availability();
            let conversations = service.terminal_conversations().listen_status_changes();
            changes.push(Box::pin(async move {
                tokio::select! {
                    () = availability.changed() => {}
                    () = conversations.next_change() => {}
                }
                drop(service);
            }));
        }
        Box::pin(async move {
            drop(select_all(changes).await);
        })
    }

    /// Wait for the same qualified terminal home, even after a failed start
    /// removed its service. Listening first covers replacement during lookup.
    pub(crate) async fn await_terminal_owner(
        &self,
        reference: SessionId,
        thread: &str,
    ) -> Option<Arc<CodexService>> {
        loop {
            let changed = self.when_terminal_sessions_change();
            if self.lock().is_shutting_down {
                return None;
            }
            if let Ok(Some((service, _))) = self
                .terminal_service_for_thread(reference.text().as_str(), Some(thread))
                .await
                && service.watch_availability().reads_up()
            {
                return Some(service);
            }
            changed.await;
        }
    }

    /// Match the caller before consulting any thread named by the request.
    /// An original still draining may answer. An unpublished replacement may not.
    pub(crate) fn hook_service(
        &self,
        origin: &ProviderHookOrigin,
        copy_thread: Option<&str>,
        copy_gate: Option<&str>,
    ) -> Option<CodexHookService> {
        let services = self.lock();
        if services.is_shutting_down {
            return None;
        }
        let mut matches = services
            .by_home
            .values()
            .chain(&services.replaced)
            .filter_map(|service| {
                let (connection, commands) = service.connection_with_hooks().ok()?;
                let place = service
                    .dependencies()
                    .guest
                    .as_ref()
                    .map(|guest| &guest.place);
                let retired = connection.hook_access(origin, place)?;
                Some((service, connection, commands, retired))
            });
        let (service, connection, commands, retired) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let threads = service.lock_threads();
        let copy = match copy_thread.filter(|id| threads.is_side_question(id)) {
            Some(id) => Some(threads.copy_hook(id, &connection)?),
            None => None,
        };
        match (service.kind(), commands) {
            (CodexServiceKind::Terminal, Some(_)) => {}
            (CodexServiceKind::Account | CodexServiceKind::Joined, None)
                if copy.as_ref().is_some_and(|hook| {
                    copy_gate
                        .and_then(|name| hook.collaboration.name(name))
                        .is_some()
                }) => {}
            _ => return None,
        }
        Some(CodexHookService {
            service: Arc::clone(service),
            connection,
            retired,
            copy,
        })
    }

    /// The sessions a person typed in a terminal that the terminal service holds and no session of
    /// the app does, in the service's own order; empty while terminal reach is off. A session
    /// whose read fails or names no thread is listed as unreachable, named by its thread id and
    /// with no folder or model; an unnamed one carries the start of its first message as its name,
    /// marked as no name of its own; and one a seat keeps for a running command as working. While
    /// the service is away the sessions its last listing named are answered as last seen, each
    /// unreachable once the service has been away past the terminal's reconnect window, and none
    /// before any listing. Fails as the read of the service's loaded conversations fails.
    pub(crate) async fn list_terminal_sessions(
        &self,
    ) -> Result<Vec<SharedTerminalSession>, CodexError> {
        let services = self.terminal_services();
        let listings = join_all(services.iter().cloned().map(list_on_service)).await;
        let mut sessions = Vec::new();
        for (service, listing) in services.into_iter().zip(listings) {
            sessions.extend(listing?.into_iter().map(|session| SharedTerminalSession {
                reference: service.conversation_reference(session.thread_id.as_str()),
                session,
            }));
        }
        Ok(sessions)
    }
}

impl CodexService {
    /// Same native thread in another service or distribution is a separate target.
    pub(crate) fn conversation_reference(&self, thread: &str) -> SessionId {
        let place = self.dependencies().guest.as_ref().map(|guest| &guest.place);
        conversation_reference(
            &DESCRIPTOR.provider_id(),
            place,
            &self.home().codex_home,
            thread,
        )
    }

    /// The command hooks installed on the personal service also run for the person's own
    /// turns. Only exempt a live thread whose source on this dial leads to the named terminal.
    /// Read without turns, so the hook never waits for its own turn to finish.
    pub(crate) async fn owns_terminal_hook(
        &self,
        connection: &Arc<CodexAppServerConnection>,
        thread_id: &str,
        root: &str,
    ) -> bool {
        let unclaimed = |threads: &CodexServiceThreads, id: &str| {
            threads.session_for(id).is_none() && threads.former_session_for(id).is_none()
        };
        if self.kind() != CodexServiceKind::Terminal || !unclaimed(&self.lock_threads(), root) {
            return false;
        }
        let verify = async {
            let mut seen = HashSet::new();
            let mut current = thread_id.to_owned();
            while seen.insert(current.clone()) {
                if !unclaimed(&self.lock_threads(), &current) {
                    return false;
                }
                let Ok(Some(reading)) =
                    request_thread_reading(connection, &current, TERMINAL_SESSION_READ_TIMEOUT)
                        .await
                else {
                    return false;
                };
                if reading.id.as_deref() != Some(current.as_str())
                    || (current == thread_id && reading.status != Some(CodexThreadStatus::Active))
                {
                    return false;
                }
                if current == root {
                    let threads = self.lock_threads();
                    return reading.is_typed_in_terminal
                        && seen.iter().all(|id| unclaimed(&threads, id))
                        && !connection.is_closed();
                }
                let Some(parent) = reading.spawned_by else {
                    return false;
                };
                current = parent;
            }
            false
        };
        tokio::time::timeout(TERMINAL_SESSION_READ_TIMEOUT, verify)
            .await
            .unwrap_or(false)
    }
}

async fn list_on_service(
    service: Arc<CodexService>,
) -> Result<Vec<TerminalProviderSession>, CodexError> {
    let conversations = service.terminal_conversations();
    if let Some(away) = service.away_for() {
        // A service coming back with nothing remembered names no terminal yet.
        return Ok(conversations.recall(away).unwrap_or_default());
    }
    if !service.is_serving() {
        return Ok(Vec::new());
    }
    let thread_ids = service.terminal_sessions().await?;
    let connection = service.connection()?;
    let readings = join_all(thread_ids.into_iter().map(|thread_id| {
        let connection = &connection;
        async move {
            let reading =
                request_thread_reading(connection, &thread_id, TERMINAL_SESSION_READ_TIMEOUT).await;
            (thread_id, reading)
        }
    }))
    .await;
    let listed: Vec<TerminalProviderSession> = readings
        .into_iter()
        .filter_map(|(thread_id, reading)| compose_terminal_session(thread_id, reading))
        .collect();
    // A listing the service went away during reads every conversation as unreachable, which
    // says nothing of where they stand.
    if service.away_for().is_some() {
        return Ok(listed);
    }
    Ok(conversations.remember(listed))
}

// The listed session `thread_id`'s read `reading` names: `None` for a thread no person typed in a
// terminal, one no longer loaded, or an empty id.
fn compose_terminal_session(
    thread_id: String,
    reading: Result<Option<CodexThreadReading>, CodexError>,
) -> Option<TerminalProviderSession> {
    let thread_id = ComposedText::new(thread_id)?;
    let unreachable = TerminalProviderSession {
        provider: DESCRIPTOR.provider_id(),
        name: thread_id.clone(),
        is_named: false,
        thread_id: thread_id.clone(),
        state: TerminalProviderSessionState::Unreachable,
        folder: None,
        model: None,
    };
    let Ok(Some(reading)) = reading else {
        return Some(unreachable);
    };
    if reading
        .id
        .as_deref()
        .is_some_and(|id| id != thread_id.as_str())
    {
        return Some(unreachable);
    }
    if !reading.is_typed_in_terminal {
        return None;
    }
    let state = match reading.status {
        Some(status) => read_terminal_session_state(status)?,
        None => TerminalProviderSessionState::Idle,
    };
    let own_name = reading.name.and_then(ComposedText::new);
    let is_named = own_name.is_some();
    let name = own_name
        .or_else(|| reading.preview.and_then(ComposedText::new))
        .unwrap_or_else(|| thread_id.clone());
    Some(TerminalProviderSession {
        name,
        is_named,
        state,
        folder: reading
            .folder
            .and_then(|folder| FilesystemPath::new(folder).ok()),
        model: reading.model.and_then(ComposedText::new),
        ..unreachable
    })
}
